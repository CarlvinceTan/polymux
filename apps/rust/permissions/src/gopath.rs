//! Go's path/filepath on Unix, which the rules rely on. Paths are UTF-8 strings.

use std::fs;

const SEP: char = '/';

pub fn is_abs(path: &str) -> bool {
    path.starts_with(SEP)
}

/// filepath.Clean.
pub fn clean(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let rooted = path.starts_with(SEP);
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(SEP) {
        match part {
            "" | "." => {}
            ".." => {
                if parts.last().is_some_and(|last| *last != "..") {
                    parts.pop();
                } else if !rooted {
                    parts.push("..");
                }
            }
            _ => parts.push(part),
        }
    }
    let body = parts.join("/");
    match (rooted, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".to_string(),
        (false, false) => body,
    }
}

/// filepath.Join.
pub fn join(elems: &[&str]) -> String {
    match elems.iter().position(|e| !e.is_empty()) {
        Some(at) => clean(&elems[at..].join("/")),
        None => String::new(),
    }
}

/// filepath.Dir.
pub fn dir(path: &str) -> String {
    let end = path.rfind(SEP).map_or(0, |i| i + 1);
    clean(&path[..end])
}

/// filepath.Base.
pub fn base(path: &str) -> String {
    if path.is_empty() {
        return ".".to_string();
    }
    let trimmed = path.trim_end_matches(SEP);
    if trimmed.is_empty() {
        return "/".to_string();
    }
    match trimmed.rfind(SEP) {
        Some(i) => trimmed[i + 1..].to_string(),
        None => trimmed.to_string(),
    }
}

/// filepath.EvalSymlinks: resolves links without making the path absolute.
pub fn eval_symlinks(path: &str) -> Result<String, std::io::Error> {
    let mut path = path.to_string();
    let mut dest = String::new();
    let mut links = 0;
    let mut start = 0;
    let mut vol_len = 0;
    if path.starts_with(SEP) {
        vol_len = 1;
        dest.push(SEP);
        start = 1;
    }
    let mut end;
    while start < path.len() {
        while start < path.len() && path.as_bytes()[start] == b'/' {
            start += 1;
        }
        end = start;
        while end < path.len() && path.as_bytes()[end] != b'/' {
            end += 1;
        }
        if end == start {
            break;
        }
        let part = path[start..end].to_string();
        if part == "." {
            start = end;
            continue;
        }
        if part == ".." {
            let r = dest[vol_len..].rfind(SEP).map(|i| i + vol_len);
            match r {
                Some(r) if &dest[r + 1..] != ".." => dest.truncate(r),
                _ => {
                    if dest.len() > vol_len {
                        dest.push(SEP);
                    }
                    dest.push_str("..");
                }
            }
            start = end;
            continue;
        }
        if dest.len() > vol_len && !dest.ends_with(SEP) {
            dest.push(SEP);
        }
        dest.push_str(&part);
        let meta = fs::symlink_metadata(&dest)?;
        if !meta.file_type().is_symlink() {
            if !meta.is_dir() && end < path.len() {
                return Err(std::io::Error::from_raw_os_error(20));
            }
            start = end;
            continue;
        }
        links += 1;
        if links > 255 {
            return Err(std::io::Error::other("EvalSymlinks: too many links"));
        }
        let link = fs::read_link(&dest)?;
        let link = link.to_string_lossy().into_owned();
        path = format!("{}{}", link, &path[end..]);
        if link.starts_with(SEP) {
            dest = SEP.to_string();
            start = 1;
            vol_len = 1;
        } else {
            match dest[vol_len..].rfind(SEP).map(|i| i + vol_len) {
                None => dest.truncate(vol_len),
                Some(r) => dest.truncate(r),
            }
            start = 0;
        }
    }
    Ok(clean(&dest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_go() {
        assert_eq!(clean(""), ".");
        assert_eq!(clean("/a/../.."), "/");
        assert_eq!(clean("a/../.."), "..");
        assert_eq!(clean("//a//b/./c/"), "/a/b/c");
        assert_eq!(join(&["", ""]), "");
        assert_eq!(join(&["", "x"]), "x");
        assert_eq!(join(&["/work", ".."]), "/");
        assert_eq!(dir("/a/b/"), "/a/b");
        assert_eq!(dir("x"), ".");
        assert_eq!(dir("/x"), "/");
        assert_eq!(base("/a/b/"), "b");
        assert_eq!(base("///"), "/");
        assert_eq!(base(""), ".");
    }
}
