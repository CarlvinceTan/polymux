use super::settings::{Fields, json_text};
use crate::{Body, State, fail, full, response};
use http_body_util::BodyExt;
use hyper::{Method, Request, Response, StatusCode, body::Incoming, header};
use percent_encoding::percent_decode_str;
use polymux_providers::{hex, sha256};
use polymux_store::{Attachment, ReplyContext};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize, de::Error as _};
use serde_json::value::RawValue;
use std::{
    borrow::Cow,
    ffi::{CStr, CString},
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::fs::OpenOptionsExt,
    },
    path::Path,
    sync::Mutex,
};

const LIMIT: usize = 1 << 20;
const DIRECTORY: &CStr = c"drafts";

#[derive(Default, Serialize)]
struct Draft {
    revision: i64,
    #[serde(rename = "writeID")]
    write_id: String,
    value: Value,
}

#[derive(Default, Serialize)]
struct Value {
    text: String,
    mentions: Option<Vec<Mention>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<ReplyContext>,
}

#[derive(Default, Serialize)]
struct Mention {
    id: String,
    text: String,
    location: i64,
    length: i64,
}

impl Draft {
    fn valid(&self) -> bool {
        let units = self.value.text.encode_utf16().count() as i64;
        self.revision >= 0
            && (16..=64).contains(&self.write_id.len())
            && self.value.text.len() <= 128 << 10
            && self.value.mentions.as_ref().is_none_or(|mentions| {
                mentions.len() <= 128
                    && mentions.iter().all(|span| {
                        (0..=units).contains(&span.location)
                            && (0..=units - span.location).contains(&span.length)
                    })
            })
    }
}

pub(super) fn target(path: &str) -> Option<Cow<'_, str>> {
    let mut parts = path.strip_prefix('/')?.split('/');
    let threads = parts.next()?;
    let id = parts.next()?;
    let draft = parts.next()?;
    if id.is_empty()
        || parts.next().is_some()
        || !percent_decode_str(threads).eq(b"threads".iter().copied())
        || !percent_decode_str(draft).eq(b"draft".iter().copied())
    {
        return None;
    }
    percent_decode_str(id).decode_utf8().ok()
}

pub(super) struct Files {
    root: File,
    serial: Mutex<()>,
}

impl Files {
    pub(super) fn new(data: &Path) -> io::Result<Self> {
        let root = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(data)?;
        Ok(Self {
            root,
            serial: Mutex::new(()),
        })
    }

    pub(super) async fn request(
        &self,
        state: &State,
        id: String,
        request: Request<Incoming>,
    ) -> Response<Body> {
        let method = request.method().clone();
        let payload = match method {
            Method::PUT => read_put(request.into_body()).await.map(Some),
            Method::GET | Method::HEAD => Ok(None),
            _ => {
                let mut reply = response(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "text/plain; charset=utf-8",
                    full("Method Not Allowed\n"),
                );
                reply.headers_mut().insert(
                    header::ALLOW,
                    header::HeaderValue::from_static("GET, HEAD, PUT"),
                );
                return reply;
            }
        };
        let mut reply = match payload {
            Err(reply) => reply,
            // Complete the file transaction before the request's maintenance permit drops.
            Ok(next) => tokio::task::block_in_place(|| {
                self.apply(state, &id, &method, next).unwrap_or_else(|err| {
                    eprintln!("draft request failed: {err}");
                    fail(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "server",
                        "The server could not complete this request.",
                    )
                })
            }),
        };
        reply.headers_mut().insert(
            header::CACHE_CONTROL,
            header::HeaderValue::from_static("no-store"),
        );
        // Hyper handles HEAD's wire body and derives Content-Length from the representation.
        reply
    }

    fn apply(
        &self,
        state: &State,
        id: &str,
        method: &Method,
        next: Option<Draft>,
    ) -> super::Result<Response<Body>> {
        let _serial = self.serial.lock().unwrap();
        if !state.lock().unwrap().has_thread(id)? {
            return Ok(fail(
                StatusCode::NOT_FOUND,
                "not_found",
                "Conversation not found.",
            ));
        }
        let name = CString::new(format!("{}.json", hex(&sha256(id.as_bytes())))).unwrap();
        let dir = match open_at(&self.root, DIRECTORY, libc::O_RDONLY | libc::O_DIRECTORY) {
            Ok(dir) => Some(dir),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let current = load(dir.as_ref(), &name)?;
        let (status, value) = match next {
            None if *method == Method::GET || current.write_id.is_empty() => {
                (StatusCode::OK, current)
            }
            None if current.revision == 0 => {
                // Go would fall through to a write here; HEAD must remain read-only.
                return Err("revision-zero draft has a write ID".into());
            }
            None => (StatusCode::CONFLICT, current),
            Some(next) if next.write_id == current.write_id => {
                // A previous rename may be visible even if its directory sync failed.
                dir.as_ref()
                    .ok_or("draft directory is missing")?
                    .sync_all()?;
                (StatusCode::OK, current)
            }
            Some(next) if next.revision != current.revision => (StatusCode::CONFLICT, current),
            Some(mut next) => {
                next.revision = next.revision.wrapping_add(1);
                next.value.mentions.get_or_insert_with(Vec::new);
                let data = encode(&next)?;
                let dir = match dir {
                    Some(dir) => dir,
                    None => make_dir(&self.root)?,
                };
                self.root.sync_all()?;
                save(&dir, &name, data.as_bytes())?;
                return Ok(json_reply(StatusCode::OK, data));
            }
        };
        Ok(json_reply(status, encode(&value)?))
    }
}

fn json_reply(status: StatusCode, mut json: String) -> Response<Body> {
    json.push('\n');
    response(status, "application/json", full(json))
}

fn encode(draft: &Draft) -> super::Result<String> {
    polymux_settings::to_json(draft).ok_or_else(|| "draft could not be encoded".into())
}

fn load(dir: Option<&File>, name: &CStr) -> super::Result<Draft> {
    let mut draft = Draft::default();
    draft.value.mentions = Some(Vec::new());
    let Some(dir) = dir else {
        return Ok(draft);
    };
    let mut file = match open_at(dir, name, libc::O_RDONLY | libc::O_NONBLOCK) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(draft),
        Err(err) => return Err(err.into()),
    };
    if !file.metadata()?.is_file() {
        return Err("draft is not a regular file".into());
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    let data = json_text(&data);
    let raw = serde_json::from_slice::<&RawValue>(&data)?;
    decode(raw, &mut draft, false)?;
    Ok(draft)
}

fn make_dir(root: &File) -> io::Result<File> {
    // SAFETY: root is pinned; DIRECTORY is a single NUL-terminated component.
    if unsafe { libc::mkdirat(root.as_raw_fd(), DIRECTORY.as_ptr(), 0o700) } != 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
    }
    open_at(root, DIRECTORY, libc::O_RDONLY | libc::O_DIRECTORY)
}

fn open_at(dir: &File, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_CLOEXEC | libc::O_NOFOLLOW;
    // SAFETY: dir and name live through openat, which transfers its successful fd.
    let fd = unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), flags, 0o600) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn save(dir: &File, name: &CStr, data: &[u8]) -> io::Result<()> {
    let mut nonce = [0; 16];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| io::Error::other("draft randomness unavailable"))?;
    let temp = CString::new(format!(".draft-{}", hex(&nonce))).unwrap();
    let mut file = open_at(dir, &temp, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)?;
    let fd = dir.as_raw_fd();
    let publish = file
        .write_all(data)
        .and_then(|()| file.sync_all())
        .and_then(|()| {
            // SAFETY: both names and the pinned directory fd remain live through renameat.
            if unsafe { libc::renameat(fd, temp.as_ptr(), fd, name.as_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    if publish.is_err() {
        // SAFETY: the temporary name and its directory fd remain live through unlinkat.
        unsafe { libc::unlinkat(fd, temp.as_ptr(), 0) };
    }
    publish?;
    dir.sync_all()
}

async fn read_put(mut body: Incoming) -> Result<Draft, Response<Body>> {
    let mut bytes = Vec::new();
    let mut complete = true;
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            complete = false;
            break;
        };
        if let Ok(data) = frame.into_data() {
            let remaining = LIMIT - bytes.len();
            bytes.extend_from_slice(&data[..data.len().min(remaining)]);
            if data.len() > remaining {
                complete = false;
                break;
            }
        }
    }
    let json = json_text(&bytes);
    let mut input = serde_json::Deserializer::from_slice(&json);
    let mut draft = Draft::default();
    <&RawValue>::deserialize(&mut input)
        .and_then(|raw| decode(raw, &mut draft, true))
        .map_err(|_| {
            fail(
                StatusCode::BAD_REQUEST,
                "invalid_request",
                "Invalid JSON request.",
            )
        })?;
    if !complete || input.end().is_err() {
        return Err(fail(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "Expected one JSON object.",
        ));
    }
    if !draft.valid() {
        return Err(fail(StatusCode::BAD_REQUEST, "draft", "Invalid draft."));
    }
    Ok(draft)
}

type JsonResult<T> = serde_json::Result<T>;

fn object(
    raw: &RawValue,
    strict: bool,
    mut field: impl FnMut(&str, &RawValue) -> JsonResult<bool>,
) -> JsonResult<()> {
    // Go applies repeated fields in order and merges non-null struct values.
    if let Some(Fields(fields)) = serde_json::from_str(raw.get())? {
        for (name, raw) in fields {
            if !field(&name, &raw)? && strict {
                return Err(serde_json::Error::custom("unknown draft field"));
            }
        }
    }
    Ok(())
}

fn decode(raw: &RawValue, draft: &mut Draft, strict: bool) -> JsonResult<()> {
    let mut mention_count = draft.value.mentions.as_ref().map_or(0, Vec::len);
    object(raw, strict, |name, raw| {
        match name {
            "revision" => assign(&mut draft.revision, raw)?,
            "writeid" => assign(&mut draft.write_id, raw)?,
            "value" => value(raw, &mut draft.value, &mut mention_count, strict)?,
            _ => return Ok(false),
        }
        Ok(true)
    })?;
    if let Some(mentions) = &mut draft.value.mentions {
        mentions.truncate(mention_count);
    }
    Ok(())
}

fn value(
    raw: &RawValue,
    value: &mut Value,
    mention_count: &mut usize,
    strict: bool,
) -> JsonResult<()> {
    object(raw, strict, |name, raw| {
        match name {
            "text" => assign(&mut value.text, raw)?,
            "mentions" => {
                if let Some(items) = serde_json::from_str::<Option<Vec<&RawValue>>>(raw.get())? {
                    *mention_count = items.len();
                    let mentions = value.mentions.get_or_insert_with(Vec::new);
                    // Go reuses slice entries across duplicate fields, including after
                    // a nonempty shrink. An explicit empty slice discards that storage.
                    if items.is_empty() || items.len() > mentions.len() {
                        mentions.resize_with(items.len(), Mention::default);
                    }
                    for (mention, raw) in mentions.iter_mut().zip(items) {
                        object(raw, strict, |name, raw| {
                            match name {
                                "id" => assign(&mut mention.id, raw)?,
                                "text" => assign(&mut mention.text, raw)?,
                                "location" => assign(&mut mention.location, raw)?,
                                "length" => assign(&mut mention.length, raw)?,
                                _ => return Ok(false),
                            }
                            Ok(true)
                        })?;
                    }
                } else {
                    value.mentions = None;
                }
            }
            "reply" if raw.get() == "null" => value.reply = None,
            "reply" => reply(
                raw,
                value.reply.get_or_insert_with(ReplyContext::default),
                strict,
            )?,
            _ => return Ok(false),
        }
        Ok(true)
    })
}

fn reply(raw: &RawValue, reply: &mut ReplyContext, strict: bool) -> JsonResult<()> {
    object(raw, strict, |name, raw| {
        match name {
            "messageid" => assign(&mut reply.message_id, raw)?,
            "role" => assign(&mut reply.role, raw)?,
            "text" => assign(&mut reply.text, raw)?,
            "agentid" => reply.agent_id = scalar(raw)?,
            "partindex" => reply.part_index = scalar(raw)?,
            "attachment" if raw.get() == "null" => reply.attachment = None,
            "attachment" => attachment(
                raw,
                reply.attachment.get_or_insert_with(Attachment::default),
                strict,
            )?,
            _ => return Ok(false),
        }
        Ok(true)
    })
}

fn attachment(raw: &RawValue, item: &mut Attachment, strict: bool) -> JsonResult<()> {
    object(raw, strict, |name, raw| {
        match name {
            "id" => assign(&mut item.id, raw)?,
            "kind" => assign(&mut item.kind, raw)?,
            "name" => assign(&mut item.name, raw)?,
            "mimetype" => assign(&mut item.mime_type, raw)?,
            "size" => assign(&mut item.size, raw)?,
            "url" => assign(&mut item.url, raw)?,
            "thumbnailurl" => item.thumbnail_url = scalar(raw)?,
            "extractedtext" => item.extracted_text = scalar(raw)?,
            "indexingstate" => assign(&mut item.indexing_state, raw)?,
            "width" => item.width = scalar(raw)?,
            "height" => item.height = scalar(raw)?,
            _ => return Ok(false),
        }
        Ok(true)
    })
}

fn assign<T: Scalar>(field: &mut T, raw: &RawValue) -> JsonResult<()> {
    if let Some(value) = scalar(raw)? {
        *field = value;
    }
    Ok(())
}

fn scalar<T: Scalar>(raw: &RawValue) -> JsonResult<Option<T>> {
    (raw.get() != "null")
        .then(|| T::parse(raw.get()))
        .transpose()
}

trait Scalar: Sized {
    fn parse(raw: &str) -> JsonResult<Self>;
}

impl Scalar for i64 {
    fn parse(raw: &str) -> JsonResult<Self> {
        raw.parse().map_err(serde_json::Error::custom)
    }
}

impl Scalar for f64 {
    fn parse(raw: &str) -> JsonResult<Self> {
        // RawValue guarantees JSON syntax; Go rounds directly from the decimal token.
        raw.parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .ok_or_else(|| serde_json::Error::custom("invalid draft dimension"))
    }
}

impl Scalar for String {
    fn parse(raw: &str) -> JsonResult<Self> {
        serde_json::from_str(raw)
    }
}
