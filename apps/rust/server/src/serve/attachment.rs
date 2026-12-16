use crate::{Body, State, fail, full, response};
use http_body_util::{BodyExt, StreamBody};
use hyper::{
    HeaderMap, Method, Request, Response, StatusCode,
    body::{Bytes, Frame, Incoming},
    header::{self, HeaderValue},
};
use percent_encoding::{AsciiSet, CONTROLS, percent_decode_str, utf8_percent_encode};
use polymux_store::AttachmentError;
use std::{
    ffi::{CStr, CString, OsStr},
    fs::{File, Metadata, OpenOptions},
    io,
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::{Component, Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

#[path = "upload/mod.rs"]
pub(crate) mod upload;

pub(super) use upload::upload_path;

const CACHE: &str = "private, max-age=31536000, immutable";
const CHUNK: usize = 64 * 1024;

pub(crate) struct Item {
    id: String,
    thumbnail: bool,
}

impl Item {
    pub(crate) fn parse(path: &str) -> Option<Self> {
        let (id, kind) = path.strip_prefix("/attachments/")?.split_once('/')?;
        let thumbnail = match kind {
            "content" => false,
            "thumbnail" => true,
            _ => return None,
        };
        let id = percent_decode_str(id).decode_utf8().ok()?.into_owned();
        (!matches!(id.as_str(), "" | "." | "..") && !id.contains(['/', '\0']))
            .then_some(Self { id, thumbnail })
    }

    fn missing(&self) -> Response<Body> {
        let message = if self.thumbnail {
            "Thumbnail not found."
        } else {
            "Attachment not found."
        };
        fail(StatusCode::NOT_FOUND, "not_found", message)
    }
}

pub(crate) struct Files {
    data: Arc<File>,
    directory: PathBuf,
}

impl Files {
    pub(crate) fn new(data: &Path) -> io::Result<Self> {
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(data)?;
        Ok(Self {
            data: Arc::new(root),
            directory: data.join("attachments"),
        })
    }

    pub(crate) async fn serve(
        &self,
        state: &State,
        item: Item,
        req: &Request<Incoming>,
    ) -> Response<Body> {
        let record = state.lock().unwrap().attachment(&item.id);
        let (record, path) = match record {
            Ok(row) => row,
            Err(AttachmentError::Database(rusqlite::Error::QueryReturnedNoRows)) => {
                return item.missing();
            }
            Err(_) if item.thumbnail => return item.missing(),
            Err(_) => return server_error(),
        };
        if item.thumbnail && record.thumbnail_url.is_none() {
            return item.missing();
        }
        let disposition = (!item.thumbnail).then(|| disposition(&record.name));
        let mime = if item.thumbnail {
            HeaderValue::from_static("image/jpeg")
        } else {
            HeaderValue::from_str(&record.mime_type)
                .unwrap_or(HeaderValue::from_static("application/octet-stream"))
        };
        let data = self.data.clone();
        let directory = self.directory.clone();
        let opened =
            tokio::task::spawn_blocking(move || open(&data, &directory, &item, &path)).await;
        let (file, metadata) = match opened {
            Ok(Ok(opened)) => opened,
            Ok(Err(err)) if err.kind() == io::ErrorKind::PermissionDenied => {
                return file_error(StatusCode::FORBIDDEN, "403 Forbidden\n", disposition, None);
            }
            Ok(Err(err))
                if err.kind() == io::ErrorKind::NotFound
                    || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR)) =>
            {
                return file_error(
                    StatusCode::NOT_FOUND,
                    "404 page not found\n",
                    disposition,
                    None,
                );
            }
            _ => return server_error(),
        };

        let size = metadata.len();
        let modified = modified(&metadata);
        let headers = req.headers();
        let mut status = precondition(headers, modified);
        let mut length = size;
        let mut content_range = None;
        let mut file = tokio::fs::File::from_std(file);
        if status == StatusCode::OK {
            let range = value(headers, header::RANGE);
            let if_range = value(headers, header::IF_RANGE);
            if if_range.is_empty() || date(if_range).is_some_and(|date| Some(date) == modified) {
                match byte_range(range, size) {
                    Ok(Some((start, count))) => {
                        if req.method() != Method::HEAD
                            && file.seek(io::SeekFrom::Start(start)).await.is_err()
                        {
                            return server_error();
                        }
                        status = StatusCode::PARTIAL_CONTENT;
                        length = count;
                        content_range = Some(format!("bytes {start}-{}/{size}", start + count - 1));
                    }
                    Ok(None) => {}
                    Err(RangeError::Invalid) => {
                        return file_error(
                            StatusCode::RANGE_NOT_SATISFIABLE,
                            "invalid range\n",
                            disposition,
                            None,
                        );
                    }
                    Err(RangeError::NoOverlap) => {
                        return file_error(
                            StatusCode::RANGE_NOT_SATISFIABLE,
                            "invalid range: failed to overlap\n",
                            disposition,
                            Some(format!("bytes */{size}")),
                        );
                    }
                }
            }
        }
        let payload = matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT);
        let body = if payload && req.method() == Method::GET && length != 0 {
            stream(file, length)
        } else {
            full("")
        };
        let mut reply = Response::builder()
            .status(status)
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .header(header::CACHE_CONTROL, CACHE);
        if status != StatusCode::NOT_MODIFIED {
            reply = reply.header(header::CONTENT_TYPE, mime);
        }
        if let Some(disposition) = disposition {
            reply = reply.header(header::CONTENT_DISPOSITION, disposition);
        }
        if let Some(modified) = modified {
            reply = reply.header(header::LAST_MODIFIED, httpdate::fmt_http_date(modified));
        }
        if payload {
            reply = reply
                .header(header::CONTENT_LENGTH, length)
                .header(header::ACCEPT_RANGES, "bytes");
        }
        if let Some(range) = content_range {
            reply = reply.header(header::CONTENT_RANGE, range);
        }
        reply.body(body).unwrap()
    }
}

fn open(data: &File, directory: &Path, item: &Item, path: &str) -> io::Result<(File, Metadata)> {
    let stored = Path::new(path);
    let missing = || io::Error::from(io::ErrorKind::NotFound);
    let parent = stored.parent().ok_or_else(missing)?;
    if stored.file_name() != Some(OsStr::new(&item.id))
        || stored.components().any(|part| part == Component::ParentDir)
        || (parent != directory && parent.canonicalize().ok().as_deref() != Some(directory))
    {
        return Err(missing());
    }

    // The stored path only identifies the row's expected location. Open relative to the
    // pinned data directory and refuse symlinks even if the filesystem changed after validation.
    let dir = open_at(data, c"attachments", libc::O_DIRECTORY)?;
    let name = if item.thumbnail {
        format!("{}.jpg", item.id)
    } else {
        item.id.clone()
    };
    let name = CString::new(name).map_err(|_| missing())?;
    let file = open_at(&dir, &name, libc::O_NONBLOCK)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(missing());
    }
    Ok((file, metadata))
}

fn open_at(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    // SAFETY: dir and the NUL-terminated name stay live through openat; on success we own the fd.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn stream(mut file: tokio::fs::File, mut remaining: u64) -> Body {
    StreamBody::new(async_stream::stream! {
        while remaining != 0 {
            let mut chunk = vec![0; remaining.min(CHUNK as u64) as usize];
            let size = match file.read(&mut chunk).await {
                Ok(size) if size != 0 => size,
                // Hyper closes a response that ends before its advertised Content-Length.
                _ => break,
            };
            chunk.truncate(size);
            remaining -= size as u64;
            yield Ok(Frame::data(Bytes::from(chunk)));
        }
    })
    .boxed_unsync()
}

const TSPECIAL: &[u8] = b"()<>@,;:\\\"/[]?=";
const ESCAPE_NAME: AsciiSet = {
    let mut set = CONTROLS.add(b' ').add(b'*').add(b'\'').add(b'%');
    let mut index = 0;
    while index < TSPECIAL.len() {
        set = set.add(TSPECIAL[index]);
        index += 1;
    }
    set
};

fn disposition(name: &str) -> String {
    if name
        .bytes()
        .any(|b| !(b' '..=b'~').contains(&b) && b != b'\t')
    {
        return format!(
            "inline; filename*=utf-8''{}",
            utf8_percent_encode(name, &ESCAPE_NAME)
        );
    }
    if !name.is_empty() && name.bytes().all(|b| b > b' ' && !TSPECIAL.contains(&b)) {
        return format!("inline; filename={name}");
    }
    format!(
        "inline; filename=\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    )
}

fn modified(metadata: &Metadata) -> Option<SystemTime> {
    let seconds = metadata
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_secs();
    (seconds > 0 && seconds < 253_402_300_800).then(|| UNIX_EPOCH + Duration::from_secs(seconds))
}

fn value(headers: &HeaderMap, key: header::HeaderName) -> &str {
    headers
        .get(key)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
}

fn date(value: &str) -> Option<SystemTime> {
    httpdate::parse_http_date(value).ok()
}

fn precondition(headers: &HeaderMap, modified: Option<SystemTime>) -> StatusCode {
    let if_match = value(headers, header::IF_MATCH);
    let if_unmodified = date(value(headers, header::IF_UNMODIFIED_SINCE));
    if (!if_match.is_empty() && !if_match.trim().starts_with('*'))
        || (if_match.is_empty()
            && modified
                .zip(if_unmodified)
                .is_some_and(|(m, since)| m > since))
    {
        return StatusCode::PRECONDITION_FAILED;
    }
    let if_none_match = value(headers, header::IF_NONE_MATCH);
    let if_modified = date(value(headers, header::IF_MODIFIED_SINCE));
    if if_none_match.trim().starts_with('*')
        || (if_none_match.is_empty()
            && modified
                .zip(if_modified)
                .is_some_and(|(m, since)| m <= since))
    {
        return StatusCode::NOT_MODIFIED;
    }
    StatusCode::OK
}

enum RangeError {
    Invalid,
    NoOverlap,
}

fn byte_range(value: &str, size: u64) -> Result<Option<(u64, u64)>, RangeError> {
    if value.is_empty() {
        return Ok(None);
    }
    let spec = value.strip_prefix("bytes=").ok_or(RangeError::Invalid)?;
    // Multipart ranges are optional; send the whole file rather than approximating one of them.
    if spec.contains(',') || spec.trim().is_empty() {
        return Ok(None);
    }
    let (start, end) = spec.trim().split_once('-').ok_or(RangeError::Invalid)?;
    let number = |value: &str| {
        value
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|value| u64::try_from(value).ok())
            .ok_or(RangeError::Invalid)
    };
    if start.trim().is_empty() {
        if end.trim().starts_with('-') {
            return Err(RangeError::Invalid);
        }
        let length = number(end)?.min(size);
        return Ok((length != 0).then(|| (size - length, length)));
    }
    let start = number(start)?;
    if start >= size {
        return if size == 0 {
            Ok(None)
        } else {
            Err(RangeError::NoOverlap)
        };
    }
    let last = if end.trim().is_empty() {
        size - 1
    } else {
        number(end)?.min(size - 1)
    };
    if last < start {
        return Err(RangeError::Invalid);
    }
    Ok(Some((start, last - start + 1)))
}

fn file_error(
    status: StatusCode,
    message: &'static str,
    disposition: Option<String>,
    range: Option<String>,
) -> Response<Body> {
    let mut reply = response(status, "text/plain; charset=utf-8", full(message));
    let headers = reply.headers_mut();
    if let Some(disposition) = disposition {
        headers.insert(header::CONTENT_DISPOSITION, disposition.parse().unwrap());
    }
    if let Some(range) = range {
        headers.insert(header::CONTENT_RANGE, range.parse().unwrap());
    }
    reply
}

fn server_error() -> Response<Body> {
    fail(
        StatusCode::INTERNAL_SERVER_ERROR,
        "server",
        "The server could not complete this request.",
    )
}
