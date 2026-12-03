//! Agent sockets (docs/specs/agent-control-in-host.md, phase 1): a socket
//! the daemon binds for an app's control connection, whose request lines it
//! relays to that connection with the caller's session, and which it keeps
//! bound, answering for itself, while no app serves it.
mod support;

use cherry_protocol::*;
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use support::*;
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(20);

/// An app's control connection: requests and their replies, and the agent
/// requests that come meanwhile.
struct App {
    socket: UnixStream,
    next_req: u64,
    requests: Vec<(u64, Option<String>, String)>,
}

impl App {
    fn connect(host: &Host) -> Self {
        let socket = host.connect();
        socket.set_read_timeout(Some(WAIT)).unwrap();
        Self {
            socket,
            next_req: 1,
            requests: Vec::new(),
        }
    }

    fn call(&mut self, message: ClientMessage) -> ServerMessage {
        let req = self.next_req;
        self.next_req += 1;
        write_frame(&mut self.socket, &Request::new(Some(req), message)).unwrap();
        loop {
            let Response {
                req: echoed,
                message,
            } = read_frame(&mut self.socket)
                .unwrap()
                .expect("the host closed the connection");
            match message {
                ServerMessage::AgentRequest {
                    id, session, line, ..
                } => {
                    assert_eq!(echoed, None);
                    self.requests.push((id, session, line));
                }
                ServerMessage::Event { .. } => {}
                message => {
                    assert_eq!(echoed, Some(req), "{message:?}");
                    return message;
                }
            }
        }
    }

    /// The next agent request.
    fn request(&mut self) -> (u64, Option<String>, String) {
        if !self.requests.is_empty() {
            return self.requests.remove(0);
        }
        loop {
            let Response { message, .. } = read_frame(&mut self.socket)
                .unwrap()
                .expect("the host closed the connection");
            if let ServerMessage::AgentRequest {
                id, session, line, ..
            } = message
            {
                return (id, session, line);
            }
        }
    }

    fn serve(&mut self, directory: &str) -> PathBuf {
        match self.call(ClientMessage::ServeAgents {
            owner: "Cherry@test".into(),
            machine: "Laptop".into(),
            directory: directory.into(),
        }) {
            ServerMessage::ServingAgents { socket } => PathBuf::from(socket),
            other => panic!("expected ServingAgents, got {other:?}"),
        }
    }
}

/// Sends `line` as an agent's `cherry` does and reads the answer line.
fn ask(socket: &Path, line: &str) -> String {
    let mut stream = UnixStream::connect(socket).unwrap();
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.write_all(format!("{line}\n").as_bytes()).unwrap();
    let mut answer = String::new();
    BufReader::new(stream).read_line(&mut answer).unwrap();
    answer.trim_end().to_string()
}

fn error_code(answer: &str) -> String {
    let value: serde_json::Value = serde_json::from_str(answer).unwrap();
    value["error"]["code"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

fn wait_for(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !check() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn directory_name() -> String {
    format!("cherry-mcp-{}", &Uuid::new_v4().simple().to_string()[..16])
}

#[test]
fn an_agent_socket_relays_requests_to_the_app_that_serves_it() {
    let mut host = Host::new();
    let directory = directory_name();
    let mut app = App::connect(&host);
    let socket = app.serve(&directory);
    assert!(socket.ends_with(Path::new(&directory).join("control.sock")));
    let metadata = fs::symlink_metadata(socket.parent().unwrap()).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(metadata.mode() & 0o777, 0o700);

    // An agent in a session: its request comes with that session.
    let answered = host.dir().join("answered");
    let session = host.create(vec![
        "/usr/bin/perl".into(),
        "-MIO::Socket::UNIX".into(),
        "-e".into(),
        r#"my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die; print $s "{\"runCommand\":1}\n"; my $a = <$s>; open(my $f, '>', $ARGV[1]) or die; print $f $a; close($f); sleep 30"#.into(),
        socket.display().to_string(),
        answered.display().to_string(),
    ]);
    let (id, from, line) = app.request();
    assert_eq!(from.as_deref(), Some(session.id.as_str()));
    assert_eq!(line, r#"{"runCommand":1}"#);
    assert_eq!(
        app.call(ClientMessage::AgentAnswer {
            id,
            line: r#"{"result":"ok"}"#.into()
        }),
        ServerMessage::Ok
    );
    wait_for("the agent's answer", || {
        fs::read_to_string(&answered).is_ok_and(|text| text == "{\"result\":\"ok\"}\n")
    });

    // A process in no session: none.
    let asker = {
        let socket = socket.clone();
        std::thread::spawn(move || ask(&socket, r#"{"plain":true}"#))
    };
    let (id, from, line) = app.request();
    assert_eq!((from, line.as_str()), (None, r#"{"plain":true}"#));
    app.call(ClientMessage::AgentAnswer {
        id,
        line: "{}".into(),
    });
    assert_eq!(asker.join().unwrap(), "{}");

    // The app's connection closes with a request pending: the agent is told.
    let pending = {
        let socket = socket.clone();
        std::thread::spawn(move || ask(&socket, "{}"))
    };
    let _ = app.request();
    drop(app);
    assert_eq!(error_code(&pending.join().unwrap()), "cherry_unreachable");

    // No app serves it: answered at once, naming the Mac.
    let answer = ask(&socket, "{}");
    assert_eq!(error_code(&answer), "cherry_unreachable");
    assert!(
        answer.contains("Cherry on Laptop is not connected"),
        "{answer}"
    );

    // A new daemon binds it again from what the last one saved.
    end_sessions(&host.dir().join("host.sock"));
    wait_for("the session to end", || host.sessions().is_empty());
    host.restart();
    wait_for("the socket bound again", || {
        UnixStream::connect(&socket).is_ok()
    });
    assert!(ask(&socket, "{}").contains("Cherry on Laptop is not connected"));

    // Served again by a new connection, then stopped: the socket goes.
    let mut app = App::connect(&host);
    assert_eq!(app.serve(&directory), socket);
    let asker = {
        let socket = socket.clone();
        std::thread::spawn(move || ask(&socket, "again"))
    };
    let (id, _, line) = app.request();
    assert_eq!(line, "again");
    app.call(ClientMessage::AgentAnswer {
        id,
        line: "fine".into(),
    });
    assert_eq!(asker.join().unwrap(), "fine");
    assert_eq!(
        app.call(ClientMessage::StopServingAgents {
            directory: directory.clone()
        }),
        ServerMessage::Ok
    );
    assert!(!socket.exists());
    assert!(!socket.parent().unwrap().exists());
}

#[test]
fn an_agent_socket_needs_a_cherry_directory_name_and_keeps_away_from_a_live_listener() {
    let host = Host::new();
    let mut app = App::connect(&host);
    for bad in ["../x", "cherry-mcp-", "cherry-mcp-XYZ", "other"] {
        let reply = app.call(ClientMessage::ServeAgents {
            owner: "Cherry@test".into(),
            machine: "Laptop".into(),
            directory: bad.into(),
        });
        assert!(
            matches!(reply, ServerMessage::Error { .. }),
            "{bad}: {reply:?}"
        );
    }
    // Something else (a live forward) listens there: refused, left alone.
    let directory = directory_name();
    let socket = app.serve(&directory);
    assert_eq!(
        app.call(ClientMessage::StopServingAgents {
            directory: directory.clone()
        }),
        ServerMessage::Ok
    );
    fs::create_dir(socket.parent().unwrap()).unwrap();
    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let reply = app.call(ClientMessage::ServeAgents {
        owner: "Cherry@test".into(),
        machine: "Laptop".into(),
        directory: directory.clone(),
    });
    assert!(
        matches!(reply, ServerMessage::Error { ref message, .. } if message.contains("already listens")),
        "{reply:?}"
    );
    drop(listener);
    let _ = fs::remove_file(&socket);
    let _ = fs::remove_dir(socket.parent().unwrap());
}
