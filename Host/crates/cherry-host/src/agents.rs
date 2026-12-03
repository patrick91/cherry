//! Agent sockets (docs/specs/agent-control-in-host.md, phase 1): sockets
//! the daemon binds for agents' `cherry` commands on this Mac, in place of
//! an SSH forward of the app's control socket from the Mac whose app shows
//! their tabs. An app's control connection asks for one (`ServeAgents`,
//! with the directory its device tabs' `CHERRY_CONTROL_SOCKET` names); each
//! request line an agent sends there goes to that connection as an
//! `AgentRequest` with the session the agent runs in, and the app's
//! `AgentAnswer` goes back to the agent as it is. The binding is saved in
//! the state directory and outlives the connection and the daemon: while no
//! app serves it, an agent is told at once that Cherry on that Mac is not
//! connected, instead of finding no listener.
use crate::{
    agent_commands,
    daemon::{self, log, Host},
    outbox::Outbox,
    processes,
};
use anyhow::{bail, Context, Result};
use cherry_protocol::{encode_frame, ServerMessage, MAX_AGENT_LINE_BYTES};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        io::AsRawFd,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Mutex, MutexGuard,
    },
    thread,
    time::{Duration, Instant},
};

/// How long an agent has to send its request line.
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(15);
/// How long an answer is waited for: `cherry` itself reads for 340 s.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(345);
/// Agent connections served at once, over every socket.
const MAX_CONNECTIONS: usize = 64;
/// How often a listener looks at its socket file, and binds it again when
/// something removed or replaced it (a temporary-files sweep).
const SOCKET_CHECK_INTERVAL: Duration = Duration::from_secs(30);
/// How long a binding waits for a socket another daemon still listens on
/// (the daemon this one replaced, as it exits).
const TAKEOVER_WAIT: Duration = Duration::from_secs(5);
/// The saved bindings, in the state directory.
const STATE_FILE: &str = "agent-sockets.json";
/// Ancestors looked at to find an agent's session.
const MAX_ANCESTRY: usize = 128;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Saved {
    directory: String,
    owner: String,
    machine: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    agents: Vec<cherry_protocol::AgentTemplate>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct SavedFile {
    version: u32,
    #[serde(default)]
    sockets: Vec<Saved>,
}

struct Binding {
    saved: Saved,
    path: PathBuf,
    /// Increases each time the binding is replaced or removed, which stops
    /// the listener of an earlier one.
    generation: u64,
}

struct Server {
    lease: u64,
    directory: String,
    outbox: Arc<Outbox>,
}

struct Pending {
    lease: u64,
    answer: mpsc::SyncSender<String>,
}

#[derive(Default)]
struct Inner {
    bindings: HashMap<String, Binding>,
    /// Connections serving a directory, the latest last: the one a request
    /// goes to.
    servers: Vec<Server>,
    pending: HashMap<u64, Pending>,
}

#[derive(Default)]
pub struct AgentSockets {
    inner: Mutex<Inner>,
    next_id: AtomicU64,
    next_generation: AtomicU64,
    connections: AtomicUsize,
}

/// An answer line with the app's error shape (`cherry` reads `code` and
/// `message`).
pub fn error_line(code: &str, message: &str) -> String {
    serde_json::json!({"error": {"code": code, "message": message}}).to_string()
}

fn not_connected(machine: &str) -> String {
    error_line(
        "cherry_unreachable",
        &format!(
            "Cherry on {machine} is not connected to this Mac. Its tabs here keep running, and cherry ls, show, read, wait, send, keys, subscribe, events, spawn agent and task still work for them; ask again once Cherry on {machine} reconnects."
        ),
    )
}

/// The per-user temporary directory agent sockets go in: Darwin's
/// (`getconf DARWIN_USER_TEMP_DIR`, as the app's forward found it), else the
/// daemon's socket directory.
fn temporary_directory(host: &Host) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let mut buffer = vec![0u8; 1024];
        let length = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_TEMP_DIR,
                buffer.as_mut_ptr().cast(),
                buffer.len(),
            )
        };
        if length > 1 && length <= buffer.len() {
            buffer.truncate(length - 1);
            if let Ok(text) = String::from_utf8(buffer) {
                let path = PathBuf::from(text.trim_end_matches('/'));
                if path.is_absolute() {
                    return path;
                }
            }
        }
    }
    host.socket_dir.clone()
}

/// Makes `directory` (0700) or checks it is this user's real directory and
/// makes it private.
fn prepare_directory(directory: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(directory) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error).with_context(|| format!("creating {}", directory.display()))
        }
    }
    let metadata = fs::symlink_metadata(directory)
        .with_context(|| format!("inspecting {}", directory.display()))?;
    if !metadata.is_dir() || metadata.uid() != cherry_protocol::euid() {
        bail!("{} is not a folder of this account", directory.display());
    }
    if metadata.mode() & 0o777 != 0o700 {
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))
            .with_context(|| format!("making {} private", directory.display()))?;
    }
    cherry_protocol::verify_private_dir(directory)
        .with_context(|| format!("checking {}", directory.display()))?;
    Ok(())
}

/// Whether a process listens on `path`.
fn listening(path: &Path) -> bool {
    for attempt in 0..3 {
        match UnixStream::connect(path) {
            Ok(_) => return true,
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused && attempt < 2 => {
                thread::sleep(Duration::from_millis(50))
            }
            Err(_) => return false,
        }
    }
    false
}

/// Binds `path`, replacing a socket of this user nothing listens on (a dead
/// forward's, an earlier daemon's), waiting up to `wait` for one that still
/// listens to go.
fn bind(path: &Path, wait: Duration) -> Result<UnixListener> {
    let deadline = Instant::now() + wait;
    loop {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if !metadata.file_type().is_socket() || metadata.uid() != cherry_protocol::euid() {
                    bail!(
                        "{} is in the way: not a socket of this account",
                        path.display()
                    );
                }
                if listening(path) {
                    if Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    bail!("another process already listens on {}", path.display());
                }
                match fs::remove_file(path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("removing stale {}", path.display()))
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspecting {}", path.display()))
            }
        }
        let listener =
            UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        return Ok(listener);
    }
}

fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path)
        .ok()
        .map(|metadata| (metadata.dev(), metadata.ino()))
}

/// The session `pid` runs in: the session whose program is `pid`, its
/// process session's leader, or an ancestor of it. A program that connects
/// as it starts can come before its session is registered: while one of its
/// ancestors is a holder (`cherry-host`), it is looked for again briefly.
fn session_of(host: &Host, pid: Option<u32>) -> Option<String> {
    let pid = pid? as libc::pid_t;
    for _ in 0..20 {
        let (found, under_holder) = find_session(host, pid);
        if found.is_some() || !under_holder {
            return found;
        }
        thread::sleep(Duration::from_millis(50));
    }
    None
}

fn find_session(host: &Host, pid: libc::pid_t) -> (Option<String>, bool) {
    let programs: HashMap<libc::pid_t, String> = host
        .registry()
        .sessions
        .values()
        .filter_map(|session| {
            let info = session.snapshot_info();
            info.pid.map(|program| (program as libc::pid_t, info.id))
        })
        .collect();
    let leader = unsafe { libc::getsid(pid) };
    if let Some(id) = programs.get(&leader) {
        return (Some(id.clone()), true);
    }
    let mut at = pid;
    for _ in 0..MAX_ANCESTRY {
        if let Some(id) = programs.get(&at) {
            return (Some(id.clone()), true);
        }
        let Some((parent, _)) = processes::parent_and_user(at) else {
            return (None, false);
        };
        if parent <= 1 || parent == at {
            return (None, false);
        }
        if processes::process_name(parent) == "cherry-host" {
            return (None, true);
        }
        at = parent;
    }
    (None, false)
}

impl AgentSockets {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn state_file(host: &Host) -> PathBuf {
        host.state.join(STATE_FILE)
    }

    fn save(&self, host: &Host) {
        let mut sockets: Vec<Saved> = self
            .lock()
            .bindings
            .values()
            .map(|b| b.saved.clone())
            .collect();
        sockets.sort_by(|a, b| a.directory.cmp(&b.directory));
        let file = SavedFile {
            version: 1,
            sockets,
        };
        let Ok(text) = serde_json::to_vec_pretty(&file) else {
            return;
        };
        let path = Self::state_file(host);
        let temporary = path.with_extension("json.tmp");
        let written = fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| file.write_all(&text).and_then(|()| file.sync_all()))
            .and_then(|()| fs::rename(&temporary, &path));
        if let Err(error) = written {
            log(format_args!(
                "cannot save the agent sockets in {}: {error}",
                path.display()
            ));
        }
    }

    /// Binds the sockets an earlier daemon saved (at start).
    pub fn restore(host: &Arc<Host>) {
        crate::agent_tasks::restore(host);
        let path = Self::state_file(host);
        let Ok(text) = fs::read(&path) else { return };
        let file: SavedFile = match serde_json::from_slice(&text) {
            Ok(file) => file,
            Err(error) => {
                log(format_args!("ignoring {}: {error}", path.display()));
                return;
            }
        };
        for saved in file.sockets {
            if !cherry_protocol::valid_agent_directory(&saved.directory) {
                continue;
            }
            if let Err(error) = host.agents.bind(host, saved, TAKEOVER_WAIT) {
                log(format_args!("cannot bind an agent socket again: {error:#}"));
            }
        }
    }

    /// Binds (or keeps) the socket of `saved.directory` and starts its
    /// listener; the socket's path.
    fn bind(&self, host: &Arc<Host>, saved: Saved, wait: Duration) -> Result<PathBuf> {
        let directory = temporary_directory(host).join(&saved.directory);
        let path = directory.join("control.sock");
        {
            let mut inner = self.lock();
            if let Some(binding) = inner.bindings.get_mut(&saved.directory) {
                if binding.path == path && identity(&path).is_some() {
                    binding.saved = saved;
                    return Ok(path);
                }
            }
        }
        prepare_directory(&directory)?;
        let listener = bind(&path, wait)?;
        let generation = self.next_generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.lock().bindings.insert(
            saved.directory.clone(),
            Binding {
                saved: saved.clone(),
                path: path.clone(),
                generation,
            },
        );
        let listening = host.clone();
        let name = saved.directory.clone();
        let socket = path.clone();
        thread::Builder::new()
            .name("cherry-agent-socket".into())
            .spawn(move || listen(&listening, listener, &name, &socket, generation))
            .context("starting the agent socket's listener")?;
        log(format_args!(
            "serving agents on {} for {} ({})",
            path.display(),
            saved.machine,
            saved.owner
        ));
        Ok(path)
    }

    /// `ServeAgents` on the connection `lease`: binds the socket and sends
    /// this connection its requests from now on.
    #[allow(clippy::too_many_arguments)]
    pub fn serve(
        &self,
        host: &Arc<Host>,
        lease: u64,
        outbox: &Arc<Outbox>,
        owner: String,
        machine: String,
        directory: String,
        agents: Vec<cherry_protocol::AgentTemplate>,
    ) -> Result<String> {
        if !cherry_protocol::valid_agent_directory(&directory) {
            bail!("an agent socket's directory is cherry-mcp- and up to 64 hexadecimal digits");
        }
        if owner.is_empty() || owner.len() > 256 || machine.len() > 256 {
            bail!("an owner is 1 to 256 bytes, a machine's name at most 256");
        }
        let path = self.bind(
            host,
            Saved {
                directory: directory.clone(),
                owner,
                machine,
                agents,
            },
            Duration::ZERO,
        )?;
        {
            let mut inner = self.lock();
            inner
                .servers
                .retain(|server| !(server.lease == lease && server.directory == directory));
            inner.servers.push(Server {
                lease,
                directory,
                outbox: outbox.clone(),
            });
        }
        self.save(host);
        Ok(path.to_string_lossy().into_owned())
    }

    /// `StopServingAgents`: the socket goes, and its saved binding.
    pub fn stop_serving(&self, host: &Host, directory: &str) {
        let removed = {
            let mut inner = self.lock();
            inner.servers.retain(|server| server.directory != directory);
            inner.bindings.remove(directory)
        };
        if let Some(binding) = removed {
            // Only the socket this daemon bound; its listener stops at its
            // next look (its generation is gone).
            let _ = fs::remove_file(&binding.path);
            if let Some(parent) = binding.path.parent() {
                let _ = fs::remove_dir(parent);
            }
            log(format_args!(
                "stopped serving agents on {}",
                binding.path.display()
            ));
        }
        self.save(host);
    }

    /// The connection `lease` closed: it serves nothing more, and its
    /// unanswered requests are told so.
    pub fn connection_closed(&self, lease: u64) {
        let unanswered: Vec<Pending> = {
            let mut inner = self.lock();
            inner.servers.retain(|server| server.lease != lease);
            let ids: Vec<u64> = inner
                .pending
                .iter()
                .filter(|(_, pending)| pending.lease == lease)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| inner.pending.remove(&id))
                .collect()
        };
        for pending in unanswered {
            let _ = pending.answer.try_send(error_line(
                "cherry_unreachable",
                "Cherry's connection to this Mac closed before it answered.",
            ));
        }
    }

    /// `AgentAnswer`.
    pub fn answer(&self, id: u64, line: String) {
        if let Some(pending) = self.lock().pending.remove(&id) {
            let _ = pending.answer.try_send(line);
        }
    }

    /// The owner and Mac of the binding of `directory`.
    fn binding_owner(&self, directory: &str) -> Option<(String, String)> {
        self.lock()
            .bindings
            .get(directory)
            .map(|binding| (binding.saved.owner.clone(), binding.saved.machine.clone()))
    }

    /// The agents the app that asked for `directory` launches.
    pub(crate) fn templates(&self, directory: &str) -> Vec<cherry_protocol::AgentTemplate> {
        self.lock()
            .bindings
            .get(directory)
            .map(|binding| binding.saved.agents.clone())
            .unwrap_or_default()
    }

    fn still_bound(&self, directory: &str, generation: u64) -> bool {
        self.lock()
            .bindings
            .get(directory)
            .is_some_and(|binding| binding.generation == generation)
    }

    /// Sends one request to the connection serving `directory`, and waits
    /// for its answer; the line to write to the agent. Without one, the
    /// binding's owner and Mac, for the host to answer.
    fn relay(
        &self,
        directory: &str,
        socket: &Path,
        session: Option<String>,
        line: String,
    ) -> Result<String, (String, String)> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let (sender, answers) = mpsc::sync_channel(1);
        let sent = {
            let mut inner = self.lock();
            let (owner, machine) = inner
                .bindings
                .get(directory)
                .map(|binding| (binding.saved.owner.clone(), binding.saved.machine.clone()))
                .unwrap_or_else(|| (String::new(), "the other Mac".into()));
            let mut sent = false;
            // The latest connection first; one that is closing is dropped.
            while let Some(index) = inner
                .servers
                .iter()
                .rposition(|server| server.directory == directory)
            {
                let request = ServerMessage::AgentRequest {
                    id,
                    socket: socket.to_string_lossy().into_owned(),
                    session: session.clone(),
                    line: line.clone(),
                };
                let Ok(frame) = encode_frame(&request) else {
                    break;
                };
                let lease = inner.servers[index].lease;
                if inner.servers[index].outbox.push_control(Arc::new(frame)) {
                    inner.pending.insert(
                        id,
                        Pending {
                            lease,
                            answer: sender.clone(),
                        },
                    );
                    sent = true;
                    break;
                }
                inner.servers.remove(index);
            }
            if sent {
                Ok(())
            } else {
                Err((owner, machine))
            }
        };
        sent?;
        let answer = answers.recv_timeout(ANSWER_TIMEOUT);
        self.lock().pending.remove(&id);
        Ok(answer.unwrap_or_else(|_| {
            error_line(
                "cherry_unreachable",
                "Cherry did not answer within the time an agent command waits.",
            )
        }))
    }
}

/// Accepts agents on `listener` while its binding stands.
fn listen(
    host: &Arc<Host>,
    mut listener: UnixListener,
    directory: &str,
    path: &Path,
    generation: u64,
) {
    let agents = &host.agents;
    let _ = listener.set_nonblocking(true);
    let mut bound = identity(path);
    let mut last_check = Instant::now();
    loop {
        if host.stopping.load(Ordering::SeqCst) || !agents.still_bound(directory, generation) {
            return;
        }
        if last_check.elapsed() >= SOCKET_CHECK_INTERVAL {
            last_check = Instant::now();
            if identity(path) != bound {
                // Removed or replaced by something else: bound again.
                match bind(path, Duration::ZERO) {
                    Ok(again) => {
                        let _ = again.set_nonblocking(true);
                        listener = again;
                        bound = identity(path);
                        log(format_args!(
                            "bound the agent socket {} again",
                            path.display()
                        ));
                    }
                    Err(error) => log(format_args!(
                        "cannot bind the agent socket again: {error:#}"
                    )),
                }
            }
        }
        let mut poll = libc::pollfd {
            fd: listener.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&mut poll, 1, 500) } <= 0 {
            continue;
        }
        let Ok((stream, _)) = listener.accept() else {
            continue;
        };
        if agents.connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            agents.connections.fetch_sub(1, Ordering::SeqCst);
            let mut stream = stream;
            let _ = stream.set_nonblocking(false);
            let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = writeln!(
                stream,
                "{}",
                error_line(
                    "too_many_requests",
                    "Too many agent commands are waiting on this Mac; try again."
                )
            );
            continue;
        }
        let host = host.clone();
        let directory = directory.to_string();
        let path = path.to_path_buf();
        let spawned = thread::Builder::new()
            .name("cherry-agent".into())
            .spawn(move || {
                serve_agent(&host, stream, &directory, &path);
                host.agents.connections.fetch_sub(1, Ordering::SeqCst);
            });
        if spawned.is_err() {
            agents.connections.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

/// The answer to an agent's request: the serving app's, else the host's
/// own for the commands it answers (`agent_commands`), else "not
/// connected".
fn answer_or_relay(
    host: &Arc<Host>,
    directory: &str,
    path: &Path,
    session: Option<String>,
    line: String,
) -> String {
    let invocation = agent_commands::invocation(&line);
    if let Some(invocation) = invocation
        .as_ref()
        .filter(|invocation| agent_commands::names_host_state(host, invocation, session.as_deref()))
    {
        if let Some((owner, machine)) = host.agents.binding_owner(directory) {
            let templates = host.agents.templates(directory);
            let socket = path.to_string_lossy();
            let caller = agent_commands::Caller {
                owner: &owner,
                machine: &machine,
                session,
                socket: &socket,
                templates: &templates,
            };
            return agent_commands::answer(host, &caller, invocation);
        }
    }
    match host.agents.relay(directory, path, session.clone(), line) {
        Ok(answer) => answer,
        Err((owner, machine)) => match invocation {
            Some(invocation) if !owner.is_empty() && agent_commands::answers(&invocation) => {
                let templates = host.agents.templates(directory);
                let socket = path.to_string_lossy();
                let caller = agent_commands::Caller {
                    owner: &owner,
                    machine: &machine,
                    session,
                    socket: &socket,
                    templates: &templates,
                };
                agent_commands::answer(host, &caller, &invocation)
            }
            _ => not_connected(&machine),
        },
    }
}

/// One agent connection: its request line, then the answer line.
fn serve_agent(host: &Arc<Host>, stream: UnixStream, directory: &str, path: &Path) {
    let _ = stream.set_nonblocking(false);
    if cherry_protocol::verify_peer(&stream).is_err() {
        return;
    }
    let session = session_of(host, daemon::peer_pid(&stream));
    let _ = stream.set_read_timeout(Some(REQUEST_READ_TIMEOUT));
    let mut reader = BufReader::new((&stream).take(MAX_AGENT_LINE_BYTES as u64 + 1));
    let mut line = Vec::new();
    let read = reader.read_until(b'\n', &mut line);
    let mut writer = &stream;
    let answer = match read {
        Ok(_) if line.last() == Some(&b'\n') => {
            line.pop();
            match String::from_utf8(line) {
                Ok(line) => answer_or_relay(host, directory, path, session, line),
                Err(_) => error_line("invalid_line", "The request is not UTF-8."),
            }
        }
        Ok(_) if line.len() > MAX_AGENT_LINE_BYTES => error_line(
            "request_too_large",
            "The request is larger than an agent command may send.",
        ),
        _ => return,
    };
    let _ = writer.write_all(answer.as_bytes());
    let _ = writer.write_all(b"\n");
    let _ = writer.flush();
}
