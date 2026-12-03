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
            agents: Vec::new(),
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
            agents: Vec::new(),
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
        agents: Vec::new(),
    });
    assert!(
        matches!(reply, ServerMessage::Error { ref message, .. } if message.contains("already listens")),
        "{reply:?}"
    );
    drop(listener);
    let _ = fs::remove_file(&socket);
    let _ = fs::remove_dir(socket.parent().unwrap());
}

/// A `runCommand` line of `cherry` with `words`.
fn command_line(words: &[&str], standard_input: Option<&str>) -> String {
    let mut command = serde_json::json!({
        "arguments": words,
        "standardOutputIsTerminal": false,
        "standardInputIsPiped": false,
    });
    if let Some(text) = standard_input {
        command["standardInput"] = text.into();
    }
    serde_json::json!({"runCommand": {"_0": command}}).to_string()
}

/// What a command printed: its output as JSON, or its error line and exit.
fn run_command(socket: &Path, words: &[&str], standard_input: Option<&str>) -> serde_json::Value {
    let answer = ask(socket, &command_line(words, standard_input));
    let value: serde_json::Value = serde_json::from_str(&answer).unwrap();
    let result = value["result"]["runCommand"]["_0"].clone();
    assert!(result.is_object(), "{answer}");
    if result["exitCode"] == 0 && result["needsStandardInput"].is_null() {
        serde_json::from_str(result["standardOutput"].as_str().unwrap()).unwrap()
    } else {
        result
    }
}

fn create_tab(
    host: &Host,
    owner: &str,
    tab: &str,
    kind: &str,
    name: &str,
    command: &[&str],
) -> SessionInfo {
    let reply = host.call(ClientMessage::Create {
        request_id: Uuid::new_v4().to_string(),
        name: name.into(),
        cwd: "/tmp".into(),
        command: command.iter().map(|word| word.to_string()).collect(),
        env: Default::default(),
        cols: 80,
        rows: 24,
        owner: Some(owner.into()),
        tags: [
            ("cherry.tab".to_string(), tab.to_string()),
            ("cherry.kind".to_string(), kind.to_string()),
            ("cherry.project".to_string(), "/work/app".to_string()),
        ]
        .into(),
        colors: None,
        cell_width: None,
        cell_height: None,
    });
    match reply {
        ServerMessage::Created { session } => session,
        other => panic!("create failed: {other:?}"),
    }
}

#[test]
fn with_no_app_the_host_answers_the_session_commands_itself() {
    let host = Host::new();
    let directory = directory_name();
    let socket = App::connect(&host).serve(&directory);
    // The app went: its tabs are still the owner's.
    wait_for("the app's connection to close", || {
        ask(&socket, "{}").contains("is not connected")
    });

    let shell_tab = Uuid::new_v4().to_string();
    let agent_tab = Uuid::new_v4().to_string();
    create_tab(
        &host,
        "Cherry@test",
        &shell_tab,
        "terminal",
        "cat",
        &["/bin/cat"],
    );
    create_tab(
        &host,
        "Cherry@test",
        &agent_tab,
        "agent",
        "Echo",
        &[
            "/bin/sh",
            "-c",
            "while read line; do echo \"got:$line\"; done",
        ],
    );
    create_tab(
        &host,
        "Other",
        &Uuid::new_v4().to_string(),
        "terminal",
        "theirs",
        &["/bin/cat"],
    );

    let listed = run_command(&socket, &["ls"], None);
    let names: Vec<&str> = listed["processes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|process| process["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["cat", "Echo"], "{listed}");
    assert_eq!(listed["processes"][0]["id"], shell_tab.to_uppercase());
    assert_eq!(listed["processes"][1]["kind"], "agent");
    let agents = run_command(&socket, &["ls", "--kind", "agent"], None);
    assert_eq!(agents["processes"].as_array().unwrap().len(), 1);
    let elsewhere = run_command(&socket, &["ls", "--project-root", "/elsewhere"], None);
    assert_eq!(elsewhere["processes"].as_array().unwrap().len(), 0);

    // A terminal gets the line and Enter.
    let sent = run_command(&socket, &["send", "cat", "hello"], None);
    assert_eq!(sent["sent_bytes"], 6, "{sent}");
    wait_for("cat to echo the line", || {
        let read = run_command(&socket, &["read", &shell_tab[..8]], None);
        read["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|line| *line == "hello")
            .count()
            == 2
    });

    // An agent: its message, then a wait until its output went quiet.
    let sent = run_command(&socket, &["send", "Echo", "do it", "--quiet", "300"], None);
    assert_eq!(sent["wait"]["reason"], "idle", "{sent}");
    assert!(
        sent["output"]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line == "got:do it"),
        "{sent}"
    );
    // Text on standard input is asked for, then sent.
    let asked = run_command(&socket, &["send", "Echo", "-"], None);
    assert_eq!(asked["needsStandardInput"], true, "{asked}");
    let sent = run_command(&socket, &["send", "Echo", "-", "--no-wait"], Some("piped"));
    assert_eq!(sent["sent_bytes"], 6, "{sent}");
    let waited = run_command(&socket, &["wait", "Echo", "--quiet", "300"], None);
    assert_eq!(waited["reason"], "idle", "{waited}");
    assert!(waited["output"]["lines"]
        .as_array()
        .unwrap()
        .iter()
        .any(|line| line == "got:piped"));

    // Keys: Control-C ends cat.
    let pressed = run_command(&socket, &["keys", "cat", "ctrl-c"], None);
    assert_eq!(pressed["sent_bytes"], 1);
    wait_for("cat to exit", || {
        run_command(&socket, &["show", "cat"], None)["process"]["state"]
            .as_str()
            .is_some_and(|state| state.starts_with("exit"))
    });

    // Errors keep the app's codes; other commands need the app.
    let missing = run_command(&socket, &["read", "nothing"], None);
    assert_eq!(missing["exitCode"], 1);
    assert_eq!(
        missing["standardError"],
        "process_not_found: No Cherry process exists with name nothing.\n"
    );
    let theirs = run_command(&socket, &["show", "theirs"], None);
    assert_eq!(theirs["exitCode"], 1, "another owner's tab: {theirs}");
    let spawn = ask(&socket, &command_line(&["todo", "ls"], None));
    assert_eq!(error_code(&spawn), "cherry_unreachable");
    end_sessions(&host.dir().join("host.sock"));
}

#[test]
fn with_no_app_the_host_keeps_monitors_and_wakes_an_idle_subscriber() {
    let host = Host::new();
    let directory = directory_name();
    let socket = App::connect(&host).serve(&directory);
    wait_for("the app's connection to close", || {
        ask(&socket, "{}").contains("is not connected")
    });
    let worker_tab = Uuid::new_v4().to_string();
    create_tab(
        &host,
        "Cherry@test",
        &worker_tab,
        "agent",
        "Echo",
        &[
            "/bin/sh",
            "-c",
            "while read line; do echo \"got:$line\"; done",
        ],
    );
    // The subscriber subscribes from its own session, then echoes what it
    // is typed.
    let answered = host.dir().join("subscribed");
    let subscriber_tab = Uuid::new_v4().to_string();
    create_tab(
        &host,
        "Cherry@test",
        &subscriber_tab,
        "agent",
        "Boss",
        &[
            "/usr/bin/perl",
            "-MIO::Socket::UNIX",
            "-e",
            r#"$| = 1; my $s = IO::Socket::UNIX->new(Peer => $ARGV[0]) or die; print $s "$ARGV[2]\n"; my $a = <$s>; open(my $f, '>', $ARGV[1]) or die; print $f $a; close($f); while (my $l = <STDIN>) { print "heard: $l"; }"#,
            &socket.display().to_string(),
            &answered.display().to_string(),
            &command_line(&["subscribe", "Echo"], None),
        ],
    );
    wait_for("the subscription", || answered.exists());
    let answer: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&answered).unwrap()).unwrap();
    let output: serde_json::Value = serde_json::from_str(
        answer["result"]["runCommand"]["_0"]["standardOutput"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    let id = output["subscription"]["subscription_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(id.starts_with("mon-h"), "{output}");
    assert_eq!(output["subscription"]["wake"], true, "{output}");
    assert_eq!(
        output["subscription"]["subscriber_process_id"],
        subscriber_tab.to_uppercase()
    );

    // The worker answers and goes quiet: done, and the idle subscriber is
    // told.
    run_command(&socket, &["send", "Echo", "hi", "--no-wait"], None);
    wait_for("the wake line", || {
        run_command(&socket, &["read", "Boss"], None)["lines"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| {
                line.as_str().is_some_and(|line| {
                    line.starts_with(&format!(
                        "heard: [cherry] Monitor {id}: 1 event ready (1 done)."
                    ))
                })
            })
    });
    let events = run_command(&socket, &["events", &id, "--timeout", "1000"], None);
    let event = &events["events"][0];
    assert_eq!(event["type"], "done", "{events}");
    assert_eq!(event["basis"], "output_quiet");
    assert_eq!(event["process_id"], worker_tab.to_uppercase());

    // An app serves the socket again: the host's subscription is still the
    // host's to answer.
    let mut app = App::connect(&host);
    app.serve(&directory);
    let listed = run_command(&socket, &["events", &id, "--timeout", "100"], None);
    assert_eq!(listed["subscription_id"], id.as_str(), "{listed}");
    // Nothing reached the app (a request would come before this reply).
    app.call(ClientMessage::List);
    assert!(app.requests.is_empty());
    let removed = run_command(&socket, &["unsubscribe", &id], None);
    assert_eq!(removed["removed"], true);
    end_sessions(&host.dir().join("host.sock"));
}

/// A worker agent: it takes the kickoff, fetches its task and reports, as
/// an agent's `cherry` would.
const WORKER: &str = r##"use IO::Socket::UNIX; $| = 1;
sub ask { my ($req) = @_; my $s = IO::Socket::UNIX->new(Peer => $ENV{CHERRY_CONTROL_SOCKET}) or die "connect: $!"; print $s "$req\n"; my $a = <$s>; return $a; }
print "tab $ENV{MY_TAB}\nready> ";
my $line = <STDIN>;
print "kicked: ", ($line =~ /^You are Cherry task task-h/ ? "yes" : "no"), "\n";
my $mine = ask('{"runCommand":{"_0":{"arguments":["task","mine"]}}}');
print "mine: ", ($mine =~ /list the files/ ? "brief" : $mine), "\n";
my $r = ask('{"runCommand":{"_0":{"arguments":["task","report"],"standardInput":"{\"value\":{\"ok\":true},\"status\":\"ok\",\"summary\":\"done\"}"}}}');
print "report: ", ($r =~ /reported/ ? "ok" : $r), "\n";
sleep 60;
"##;

#[test]
fn with_no_app_the_host_spawns_a_worker_from_the_apps_template_and_keeps_its_task() {
    let host = Host::new();
    let directory = directory_name();
    let placeholder = "00000000-0000-4000-8000-000000000000";
    let socket = {
        let mut app = App::connect(&host);
        match app.call(ClientMessage::ServeAgents {
            owner: "Cherry@test".into(),
            machine: "Laptop".into(),
            directory: directory.clone(),
            agents: vec![AgentTemplate {
                name: "Worker".into(),
                command: vec!["/usr/bin/perl".into(), "-e".into(), WORKER.into()],
                env: [("MY_TAB".to_string(), placeholder.to_string())].into(),
                placeholder: placeholder.into(),
            }],
        }) {
            ServerMessage::ServingAgents { socket } => PathBuf::from(socket),
            other => panic!("{other:?}"),
        }
    };
    wait_for("the app's connection to close", || {
        ask(&socket, "{}").contains("is not connected")
    });

    let unknown = run_command(&socket, &["spawn", "agent", "Nobody", "--task", "x"], None);
    assert_eq!(unknown["exitCode"], 1);
    assert!(unknown["standardError"]
        .as_str()
        .unwrap()
        .starts_with("agent_not_found:"));

    let spawned = run_command(
        &socket,
        &[
            "spawn",
            "agent",
            "worker",
            "--task",
            "list the files",
            "--label",
            "Files",
        ],
        None,
    );
    let task = spawned["task_id"].as_str().unwrap().to_string();
    let run = spawned["run_id"].as_str().unwrap().to_string();
    let tab = spawned["process"]["id"].as_str().unwrap().to_string();
    assert!(
        task.starts_with("task-h") && run.starts_with("run-h"),
        "{spawned}"
    );
    assert_eq!(spawned["process"]["name"], "Files");
    assert_eq!(spawned["task"]["state"], "queued");

    let waited = run_command(
        &socket,
        &["task", "wait", &run, "--until", "all", "--timeout", "40000"],
        None,
    );
    assert_eq!(waited["timed_out"], false, "{waited}");
    assert_eq!(waited["completed"][0]["state"], "reported", "{waited}");
    let got = run_command(&socket, &["task", "get", &task], None);
    assert_eq!(got["result"]["value"]["ok"], true, "{got}");
    assert_eq!(got["result"]["summary"], "done");
    let screen = run_command(&socket, &["read", &tab], None);
    let lines: Vec<&str> = screen["lines"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|line| line.as_str())
        .collect();
    assert!(lines.contains(&format!("tab {tab}").as_str()), "{lines:?}");
    for line in ["kicked: yes", "mine: brief", "report: ok"] {
        assert!(lines.contains(&line), "{lines:?}");
    }

    // A new daemon still has the task.
    end_sessions(&host.dir().join("host.sock"));
    wait_for("the sessions to end", || host.sessions().is_empty());
    let mut host = host;
    host.restart();
    wait_for("the socket bound again", || {
        UnixStream::connect(&socket).is_ok()
    });
    let got = run_command(&socket, &["task", "get", &task], None);
    assert_eq!(got["task"]["state"], "reported", "{got}");
}
