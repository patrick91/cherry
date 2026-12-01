//! Enumerate and signal live members of a PTY's kernel session. Never use
//! persisted PIDs: members are found by session ID while the unreaped leader
//! keeps that ID reserved.
use std::time::{Duration, Instant};
#[cfg(target_os = "macos")]
#[link(name = "proc")]
unsafe extern "C" {
    fn proc_listallpids(buffer: *mut libc::c_void, buffersize: libc::c_int) -> libc::c_int;
}

fn session_members(leader: libc::pid_t) -> Vec<libc::pid_t> {
    #[cfg(target_os = "macos")]
    let candidates = unsafe {
        let count = proc_listallpids(std::ptr::null_mut(), 0).max(0) as usize;
        let mut pids = vec![0i32; count + 128];
        let used = proc_listallpids(
            pids.as_mut_ptr().cast(),
            (pids.len() * std::mem::size_of::<i32>()) as i32,
        )
        .max(0) as usize;
        pids.truncate(used.min(pids.len()));
        pids
    };
    #[cfg(target_os = "linux")]
    let candidates: Vec<libc::pid_t> = std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .collect();
    candidates
        .into_iter()
        .filter(|pid| *pid > 0 && unsafe { libc::getsid(*pid) } == leader)
        .collect()
}

/// What the kernel keeps of a process (`PROC_PIDTBSDINFO`); None when it
/// cannot be read.
#[cfg(target_os = "macos")]
fn bsd_info(pid: libc::pid_t) -> Option<libc::proc_bsdinfo> {
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        (libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            (&mut info as *mut libc::proc_bsdinfo).cast(),
            size,
        ) == size)
            .then_some(info)
    }
}

/// Exited processes keep their PID until reaped but can no longer run.
pub fn is_zombie(pid: libc::pid_t) -> bool {
    #[cfg(target_os = "macos")]
    {
        bsd_info(pid).is_none_or(|info| info.pbi_status == libc::SZOMB)
    }
    #[cfg(target_os = "linux")]
    {
        // The state follows the parenthesised command name, which may itself
        // contain parentheses.
        std::fs::read(format!("/proc/{pid}/stat")).map_or(true, |stat| {
            let state = stat
                .iter()
                .rposition(|&b| b == b')')
                .and_then(|end| stat.get(end + 2));
            matches!(state, None | Some(b'Z' | b'X'))
        })
    }
}

/// Members of the leader's session that can still run. The leader itself is
/// included until it has exited.
pub fn live_members(leader: libc::pid_t) -> Vec<libc::pid_t> {
    session_members(leader)
        .into_iter()
        .filter(|pid| !is_zombie(*pid))
        .collect()
}

/// Send `signal` to every live member of the leader's session, followed by
/// SIGCONT (except for SIGKILL and SIGSTOP) so stopped jobs act on it.
pub fn signal_session(leader: libc::pid_t, signal: libc::c_int) {
    signal_members(leader, live_members(leader), signal);
}

/// Signal the listed members and the leader. The leader is signalled even
/// when the listing is incomplete (an unreadable /proc, no descriptors
/// left): it is unreaped, so its PID cannot belong to anyone else.
fn signal_members(leader: libc::pid_t, members: Vec<libc::pid_t>, signal: libc::c_int) {
    let others: Vec<libc::pid_t> = members.into_iter().filter(|pid| *pid != leader).collect();
    signal_listed(leader, &others, signal);
    send(leader, signal);
}

/// The last resort: stop every member first, so none can fork a replacement
/// during the sweep, then SIGKILL them all.
pub fn kill_session(leader: libc::pid_t) {
    for _ in 0..2 {
        signal_members(leader, live_members(leader), libc::SIGSTOP);
    }
    signal_session(leader, libc::SIGKILL);
}

/// A process as it was while its session's holder was linked: its PID and
/// when it started (`cherry_protocol::start_identity`), so that a process
/// that got the PID later is not taken for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    pub pid: libc::pid_t,
    pub started: Option<String>,
}

impl Recorded {
    pub fn of(pid: libc::pid_t) -> Self {
        Self {
            pid,
            started: cherry_protocol::start_identity(pid),
        }
    }

    /// Whether the PID exists (a zombie included).
    fn exists(&self) -> bool {
        self.pid > 0 && unsafe { libc::kill(self.pid, 0) } == 0
    }

    /// Whether the PID now belongs to another process (unless that cannot
    /// be told).
    fn reused(&self) -> bool {
        match (&self.started, cherry_protocol::start_identity(self.pid)) {
            (Some(recorded), Some(current)) => *recorded != current,
            _ => false,
        }
    }

    /// Whether the recorded process still runs.
    pub fn runs(&self) -> bool {
        self.exists() && !self.reused() && !is_zombie(self.pid)
    }
}

/// How long `end_abandoned_session` waits for a holder whose link broke to
/// be gone; one that still runs after it keeps its session.
pub const HOLDER_EXIT_WAIT: Duration = Duration::from_secs(2);

/// End what is left of a session whose holder is gone (it crashed or was
/// killed): the program, and any job that ignored the hangup the closed
/// terminal sent, would otherwise run on untracked. First waits up to
/// `HOLDER_EXIT_WAIT` for the holder to be gone; a holder that still runs
/// keeps its session (it dials the daemon again), and nothing is signalled.
/// Then sends SIGHUP, SIGTERM after `grace` and SIGKILL after another (with
/// SIGCONT after the first two, so stopped jobs act on them) to the live
/// members of the program's kernel session: the processes whose session ID
/// is the recorded leader's PID. The kernel does not give that PID to
/// another process while a member still uses it as its session ID, and
/// nothing is signalled once the PID belongs to another process that
/// started later (`Recorded`). Returns the last signal sent, None when
/// nothing was left to signal. Blocks: run it on a thread of its own.
pub fn end_abandoned_session(
    holder: &Recorded,
    leader: &Recorded,
    grace: Duration,
) -> Option<libc::c_int> {
    let deadline = Instant::now() + HOLDER_EXIT_WAIT;
    while holder.runs() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let members = || -> Vec<libc::pid_t> {
        if leader.pid <= 1 || (leader.exists() && leader.reused()) {
            return Vec::new();
        }
        live_members(leader.pid)
    };
    let mut sent = None;
    for signal in [libc::SIGHUP, libc::SIGTERM, libc::SIGKILL] {
        let listed = members();
        if listed.is_empty() {
            return sent;
        }
        if signal == libc::SIGKILL {
            // As `kill_session`: stopped first, so none forks a
            // replacement during the sweep.
            for _ in 0..2 {
                signal_listed(leader.pid, &members(), libc::SIGSTOP);
            }
            signal_listed(leader.pid, &members(), libc::SIGKILL);
            return Some(signal);
        }
        signal_listed(leader.pid, &listed, signal);
        sent = Some(signal);
        let until = Instant::now() + grace;
        while Instant::now() < until && !members().is_empty() {
            std::thread::sleep(Duration::from_millis(20).min(grace));
        }
    }
    sent
}

/// Signal the listed members of `leader`'s session, each only if it still
/// is one right before (its PID may have a new owner since the listing).
fn signal_listed(leader: libc::pid_t, members: &[libc::pid_t], signal: libc::c_int) {
    for &pid in members {
        if unsafe { libc::getsid(pid) } == leader {
            send(pid, signal);
        }
    }
}

/// Send `signal` to `pid`, followed by SIGCONT (except for SIGKILL and
/// SIGSTOP) so that a stopped process acts on it.
fn send(pid: libc::pid_t, signal: libc::c_int) {
    unsafe {
        libc::kill(pid, signal);
        if !matches!(signal, libc::SIGKILL | libc::SIGSTOP) {
            libc::kill(pid, libc::SIGCONT);
        }
    }
}

/// How `waitid` says a child ended (`si_code`). The values are the same on
/// macOS and Linux; the libc crate spells them out only for Linux.
const CLD_EXITED: libc::c_int = 1;
const CLD_KILLED: libc::c_int = 2;
const CLD_DUMPED: libc::c_int = 3;

/// Observe exit without reaping: the kernel keeps the leader's PID, and so the
/// session ID, reserved until `reap`. A stopped or continued child has not
/// exited: macOS reports those to `waitid` even without WSTOPPED or
/// WCONTINUED, so only an exit, a killing signal or a core dump counts.
pub fn exited(pid: libc::pid_t) -> bool {
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) == 0
            && info.si_pid() == pid
            && matches!(info.si_code, CLD_EXITED | CLD_KILLED | CLD_DUMPED)
    }
}

/// A process's name (the executable's, as the kernel keeps it); empty when
/// it cannot be read.
pub fn process_name(pid: libc::pid_t) -> String {
    #[cfg(target_os = "macos")]
    {
        let Some(info) = bsd_info(pid) else {
            return String::new();
        };
        let name = |chars: &[libc::c_char]| {
            let bytes: Vec<u8> = chars
                .iter()
                .take_while(|&&c| c != 0)
                .map(|&c| c as u8)
                .collect();
            String::from_utf8_lossy(&bytes).into_owned()
        };
        // The long name when there is one; the short one is cut at 16.
        let long = name(&info.pbi_name);
        if long.is_empty() {
            name(&info.pbi_comm)
        } else {
            long
        }
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string(format!("/proc/{pid}/comm"))
            .map(|name| name.trim_end_matches('\n').to_string())
            .unwrap_or_default()
    }
}

/// A process's parent and the user it runs as; None when it cannot be read
/// (it is gone, or another user's that the kernel does not show).
pub fn parent_and_user(pid: libc::pid_t) -> Option<(libc::pid_t, libc::uid_t)> {
    #[cfg(target_os = "macos")]
    {
        bsd_info(pid).map(|info| (info.pbi_ppid as libc::pid_t, info.pbi_uid))
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let stat = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
        // After the parenthesised command name: the state, then the parent.
        let end = stat.iter().rposition(|&b| b == b')')?;
        let fields = std::str::from_utf8(&stat[end + 1..]).ok()?;
        let parent = fields.split_ascii_whitespace().nth(1)?.parse().ok()?;
        let user = std::fs::metadata(format!("/proc/{pid}")).ok()?.uid();
        Some((parent, user))
    }
}

/// A process's working directory; None when it cannot be read.
pub fn working_directory(pid: libc::pid_t) -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    unsafe {
        use std::os::unix::ffi::OsStrExt;
        let mut info: libc::proc_vnodepathinfo = std::mem::zeroed();
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        if libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            size,
        ) != size
        {
            return None;
        }
        let path = std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast());
        (!path.to_bytes().is_empty()).then(|| std::ffi::OsStr::from_bytes(path.to_bytes()).into())
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
    }
}

/// A process's arguments as the system keeps them (`argv`, which the
/// process may have rewritten); None when they cannot be read or are not
/// UTF-8.
pub fn arguments(pid: libc::pid_t) -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    let bytes = {
        // KERN_PROCARGS2: argc, the executable's path, padding, then argv,
        // each NUL-terminated, then the environment.
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size: libc::size_t = 0;
        let mut length = 0;
        unsafe {
            if libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            let mut buffer = vec![0u8; size];
            if libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            ) != 0
            {
                return None;
            }
            buffer.truncate(size);
            if buffer.len() >= 4 {
                length = i32::from_ne_bytes(buffer[..4].try_into().ok()?);
            }
            let rest = buffer.get(4..)?;
            let path_end = rest.iter().position(|&b| b == 0)?;
            let start = path_end + rest[path_end..].iter().position(|&b| b != 0)?;
            let mut out = Vec::new();
            for part in rest[start..]
                .split(|&b| b == 0)
                .take(usize::try_from(length).ok()?)
            {
                out.extend_from_slice(part);
                out.push(0);
            }
            out
        }
    };
    #[cfg(target_os = "linux")]
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let mut arguments: Vec<String> = Vec::new();
    for part in bytes
        .strip_suffix(&[0])
        .unwrap_or(&bytes)
        .split(|&b| b == 0)
    {
        arguments.push(String::from_utf8(part.to_vec()).ok()?);
    }
    (!arguments.is_empty() && !bytes.is_empty()).then_some(arguments)
}

/// Where this process's executable is now. The kernel follows it when it,
/// or a directory above it such as an app bundle, is moved or renamed. None
/// once it was deleted.
#[cfg(target_os = "macos")]
pub fn own_executable() -> Option<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let length = unsafe {
        libc::proc_pidpath(
            libc::getpid(),
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
        )
    };
    if length <= 0 {
        return None;
    }
    buffer.truncate(length as usize);
    Some(std::ffi::OsString::from_vec(buffer).into())
}

/// How a process ended: its exit code (128 + signal for signal deaths) and
/// the terminating signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus {
    pub code: u32,
    pub signal: Option<i32>,
}

/// Reap an exited child. Never blocks: None while the child has not exited
/// (a stopped one has not), so the caller tries again when it does. A child
/// that cannot be waited for (someone else reaped it) ended with code 1.
pub fn reap(pid: libc::pid_t) -> Option<ExitStatus> {
    let mut status = 0;
    let result = loop {
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if result == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted
        {
            continue;
        }
        break result;
    };
    let ended = result == pid && (libc::WIFEXITED(status) || libc::WIFSIGNALED(status));
    if result == 0 || (result == pid && !ended) {
        return None;
    }
    if !ended {
        return Some(ExitStatus {
            code: 1,
            signal: None,
        });
    }
    Some(if libc::WIFSIGNALED(status) {
        let signal = libc::WTERMSIG(status);
        ExitStatus {
            code: 128 + signal as u32,
            signal: Some(signal),
        }
    } else {
        ExitStatus {
            code: libc::WEXITSTATUS(status) as u32,
            signal: None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt;

    #[test]
    fn the_leader_is_signalled_even_when_listing_members_fails() {
        let mut command = std::process::Command::new("/bin/sleep");
        command.arg("60");
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let leader = command.spawn().unwrap().id() as libc::pid_t;
        // As if /proc could not be read: no members were listed.
        signal_members(leader, Vec::new(), libc::SIGKILL);
        assert_eq!(
            reap_within(leader, Duration::from_secs(5)),
            ExitStatus {
                code: 128 + libc::SIGKILL as u32,
                signal: Some(libc::SIGKILL),
            }
        );
    }

    use std::time::{Duration, Instant};

    /// Reap `pid` once it exits.
    fn reap_within(pid: libc::pid_t, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = reap(pid) {
                return status;
            }
            assert!(Instant::now() < deadline, "{pid} did not exit");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Until `pid`'s state (as `ps` shows it) starts with `state`.
    fn wait_for_state(pid: libc::pid_t, state: char) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = std::process::Command::new("/bin/ps")
                .args(["-p", &pid.to_string(), "-o", "stat="])
                .output()
                .unwrap();
            if String::from_utf8_lossy(&output.stdout)
                .trim()
                .starts_with(state)
            {
                return;
            }
            assert!(Instant::now() < deadline, "{pid} never reached {state}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_stopped_or_continued_child_has_not_exited_and_reaping_it_does_not_block() {
        let pid = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap()
            .id() as libc::pid_t;
        // Killed however the test ends, until it is reaped.
        struct Kill(Option<libc::pid_t>);
        impl Drop for Kill {
            fn drop(&mut self) {
                if let Some(pid) = self.0 {
                    unsafe {
                        libc::kill(pid, libc::SIGKILL);
                        libc::waitpid(pid, std::ptr::null_mut(), 0);
                    }
                }
            }
        }
        let mut kill = Kill(Some(pid));
        assert!(!exited(pid));
        assert_eq!(reap(pid), None);
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        wait_for_state(pid, 'T');
        // Stopped: macOS's waitid reports it (CLD_STOPPED) although only
        // exits were asked for.
        for _ in 0..3 {
            assert!(!exited(pid));
            assert_eq!(reap(pid), None);
        }
        unsafe { libc::kill(pid, libc::SIGCONT) };
        std::thread::sleep(Duration::from_millis(50));
        assert!(!exited(pid));
        assert_eq!(reap(pid), None);
        // Killed while stopped: now it has exited.
        unsafe { libc::kill(pid, libc::SIGSTOP) };
        wait_for_state(pid, 'T');
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let deadline = Instant::now() + Duration::from_secs(5);
        while !exited(pid) {
            assert!(Instant::now() < deadline, "the kill was never seen");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Observed without reaping: it is still there to reap.
        assert!(exited(pid));
        assert_eq!(
            reap(pid),
            Some(ExitStatus {
                code: 128 + libc::SIGKILL as u32,
                signal: Some(libc::SIGKILL),
            })
        );
        kill.0 = None;
        // Reaped: nothing left to wait for.
        assert!(!exited(pid));
    }
}
