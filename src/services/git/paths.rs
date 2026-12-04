//! Round-trip Git's byte paths through the UI's string identifiers. Ordinary
//! UTF-8 paths keep their spelling. Quote ambiguous names using Git-style
//! double quotes, backslashes, and three-digit octal byte escapes.
use std::{
    borrow::Cow,
    path::{Path, PathBuf},
};

pub(super) fn from_bytes(bytes: &[u8]) -> String {
    if let Ok(name) = std::str::from_utf8(bytes) {
        if !name.starts_with('"') {
            return name.to_owned();
        }
    }
    use std::fmt::Write;
    let mut name = String::from("\"");
    for &byte in bytes {
        match byte {
            b'"' | b'\\' => {
                name.push('\\');
                name.push(char::from(byte));
            }
            32..=126 => name.push(char::from(byte)),
            _ => {
                write!(name, "\\{byte:03o}").unwrap();
            }
        }
    }
    name.push('"');
    name
}

pub(super) fn bytes(name: &str) -> Cow<'_, [u8]> {
    fn unquote(quoted: &str) -> Option<Vec<u8>> {
        let mut input = quoted.strip_prefix('"')?.strip_suffix('"')?.bytes();
        let mut out = Vec::new();
        while let Some(byte) = input.next() {
            if byte != b'\\' {
                out.push(byte);
                continue;
            }
            match input.next()? {
                byte @ (b'"' | b'\\') => out.push(byte),
                high @ b'0'..=b'3' => {
                    let middle = char::from(input.next()?).to_digit(8)? as u8;
                    let low = char::from(input.next()?).to_digit(8)? as u8;
                    out.push((high - b'0') * 64 + middle * 8 + low);
                }
                _ => return None,
            }
        }
        Some(out)
    }
    if let Some(raw) = unquote(name) {
        if !raw.contains(&0) && from_bytes(&raw) == name {
            return Cow::Owned(raw);
        }
    }
    Cow::Borrowed(name.as_bytes())
}

pub(super) fn display(path: &Path) -> String {
    from_bytes(path.as_os_str().as_encoded_bytes())
}

pub(super) fn native(name: &str) -> PathBuf {
    native_bytes(&bytes(name))
}

pub(super) fn native_bytes(bytes: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        Path::new(OsStr::from_bytes(bytes)).to_owned()
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
    }
}
