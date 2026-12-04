use super::{mime, value};
use http_body_util::{BodyExt, Limited};
use hyper::{Request, body::Incoming, header};

const BODY_LIMIT: usize = 128 << 20;
const FORM_MEMORY: usize = 18 << 20;
const PART_LIMIT: usize = 1000;
const HEADER_LIMIT: usize = 10_000;
const LINE_LIMIT: usize = 4096;

pub(in crate::serve) struct Invalid;
type Result<T> = std::result::Result<T, Invalid>;

pub(in crate::serve) struct Form {
    body: Limited<Incoming>,
    buffer: Vec<u8>,
    boundary: Vec<u8>,
    marker: Vec<u8>,
    newline: &'static [u8],
    eof: bool,
    ended: bool,
    part_done: bool,
    parts: usize,
    memory: usize,
    file_memory: usize,
    headers: usize,
}

pub(in crate::serve) struct Part {
    pub(in crate::serve) name: String,
    pub(in crate::serve) filename: String,
    pub(in crate::serve) content_type: String,
    pub(in crate::serve) quoted_printable: bool,
}

impl Form {
    pub(in crate::serve) async fn new(request: Request<Incoming>) -> Result<Self> {
        let (media, params) =
            mime::parse(value(request.headers(), header::CONTENT_TYPE)).ok_or(Invalid)?;
        let boundary = params.get("boundary").ok_or(Invalid)?;
        if media != "multipart/form-data"
            || !(1..=70).contains(&boundary.len())
            || !boundary.bytes().all(|b| (b' '..=b'~').contains(&b))
            || boundary.ends_with(' ')
            || value(request.headers(), header::CONTENT_LENGTH)
                .parse::<usize>()
                .is_ok_and(|size| size > BODY_LIMIT)
        {
            return Err(Invalid);
        }
        let mut form = Self {
            body: Limited::new(request.into_body(), BODY_LIMIT),
            buffer: Vec::new(),
            boundary: format!("--{boundary}").into_bytes(),
            marker: Vec::new(),
            newline: b"\r\n",
            eof: false,
            ended: false,
            part_done: true,
            parts: PART_LIMIT,
            memory: FORM_MEMORY,
            file_memory: 8 << 20,
            headers: HEADER_LIMIT,
        };
        loop {
            let line = form.line(LINE_LIMIT).await?;
            let Some(suffix) = line.strip_prefix(form.boundary.as_slice()) else {
                continue;
            };
            if suffix.ends_with(b"\n") && !suffix.ends_with(b"\r\n") {
                form.newline = b"\n";
            }
            if let Some(final_boundary) = delimiter(suffix, form.newline) {
                form.ended = final_boundary;
                form.marker.extend_from_slice(form.newline);
                form.marker.extend_from_slice(&form.boundary);
                return Ok(form);
            }
        }
    }

    pub(in crate::serve) async fn next(&mut self) -> Result<Option<Part>> {
        debug_assert!(self.part_done);
        if self.ended {
            // Count the epilogue too, including when the client does not send Content-Length.
            self.buffer.clear();
            while self.recv().await? {
                self.buffer.clear();
            }
            return Ok(None);
        }
        self.parts = self.parts.checked_sub(1).ok_or(Invalid)?;

        let mut headers: Vec<(String, String)> = Vec::new();
        let mut budget = self.memory;
        let mut header_count = self.headers;
        loop {
            let line = self.line(budget).await?;
            let line = line.strip_suffix(b"\n").ok_or(Invalid)?;
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if line.is_empty() {
                break;
            }
            budget = budget.checked_sub(line.len() + 2).ok_or(Invalid)?;
            if line.iter().any(|b| (*b < b' ' && *b != b'\t') || *b == 127) {
                return Err(Invalid);
            }
            let line = String::from_utf8_lossy(line);
            if line.starts_with([' ', '\t']) {
                let (_, value) = headers.last_mut().ok_or(Invalid)?;
                value.push(' ');
                value.push_str(line.trim_matches([' ', '\t']));
                continue;
            }
            header_count = header_count.checked_sub(1).ok_or(Invalid)?;
            let (key, value) = line.split_once(':').ok_or(Invalid)?;
            let key = key.trim_end_matches([' ', '\t']);
            if !mime::is_token(key) {
                return Err(Invalid);
            }
            headers.push((
                key.to_ascii_lowercase(),
                value.trim_matches([' ', '\t']).to_owned(),
            ));
        }
        let get = |key| {
            headers
                .iter()
                .find(|(name, _)| name == key)
                .map_or("", |(_, value)| value.as_str())
        };
        let mut part = Part {
            name: String::new(),
            filename: String::new(),
            content_type: get("content-type").to_owned(),
            quoted_printable: get("content-transfer-encoding")
                .eq_ignore_ascii_case("quoted-printable"),
        };
        if let Some((disposition, mut params)) = mime::parse(get("content-disposition"))
            && disposition == "form-data"
        {
            part.name = params.remove("name").unwrap_or_default();
            if let Some(filename) = params.remove("filename").filter(|name| !name.is_empty()) {
                let filename = filename.trim_end_matches('/');
                part.filename = if filename.is_empty() {
                    "/"
                } else {
                    filename.rsplit('/').next().unwrap()
                }
                .to_owned();
            }
        }
        if !part.name.is_empty() {
            self.charge(part.name.len() + 200)?;
            if !part.filename.is_empty() {
                self.headers = header_count;
                // Include MIME metadata in the same aggregate budget as non-file values.
                let size: usize = headers
                    .iter()
                    .map(|(key, value)| key.len() + value.len() + 200)
                    .sum();
                self.charge(size + 300)?;
            }
        }
        self.part_done = false;
        Ok(Some(part))
    }

    fn charge(&mut self, size: usize) -> Result<()> {
        self.memory = self.memory.checked_sub(size).ok_or(Invalid)?;
        Ok(())
    }

    pub(in crate::serve) fn charge_file(&mut self, size: usize) -> Result<()> {
        if size <= self.file_memory {
            self.file_memory -= size;
            self.charge(size)?;
        }
        Ok(())
    }

    pub(in crate::serve) async fn discard(&mut self, value: bool, file: bool) -> Result<()> {
        let mut size = 0;
        while let Some(bytes) = self.chunk().await? {
            size += bytes.len();
            if value && size > self.memory {
                return Err(Invalid);
            }
        }
        if value {
            self.charge(size)?;
        } else if file {
            self.charge_file(size)?;
        }
        Ok(())
    }

    pub(in crate::serve) async fn chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.part_done {
            return Ok(None);
        }
        loop {
            let marker = self.marker.as_slice();
            let candidate = find_boundary(&self.buffer, marker);
            if let Some(start) = candidate {
                if start != 0 {
                    return Ok(Some(self.take(start)));
                }
                let end = marker.len();
                let suffix = &self.buffer[end..];
                match suffix {
                    [] | [b'-'] if !self.eof => {}
                    [] | [b' ' | b'\t' | b'\r' | b'\n', ..] | [b'-', b'-', ..] => {
                        self.buffer.drain(..end);
                        let line = self.line(LINE_LIMIT).await?;
                        self.ended = delimiter(&line, self.newline).ok_or(Invalid)?;
                        self.part_done = true;
                        return Ok(None);
                    }
                    _ => return Err(Invalid),
                }
            } else {
                let safe = self.buffer.len().saturating_sub(marker.len() - 1);
                if safe != 0 {
                    return Ok(Some(self.take(safe)));
                }
            }
            if !self.recv().await? && self.buffer.is_empty() {
                return Err(Invalid);
            }
            if self.eof && candidate.is_none() {
                return Err(Invalid);
            }
        }
    }

    fn take(&mut self, size: usize) -> Vec<u8> {
        self.buffer.drain(..size).collect()
    }

    async fn recv(&mut self) -> Result<bool> {
        if self.eof {
            return Ok(false);
        }
        while let Some(frame) = self.body.frame().await {
            if let Ok(data) = frame.map_err(|_| Invalid)?.into_data()
                && !data.is_empty()
            {
                self.buffer.extend_from_slice(&data);
                return Ok(true);
            }
        }
        self.eof = true;
        Ok(false)
    }

    async fn line(&mut self, limit: usize) -> Result<Vec<u8>> {
        let mut searched = 0;
        loop {
            if let Some(offset) = self.buffer[searched..].iter().position(|b| *b == b'\n') {
                let size = searched + offset + 1;
                return (size <= limit).then(|| self.take(size)).ok_or(Invalid);
            }
            searched = self.buffer.len();
            if searched > limit {
                return Err(Invalid);
            }
            if self.eof {
                return (searched != 0).then(|| self.take(searched)).ok_or(Invalid);
            }
            self.recv().await?;
        }
    }
}

fn find_boundary(bytes: &[u8], marker: &[u8]) -> Option<usize> {
    let end = bytes.len().checked_sub(marker.len())? + 1;
    let mut offset = 0;
    loop {
        let rest = &bytes[offset..end];
        // SAFETY: memchr reads only the bytes in rest, returning null or a pointer into rest.
        let found = unsafe { libc::memchr(rest.as_ptr().cast(), marker[0].into(), rest.len()) };
        if found.is_null() {
            return None;
        }
        offset += found.addr() - rest.as_ptr().addr();
        if let Some(suffix) = bytes[offset..].strip_prefix(marker)
            && matches!(
                suffix,
                [] | [b'-'] | [b' ' | b'\t' | b'\r' | b'\n', ..] | [b'-', b'-', ..]
            )
        {
            return Some(offset);
        }
        offset += 1;
    }
}

fn delimiter(suffix: &[u8], newline: &[u8]) -> Option<bool> {
    let final_boundary = suffix.starts_with(b"--");
    let suffix = if final_boundary { &suffix[2..] } else { suffix };
    let padding = suffix
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t'))
        .count();
    let rest = &suffix[padding..];
    (rest == newline || final_boundary && rest.is_empty()).then_some(final_boundary)
}
