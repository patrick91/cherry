//! `cherry host resume FILE`: start the command a program reported to
//! resume it (OSC 7577, https://www.superlogical.com/rex/docs/build/program-resume)
//! once its session was gone. The Cherry app writes the command to `FILE`,
//! one argument per NUL-terminated string, and starts its tab's shell with
//! this as the line it runs once the shell's startup files ran: no part of
//! an argument is ever shell text. The file is read once and removed, the
//! arguments checked as the host checked them, then this process becomes
//! the program, looked up on this shell's `PATH` (never an alias, function
//! or builtin), with every argument as it is.
use anyhow::{bail, Context, Result};
use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::Path,
};

/// The largest file read: far above any command a host accepts.
const MAX_BYTES: u64 = 1024 * 1024;

pub fn run(file: &Path) -> Result<u32> {
    let argv = read(file)?;
    let error = std::process::Command::new(&argv[0]).args(&argv[1..]).exec();
    eprintln!("cherry: cannot resume {}: {error}", argv[0]);
    // What a shell says of a command it cannot find or run.
    Ok(if error.kind() == std::io::ErrorKind::NotFound {
        127
    } else {
        126
    })
}

/// The arguments in `file`, which is removed: only a private regular file
/// of this user's, never through a link.
fn read(file: &Path) -> Result<Vec<String>> {
    let mut opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(file)
        .with_context(|| format!("opening {}", file.display()))?;
    let metadata = opened.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != unsafe { libc::getuid() }
        || metadata.mode() & 0o077 != 0
        || metadata.len() > MAX_BYTES
    {
        bail!("{} is not a resume command of Cherry's", file.display());
    }
    let mut bytes = Vec::new();
    opened.read_to_end(&mut bytes)?;
    // Used once: a startup file that starts the shell again (a multiplexer,
    // say) finds nothing to run.
    let _ = std::fs::remove_file(file);
    parse(&bytes).with_context(|| format!("{} holds no command to resume", file.display()))
}

fn parse(bytes: &[u8]) -> Option<Vec<String>> {
    let body = bytes.strip_suffix(b"\0")?;
    let argv = body
        .split(|&b| b == 0)
        .map(|argument| {
            let argument = std::str::from_utf8(argument).ok()?;
            (!argument.chars().any(char::is_control)).then(|| argument.to_owned())
        })
        .collect::<Option<Vec<String>>>()?;
    let program = argv.first()?;
    let allowed = if program.contains('/') {
        program.starts_with('/')
    } else {
        !program.is_empty() && !program.starts_with('-')
    };
    allowed.then_some(argv)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn commands_parse_as_the_host_takes_them() {
        assert_eq!(
            parse(b"nvim\0-S\0$(reboot); a b\0\0").unwrap(),
            ["nvim", "-S", "$(reboot); a b", ""]
        );
        assert_eq!(parse(b"/bin/sh\0").unwrap(), ["/bin/sh"]);
        for refused in [
            &b""[..],
            b"nvim",
            b"\0",
            b"./run.sh\0",
            b"-i\0",
            b"nvim\0a\nb\0",
            b"nvim\0\xff\0",
        ] {
            assert_eq!(parse(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn the_file_is_read_once_and_only_when_private() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("resume");
        std::fs::write(&file, b"true\0x\0").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read(&file).is_err());
        assert!(file.exists());
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let link = directory.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        assert!(read(&link).is_err());
        assert_eq!(read(&file).unwrap(), ["true", "x"]);
        assert!(!file.exists());
        assert!(read(&file).is_err());
    }
}
