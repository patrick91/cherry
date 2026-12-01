//! `cherry host upload NAME`: keeps a file sent on standard input, such as a
//! photo Cherry for iOS attaches to a reply, where this user's agents can
//! read it, and prints its path as JSON (`{"path": "…"}`). Local only.
//!
//! Each file goes in a directory of its own, named by a new UUID, under
//! `uploads/` in this user's cache (`~/Library/Caches/cherry-host` on macOS,
//! `$XDG_CACHE_HOME/cherry-host` or `~/.cache/cherry-host` elsewhere): 0700
//! directories, a 0600 file, never through a link. Uploads older than
//! `KEEP_FOR` go each time another comes. A file over `MAX_BYTES` is
//! refused and nothing is kept.
use anyhow::{bail, Context, Result};
use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

/// The largest file taken.
pub const MAX_BYTES: u64 = 64 * 1024 * 1024;
/// How long an upload is kept.
const KEEP_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The longest file name kept, in bytes.
pub const MAX_NAME_BYTES: usize = 120;

pub fn run(name: &str) -> Result<u32> {
    let root = uploads_directory()?;
    prune(&root, SystemTime::now());
    let path = keep(&root, name, &mut std::io::stdin().lock())?;
    println!("{}", serde_json::json!({ "path": path }));
    Ok(0)
}

/// Whether `path` is in the uploads folder (no `..` in it).
pub fn is_upload(path: &Path) -> bool {
    let Ok(root) = uploads_directory() else {
        return false;
    };
    path.starts_with(&root)
        && !path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
}

/// Where uploads go, made private if it is missing.
fn uploads_directory() -> Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .context("HOME is not set")?;
    let cache = if cfg!(target_os = "macos") {
        home.join("Library/Caches")
    } else {
        std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .unwrap_or_else(|| home.join(".cache"))
    };
    let root = cache.join("cherry-host").join("uploads");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&root)
        .with_context(|| format!("could not make {}", root.display()))?;
    private_directory(&root)?;
    Ok(root)
}

/// An error unless `path` is a directory (not a link) of this user's that
/// no one else may enter.
fn private_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != unsafe { libc::getuid() } {
        bail!("{} is not this user's directory", path.display());
    }
    if metadata.mode() & 0o077 != 0 {
        fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    }
    Ok(())
}

/// Writes what `input` holds to a new directory under `root`, as `name`
/// made safe, and returns its path.
fn keep(root: &Path, name: &str, input: &mut impl Read) -> Result<PathBuf> {
    let directory = root.join(uuid::Uuid::new_v4().to_string());
    DirBuilder::new().mode(0o700).create(&directory)?;
    let path = directory.join(file_name(name));
    let written = (|| -> Result<u64> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)?;
        let copied = std::io::copy(&mut input.take(MAX_BYTES + 1), &mut file)?;
        file.flush()?;
        Ok(copied)
    })();
    match written {
        Ok(bytes) if bytes <= MAX_BYTES => Ok(path),
        Ok(_) => {
            let _ = fs::remove_dir_all(&directory);
            bail!("the file is larger than {} MiB", MAX_BYTES / 1024 / 1024)
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&directory);
            Err(error.context("could not keep the file"))
        }
    }
}

/// `name` as one file name: no directories, no control characters, no
/// leading dot or dash, at most `MAX_NAME_BYTES`; `file` when nothing is
/// left.
pub fn file_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches(['.', '-']);
    let mut kept = String::new();
    for c in trimmed.chars() {
        if kept.len() + c.len_utf8() > MAX_NAME_BYTES {
            break;
        }
        kept.push(c);
    }
    if kept.trim().is_empty() {
        "file".to_owned()
    } else {
        kept
    }
}

/// Removes the uploads `KEEP_FOR` old or older; a failure keeps the rest.
fn prune(root: &Path, now: SystemTime) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(metadata) = entry.path().symlink_metadata() else {
            continue;
        };
        let old = metadata
            .modified()
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .is_some_and(|age| age >= KEEP_FOR);
        // Only the UUID directories this command makes.
        let ours = metadata.is_dir()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| uuid::Uuid::try_parse(name).is_ok());
        if old && ours {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_one_safe_file_name() {
        assert_eq!(file_name("IMG_1234.HEIC"), "IMG_1234.HEIC");
        assert_eq!(
            file_name("../../.ssh/authorized_keys"),
            "_.._.ssh_authorized_keys"
        );
        assert_eq!(file_name(".bashrc"), "bashrc");
        assert_eq!(file_name("--help"), "help");
        assert_eq!(file_name("a\nb\u{0}c"), "a_b_c");
        assert_eq!(file_name(""), "file");
        assert_eq!(file_name("..."), "file");
        let long = "é".repeat(100);
        assert!(file_name(&long).len() <= MAX_NAME_BYTES);
        assert!(file_name(&long).chars().all(|c| c == 'é'));
    }

    #[test]
    fn a_file_is_kept_privately_in_a_directory_of_its_own() {
        let root = tempfile::tempdir().unwrap();
        let first = keep(root.path(), "photo.jpg", &mut &b"jpeg bytes"[..]).unwrap();
        let second = keep(root.path(), "photo.jpg", &mut &b"other"[..]).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), b"jpeg bytes");
        assert_eq!(first.file_name().unwrap(), "photo.jpg");
        assert_eq!(fs::metadata(&first).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            fs::metadata(first.parent().unwrap()).unwrap().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn a_file_over_the_limit_is_refused_and_nothing_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let mut big = std::io::repeat(0).take(MAX_BYTES + 1);
        assert!(keep(root.path(), "big.bin", &mut big).is_err());
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
        let mut exact = std::io::repeat(0).take(MAX_BYTES);
        assert!(keep(root.path(), "exact.bin", &mut exact).is_ok());
    }

    #[test]
    fn old_uploads_go_and_nothing_else() {
        let root = tempfile::tempdir().unwrap();
        let kept = keep(root.path(), "new.png", &mut &b"x"[..]).unwrap();
        let stranger = root.path().join("not-an-upload");
        fs::create_dir(&stranger).unwrap();
        prune(root.path(), SystemTime::now() + KEEP_FOR);
        assert!(!kept.exists());
        assert!(stranger.exists());
    }
}
