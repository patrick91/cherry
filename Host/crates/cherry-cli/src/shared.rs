//! `cherry host file ID PATH`: prints a picture or PDF the agent a session
//! runs showed its user, for Cherry for iOS to show in the conversation.
//! Local only; never starts a host.
//!
//! It prints the file only when all of these hold, and fails otherwise:
//!
//! - the session's agent conversation (`transcript.rs`, its latest
//!   `transcript::MAX_LIMIT` entries) names PATH: as it is, from `~/` for
//!   one under HOME, or relative to the session's folder for one in it, in
//!   a message, a tool call or a tool's result; or PATH is one of this
//!   user's uploads (`upload.rs`), which the phone sent;
//! - PATH is absolute (or `~/…`, under HOME) and, links followed, a regular file of at most
//!   `MAX_BYTES`;
//! - its first bytes are a PNG, JPEG, GIF, WebP, HEIC or PDF's.
//!
//! So a phone's key reads what an agent's conversation already pointed at,
//! and only pictures and PDFs of it, never any file it names.
use crate::transcript::Entry;
use anyhow::{bail, Context, Result};
use std::{
    io::{Read, Write},
    path::Path,
};

/// The largest file shown.
pub const MAX_BYTES: u64 = 32 * 1024 * 1024;

/// Whether `entries` name `path`: as it is, from `~/` under `home`, or
/// relative to one of `dirs` (the session's folder and the one its program
/// last reported) for one in it (`./x.png` and `x.png` alike).
pub fn named(entries: &[Entry], path: &str, dirs: &[&str], home: Option<&str>) -> bool {
    let mut forms = vec![path.to_owned()];
    if let Some(rest) = home.and_then(|home| strip_dir(path, home)) {
        forms.push(format!("~/{rest}"));
    }
    for dir in dirs {
        if let Some(rest) = strip_dir(path, dir) {
            forms.push(rest.to_owned());
        }
    }
    entries.iter().any(|entry| {
        texts(entry)
            .into_iter()
            .any(|text| forms.iter().any(|form| mentions(text, form)))
    })
}

/// The folder a program reported (`SessionInfo::pwd`): a plain path, or a
/// `file://host/path` URI, percent-decoded.
pub fn reported_dir(pwd: &str) -> Option<String> {
    if pwd.starts_with('/') {
        return Some(pwd.to_owned());
    }
    let rest = pwd.strip_prefix("file://")?;
    let encoded = &rest[rest.find('/')?..];
    let bytes = encoded.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).ok()
}

/// `path` under `dir`, without it and its `/`.
fn strip_dir<'a>(path: &'a str, dir: &str) -> Option<&'a str> {
    let dir = dir.trim_end_matches('/');
    path.strip_prefix(dir)?
        .strip_prefix('/')
        .filter(|rest| !rest.is_empty())
}

/// Whether `text` holds `form` as a whole path: not the end of a longer
/// one (`a.png` in `data.png`, `/x/a.png` in `/y/x/a.png`) nor the start of
/// one (`a.png` in `a.png.bak`); a relative form may follow `./`, and a
/// sentence's full stop may follow it.
fn mentions(text: &str, form: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | '/' | '~');
    let mut start = 0;
    while let Some(found) = text[start..].find(form) {
        let at = start + found;
        let before = &text[..at];
        let before_ok = match before.chars().next_back() {
            None => true,
            Some('/') if !form.starts_with('/') => before
                .strip_suffix("./")
                .is_some_and(|rest| rest.chars().next_back().is_none_or(|c| !is_name(c))),
            Some(c) => !is_name(c),
        };
        let mut after = text[at + form.len()..].chars();
        let after_ok = match after.next() {
            None => true,
            Some('.') => after.next().is_none_or(char::is_whitespace),
            Some(c) => !(c.is_alphanumeric() || matches!(c, '-' | '_' | '/')),
        };
        if before_ok && after_ok {
            return true;
        }
        start = at + form.chars().next().map_or(1, char::len_utf8);
    }
    false
}

fn texts(entry: &Entry) -> Vec<&str> {
    match entry {
        Entry::User { text, .. } | Entry::Assistant { text, .. } | Entry::Note { text, .. } => {
            vec![text]
        }
        Entry::Tool {
            summary, result, ..
        } => [Some(summary.as_str()), result.as_deref()]
            .into_iter()
            .flatten()
            .collect(),
        Entry::ToolResult { result, .. } => vec![result],
    }
}

/// What a file is, from its first bytes: a picture or a PDF, else nil.
pub fn kind(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if head.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpeg")
    } else if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        Some("gif")
    } else if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("webp")
    } else if head.len() >= 12
        && &head[4..8] == b"ftyp"
        && matches!(
            &head[8..12],
            b"heic" | b"heix" | b"mif1" | b"msf1" | b"avif"
        )
    {
        Some("heic")
    } else if head.starts_with(b"%PDF-") {
        Some("pdf")
    } else {
        None
    }
}

/// The file's bytes, when it is a regular file of at most `MAX_BYTES` that
/// `kind` knows.
pub fn read(path: &Path) -> Result<Vec<u8>> {
    if !path.is_absolute() {
        bail!("{} is not an absolute path", path.display());
    }
    // Never open a FIFO or a device: opening one can block or read forever.
    if !std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()) {
        bail!("{} is not a file", path.display());
    }
    let file =
        std::fs::File::open(path).with_context(|| format!("could not open {}", path.display()))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        bail!("{} is not a file", path.display());
    }
    if metadata.len() > MAX_BYTES {
        bail!(
            "{} is larger than {} MiB",
            path.display(),
            MAX_BYTES / 1024 / 1024
        );
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!(
            "{} is larger than {} MiB",
            path.display(),
            MAX_BYTES / 1024 / 1024
        );
    }
    if kind(&bytes[..bytes.len().min(16)]).is_none() {
        bail!("{} is not a picture or a PDF", path.display());
    }
    Ok(bytes)
}

/// Writes `bytes` to standard output.
pub fn print(bytes: &[u8]) -> Result<()> {
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(bytes)?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(text: &str) -> Entry {
        Entry::Assistant {
            id: "a".into(),
            time: None,
            text: text.into(),
        }
    }

    fn tool(summary: &str) -> Entry {
        Entry::Tool {
            id: "t".into(),
            time: None,
            name: "Bash".into(),
            summary: summary.into(),
            result: None,
            status: crate::transcript::ToolStatus::Ok,
        }
    }

    const CWD: &str = "/Users/me/code/app";
    const HOME: Option<&str> = Some("/Users/me");

    #[test]
    fn a_path_the_conversation_names_in_any_form_is_named() {
        let path = "/Users/me/code/app/shots/login.png";
        for entry in [
            assistant("Here it is: /Users/me/code/app/shots/login.png"),
            assistant("Saved `~/code/app/shots/login.png`."),
            assistant("See ![login](shots/login.png)"),
            assistant("See ./shots/login.png."),
            tool("cherry preview shots/login.png --message 'Login'"),
        ] {
            assert!(
                named(std::slice::from_ref(&entry), path, &[CWD], HOME),
                "{entry:?}"
            );
        }
    }

    #[test]
    fn a_path_no_entry_names_is_not() {
        let path = "/Users/me/code/app/shots/login.png";
        for entry in [
            assistant("nothing here"),
            // Another file whose name ends with it, or starts with it.
            assistant("old-shots/login.png"),
            assistant("shots/login.png.bak"),
            assistant("/Users/me/code/app/shots/login.pngx"),
            // Relative to another folder, or under another absolute one.
            assistant("other/shots/login.png"),
            assistant("../shots/login.png"),
            assistant("/Volumes/x/Users/me/code/app/shots/login.png"),
        ] {
            assert!(
                !named(std::slice::from_ref(&entry), path, &[CWD], HOME),
                "{entry:?}"
            );
        }
        // A path outside the session's folder must be named whole.
        assert!(!named(&[assistant("passwd")], "/etc/passwd", &[CWD], HOME));
        assert!(!named(
            &[assistant("~/.ssh/id_ed25519")],
            "/Users/me/.ssh/id_ed2551",
            &[CWD],
            HOME
        ));
    }

    #[test]
    fn a_reported_folder_counts_for_relative_paths() {
        assert_eq!(
            reported_dir("file://mac.local/Users/me/My%20App").as_deref(),
            Some("/Users/me/My App")
        );
        assert_eq!(reported_dir("/tmp").as_deref(), Some("/tmp"));
        assert_eq!(reported_dir("kitty-shell-cwd://h/tmp"), None);
        let entries = [assistant("Saved shots/a.png")];
        assert!(named(
            &entries,
            "/Users/me/My App/shots/a.png",
            &[CWD, "/Users/me/My App"],
            HOME
        ));
        assert!(!named(
            &entries,
            "/Users/me/My App/shots/a.png",
            &[CWD],
            HOME
        ));
    }

    #[test]
    fn only_pictures_and_pdfs_are_known() {
        assert_eq!(kind(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
        assert_eq!(kind(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpeg"));
        assert_eq!(kind(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(kind(b"\0\0\0\x18ftypheic\0\0"), Some("heic"));
        assert_eq!(kind(b"%PDF-1.7"), Some("pdf"));
        assert_eq!(kind(b"-----BEGIN OPENSSH PRIVATE KEY"), None);
        assert_eq!(kind(b""), None);
    }

    #[test]
    fn a_file_that_is_no_picture_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("id.png");
        std::fs::write(&key, b"-----BEGIN OPENSSH PRIVATE KEY-----").unwrap();
        assert!(read(&key).is_err());
        let png = dir.path().join("a.png");
        std::fs::write(&png, b"\x89PNG\r\n\x1a\nbody").unwrap();
        assert_eq!(read(&png).unwrap(), b"\x89PNG\r\n\x1a\nbody");
        assert!(read(Path::new("a.png")).is_err());
        assert!(read(dir.path()).is_err());
    }
}
