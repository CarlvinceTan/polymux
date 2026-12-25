use super::{Files, open_at, server_error, value};
use crate::{Body, State, fail, full, response};
use hyper::{Request, Response, StatusCode, body::Incoming};
use polymux_store::Attachment;
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    ffi::{CStr, CString},
    fs::File,
    io,
    os::fd::{AsRawFd, FromRawFd},
};
use tokio::{io::AsyncWriteExt, sync::watch};

pub(crate) mod mime;
pub(in crate::serve) mod multipart;

use multipart::{Form, Invalid};

pub(in crate::serve) fn upload_path(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|segment| {
        percent_encoding::percent_decode_str(segment).eq(b"attachments".iter().copied())
    })
}

enum UploadError {
    Invalid,
    Missing,
    Unsupported(&'static str),
    Incomplete,
    Server,
    Closing,
}

impl From<Invalid> for UploadError {
    fn from(_: Invalid) -> Self {
        Self::Invalid
    }
}

impl Files {
    pub(in crate::serve) async fn upload(
        &self,
        state: &State,
        request: Request<Incoming>,
        shutdown: &watch::Receiver<bool>,
        channel: Option<&str>,
    ) -> Response<Body> {
        match self.receive(state, request, shutdown, channel).await {
            Ok(body) => response(StatusCode::CREATED, "application/json", full(body)),
            Err(UploadError::Invalid) => bad_upload("Cannot read upload (maximum 128 MB)."),
            Err(UploadError::Missing) => bad_upload("Expected multipart field 'file'."),
            Err(UploadError::Incomplete) => bad_upload("Upload did not complete."),
            Err(UploadError::Unsupported(message)) => {
                fail(StatusCode::UNSUPPORTED_MEDIA_TYPE, "upload", message)
            }
            Err(UploadError::Server) => server_error(),
            Err(UploadError::Closing) => fail(
                StatusCode::SERVICE_UNAVAILABLE,
                "closing",
                "The server is restarting. Try again shortly.",
            ),
        }
    }

    async fn receive(
        &self,
        state: &State,
        request: Request<Incoming>,
        shutdown: &watch::Receiver<bool>,
        channel: Option<&str>,
    ) -> Result<String, UploadError> {
        let mut form = Form::new(request).await?;
        let mut selected = None;
        while let Some(part) = form.next().await? {
            if selected.is_some() || part.name != "file" || part.filename.is_empty() {
                form.discard(
                    !part.name.is_empty() && part.filename.is_empty(),
                    !part.name.is_empty() && !part.filename.is_empty(),
                )
                .await?;
                continue;
            }

            let mime_type = mime::content_type(&part.filename, &part.content_type);
            let kind = match mime_type.split_once('/').map(|(kind, _)| kind) {
                Some(kind @ ("audio" | "image" | "video")) => kind,
                _ => "file",
            };
            if part.quoted_printable {
                selected = Some(Err(UploadError::Unsupported(
                    "Rust uploads do not support quoted-printable files.",
                )));
                form.discard(false, true).await?;
                continue;
            }
            let (stage, file) = tokio::task::block_in_place(|| Stage::create(&self.data))
                .map_err(|_| UploadError::Server)?;
            let mut file = tokio::fs::File::from_std(file);
            let mut size = 0;
            while let Some(bytes) = form.chunk().await? {
                size += bytes.len() as i64;
                if channel.is_some() && size as usize > crate::serve::channel_api::MEDIA_LIMIT {
                    return Err(UploadError::Unsupported("Channel media is limited to 100 MB."));
                }
                file.write_all(&bytes)
                    .await
                    .map_err(|_| UploadError::Incomplete)?;
            }
            form.charge_file(size as usize)?;
            file.flush().await.map_err(|_| UploadError::Incomplete)?;
            let record = Attachment {
                id: stage.id.clone(),
                kind: kind.into(),
                name: part.filename,
                mime_type,
                size,
                url: format!("/attachments/{}/content", stage.id),
                indexing_state: "pending".into(),
                ..Default::default()
            };
            selected = Some(Ok((stage, file, record)));
        }
        let (stage, file, mut record) = selected.ok_or(UploadError::Missing)??;
        file.sync_all().await.map_err(|_| UploadError::Incomplete)?;
        let staged = self.directory.join(stage.temp.to_str().map_err(|_| UploadError::Server)?);
        let poster = self.directory.join(format!("{}.jpg", record.id));
        if record.kind == "image"
            && let Some((width, height)) = crate::octet::output::image_size(&staged)
        {
            record.width = Some(f64::from(width));
            record.height = Some(f64::from(height));
        }
        if (record.kind == "image" || record.kind == "video")
            && crate::sandbox::thumbnail(&staged, &poster, &record.kind).await
        {
            record.thumbnail_url = Some(format!("/attachments/{}/thumbnail", record.id));
        }
        let path = self.directory.join(&record.id);
        let path = path.to_str().ok_or(UploadError::Server)?;
        let body = polymux_settings::to_json(&record).ok_or(UploadError::Server)?;

        // Complete publication under the request's admission permit even if the peer disconnects.
        tokio::task::block_in_place(|| {
            if *shutdown.borrow() {
                return Err(UploadError::Closing);
            }
            if let Err(error) = stage.publish(state, &record, path) {
                let _ = std::fs::remove_file(&poster);
                return Err(error);
            }
            if let Some(plugin) = channel {
                let _ = state.lock().unwrap().channel_media(&record.id, plugin);
            }
            Ok(format!("{body}\n"))
        })
    }
}

fn bad_upload(message: &'static str) -> Response<Body> {
    fail(StatusCode::BAD_REQUEST, "upload", message)
}

struct Stage {
    directory: File,
    temp: CString,
    id: String,
}

impl Stage {
    fn create(data: &File) -> io::Result<(Self, File)> {
        let root = data.as_raw_fd();
        // SAFETY: root is pinned and the name is a single NUL-terminated component.
        if unsafe { libc::mkdirat(root, c"attachments".as_ptr(), 0o700) } != 0 {
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::AlreadyExists {
                return Err(err);
            }
        }
        let directory = open_at(data, c"attachments", libc::O_DIRECTORY)?;
        data.sync_all()?;
        let mut bytes = [0; 16];
        SystemRandom::new()
            .fill(&mut bytes)
            .map_err(|_| io::Error::other("attachment randomness unavailable"))?;
        let id: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let temp = CString::new(format!(".upload-{id}")).unwrap();
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_CLOEXEC | libc::O_NOFOLLOW;
        // SAFETY: the directory and name remain valid; a successful open transfers the fd.
        let fd = unsafe { libc::openat(directory.as_raw_fd(), temp.as_ptr(), flags, 0o600) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = unsafe { File::from_raw_fd(fd) };
        Ok((
            Self {
                directory,
                temp,
                id,
            },
            file,
        ))
    }

    fn publish(&self, state: &State, record: &Attachment, path: &str) -> Result<(), UploadError> {
        let name = CString::new(record.id.as_str()).unwrap();
        let dir = self.directory.as_raw_fd();
        // SAFETY: both names and the directory fd live through linkat. The final name cannot replace a file.
        if unsafe { libc::linkat(dir, self.temp.as_ptr(), dir, name.as_ptr(), 0) } != 0 {
            return Err(UploadError::Server);
        }
        // Commit only once the complete file is durable. A process crash before the insert
        // may leave unreferenced bytes; no committed row can point at a partial upload.
        if self.unlink(&self.temp).is_err()
            || self.directory.sync_all().is_err()
            || state
                .lock()
                .unwrap()
                .insert_attachment(record, path)
                .is_err()
        {
            let _ = self.unlink(&name);
            let _ = self.directory.sync_all();
            return Err(UploadError::Server);
        }
        Ok(())
    }

    fn unlink(&self, name: &CStr) -> io::Result<()> {
        // SAFETY: the pinned fd and NUL-terminated name remain valid through unlinkat.
        if unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), 0) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        let _ = self.unlink(&self.temp);
    }
}
