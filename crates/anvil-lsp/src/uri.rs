//! Conversion between POSIX filesystem paths and `file://` URIs.

use std::path::{Component, Path, PathBuf};

use crate::error::{LspError, Result};

/// Lexically normalize `.` and `..` components in a POSIX path without touching symlinks.
pub fn clean_posix_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let mut has_root = false;
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => {
                out.push(comp.as_os_str());
                has_root = true;
            }
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir) => {
                    // At `/`, `..` stays at `/`.
                }
                _ => {
                    if !has_root {
                        out.push(comp.as_os_str());
                    }
                }
            },
            Component::Normal(seg) => out.push(seg),
        }
    }
    if out.as_os_str().is_empty() {
        if has_root {
            PathBuf::from("/")
        } else {
            PathBuf::from(".")
        }
    } else {
        out
    }
}

/// Convert an absolute (or relative, made absolute) path into a `file://` URI.
pub fn path_to_uri(path: &Path) -> Result<String> {
    let abs = if path.is_absolute() {
        clean_posix_path(path)
    } else {
        let joined = std::path::absolute(path)
            .map_err(|e| LspError::InvalidPath(format!("{}: {e}", path.display())))?;
        clean_posix_path(&joined)
    };

    let raw = abs.to_string_lossy();
    if raw.starts_with('/') {
        let encoded = percent_encode_path(&raw);
        return Ok(format!("file://{encoded}"));
    }

    Err(LspError::InvalidPath(format!(
        "cannot convert '{}' to file:// URI",
        abs.display()
    )))
}

/// Convert a `file://` URI back into a local POSIX [`PathBuf`].
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let path_part = if rest.len() >= 10 && rest[..10].eq_ignore_ascii_case("localhost/") {
        format!("/{}", &rest[10..])
    } else if rest.starts_with('/') {
        rest.to_string()
    } else {
        return None;
    };

    let decoded = percent_decode(&path_part)?;
    Some(clean_posix_path(Path::new(&decoded)))
}

/// Normalise a `file://` URI for map lookup (case-sensitive on Unix).
pub fn normalize_uri(uri: &str) -> String {
    if let Some(path) = uri_to_path(uri) {
        let s = path.to_string_lossy();
        let trimmed = s.trim_end_matches('/');
        return if trimmed.is_empty() && s.starts_with('/') {
            "/".to_string()
        } else {
            trimmed.to_string()
        };
    }
    uri.to_string()
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escape = (bytes[i] == b'%' && i + 2 < bytes.len())
            .then(|| Some((from_hex(bytes[i + 1])?, from_hex(bytes[i + 2])?)))
            .flatten();
        if let Some((hi, lo)) = escape {
            let b = (hi << 4) | lo;
            if b == 0 {
                return None;
            }
            out.push(b);
            i += 3;
        } else {
            if bytes[i] == 0 {
                return None;
            }
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_uri_round_trip() {
        let uri = path_to_uri(Path::new("/home/eli/my project/main.rs")).unwrap();
        assert_eq!(uri, "file:///home/eli/my%20project/main.rs");
        let back = uri_to_path(&uri).unwrap();
        assert_eq!(back, PathBuf::from("/home/eli/my project/main.rs"));
    }

    #[test]
    fn localhost_and_stray_percent_work() {
        assert_eq!(
            uri_to_path("file://LOCALHOST/home/eli/a.c").unwrap(),
            PathBuf::from("/home/eli/a.c")
        );
        assert_eq!(
            uri_to_path("file:///home/eli/100%25/50%done.rs").unwrap(),
            PathBuf::from("/home/eli/100%/50%done.rs")
        );
        assert_eq!(uri_to_path("file:///home/eli/a%00.rs"), None);
    }

    #[test]
    fn normalize_uri_preserves_unix_case_and_collapses_dot_segments() {
        assert_ne!(
            normalize_uri("file:///home/eli/Foo.rs"),
            normalize_uri("file:///home/eli/foo.rs")
        );
        assert_eq!(
            normalize_uri("file:///home/eli/dir/"),
            normalize_uri("file:///home/eli/dir")
        );
        assert_eq!(
            path_to_uri(Path::new("/home/eli/proj/./src/../src/lib.rs")).unwrap(),
            "file:///home/eli/proj/src/lib.rs"
        );
        assert_eq!(
            normalize_uri("file:///home/eli/proj/./src/lib.rs"),
            normalize_uri("file:///home/eli/proj/src/lib.rs")
        );
        assert_eq!(
            normalize_uri("file:///home/eli/proj/src/../src/lib.rs"),
            normalize_uri("file:///home/eli/proj/src/lib.rs")
        );
        assert_eq!(clean_posix_path(Path::new("/../../a")), PathBuf::from("/a"));
    }
}
