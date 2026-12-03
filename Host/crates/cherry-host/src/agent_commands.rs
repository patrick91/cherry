//! The `cherry` commands the host answers itself (docs/specs/agent-control-in-host.md,
//! phase 2): while no app serves an agent socket, an agent can still list,
//! read, type into and wait on the tabs of its own Mac. The request is the
//! `runCommand` line the app would get (Host/crates/cherry-cli/src/agent.rs);
//! the tabs it reaches are the sessions of the socket's owner (the app that
//! asked for it, `ServeAgents`), and by default those of the caller's
//! project. Answers keep the app's shapes (`ProcessSummary`, the tools'
//! results and error codes) as far as the host knows them. Every other
//! command needs the app and is answered `cherry_unreachable`.
use crate::{
    daemon::{self, Host},
    session::{Command, Session},
};
use cherry_protocol::{
    ProgramStatus, ProgramStatusKind, ProgramStatusState, ServerMessage, SessionInfo, SessionState,
};
use serde_json::{json, Map, Value};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, mpsc, Arc, Mutex, OnceLock},
    thread,
    time::{Duration, Instant},
};

const TAB: &str = "cherry.tab";
const KIND: &str = "cherry.kind";
const AGENT: &str = "cherry.agent";
const COMMAND: &str = "cherry.command";
const PROJECT: &str = "cherry.project";
/// The orchestrator tab a worker the host spawned belongs to.
pub(crate) const PARENT: &str = "cherry.parent";
/// `host` on a session the host started itself.
const SPAWNED_BY: &str = "cherry.spawned-by";

/// Seconds from the Unix epoch to 2001-01-01, the app's date reference.
pub(crate) const REFERENCE_DATE: f64 = 978_307_200.0;
/// Between typed text and its Enter, as the app types them.
const ENTER_DELAY: Duration = Duration::from_millis(150);
const POLL: Duration = Duration::from_millis(50);
/// How long an agent that reports its status has to start a submitted turn
/// before idle counts anyway.
const TURN_START_GRACE: Duration = Duration::from_secs(4);
const SCREEN_TIMEOUT: Duration = Duration::from_secs(5);

/// The commands the host answers; the rest need the app.
pub const COMMANDS: [&str; 13] = [
    "ls",
    "show",
    "read",
    "wait",
    "send",
    "keys",
    "whoami",
    "subscribe",
    "events",
    "unsubscribe",
    "subscriptions",
    "spawn",
    "task",
];

/// Whether the command names something the host made (a subscription), so
/// that the host answers it even while an app serves the socket.
pub fn names_host_state(host: &Host, invocation: &Invocation, session: Option<&str>) -> bool {
    let words = words(&invocation.arguments);
    match words.positionals.as_slice() {
        [command, id, ..] if command == "events" || command == "unsubscribe" => {
            crate::agent_monitors::is_host_subscription(id)
        }
        positionals => {
            crate::agent_tasks::names_host_state(host, positionals, session)
                || spawned_by_host(host, session)
        }
    }
}

/// Whether `session` is an agent the host spawned: the host answers what
/// it can for it, since the app never gave it a token.
fn spawned_by_host(host: &Host, session: Option<&str>) -> bool {
    let Some(session) = session else {
        return false;
    };
    let session = host.registry().sessions.get(session).cloned();
    session.is_some_and(|session| {
        session
            .snapshot_info()
            .tags
            .get(SPAWNED_BY)
            .map(String::as_str)
            == Some("host")
    })
}

/// A `runCommand` request, as far as the host reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub arguments: Vec<String>,
    pub standard_output_is_terminal: bool,
    pub standard_input_is_piped: bool,
    pub standard_input: Option<String>,
    /// The caller's directory (`context.workingDirectory`).
    pub working_directory: Option<String>,
}

/// The invocation in a request line (plain or in a device's envelope);
/// None for anything else (`appInfo`, `callTool`, a typed request).
pub fn invocation(line: &str) -> Option<Invocation> {
    let value: Value = serde_json::from_str(line).ok()?;
    let request = value.get("request").unwrap_or(&value);
    let command = request.pointer("/runCommand/_0")?.as_object()?;
    let arguments = command
        .get("arguments")?
        .as_array()?
        .iter()
        .map(|word| word.as_str().map(str::to_string))
        .collect::<Option<Vec<_>>>()?;
    let flag = |key: &str| command.get(key).and_then(Value::as_bool).unwrap_or(false);
    Some(Invocation {
        arguments,
        standard_output_is_terminal: flag("standardOutputIsTerminal"),
        standard_input_is_piped: flag("standardInputIsPiped"),
        standard_input: command
            .get("standardInput")
            .and_then(Value::as_str)
            .map(str::to_string),
        working_directory: command
            .get("context")
            .and_then(|context| context.get("workingDirectory"))
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

/// Whether the host answers this command itself.
pub fn answers(invocation: &Invocation) -> bool {
    invocation
        .arguments
        .iter()
        .find(|word| *word != "--json")
        .is_some_and(|word| COMMANDS.contains(&word.as_str()))
}

/// What a command prints, as the app's answer line carries it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    pub standard_output: String,
    pub standard_error: String,
    pub exit_code: i64,
    pub needs_standard_input: bool,
}

impl Outcome {
    fn output(text: impl Into<String>) -> Self {
        let mut text = text.into();
        if !text.ends_with('\n') {
            text.push('\n');
        }
        Self {
            standard_output: text,
            ..Self::default()
        }
    }

    /// `code: message` on standard error, exit 1 (as the app's runner).
    fn error(code: &str, message: &str) -> Self {
        Self {
            standard_error: format!("{code}: {message}\n"),
            exit_code: 1,
            ..Self::default()
        }
    }

    fn usage(message: &str, usage: &str) -> Self {
        Self {
            standard_error: format!("{message}\nusage: {usage}\n"),
            exit_code: 2,
            ..Self::default()
        }
    }

    /// The answer line: `{"result":{"runCommand":{"_0":{…}}}}`.
    pub fn line(&self) -> String {
        let mut result = Map::new();
        result.insert("standardOutput".into(), json!(self.standard_output));
        result.insert("standardError".into(), json!(self.standard_error));
        result.insert("exitCode".into(), json!(self.exit_code));
        if self.needs_standard_input {
            result.insert("needsStandardInput".into(), json!(true));
        }
        json!({"result": {"runCommand": {"_0": Value::Object(result)}}}).to_string()
    }
}

/// A tool error: its code and message.
pub(crate) struct Refusal(pub(crate) &'static str, pub(crate) String);

pub(crate) type Answer = Result<Value, Refusal>;

/// The words of a command: positionals and `--flag value` pairs.
pub(crate) struct Words {
    pub(crate) positionals: Vec<String>,
    pub(crate) flags: HashMap<String, String>,
    json: bool,
}

fn words(arguments: &[String]) -> Words {
    let mut positionals = Vec::new();
    let mut flags = HashMap::new();
    let mut json = false;
    let mut rest = arguments.iter().peekable();
    let mut literal = false;
    while let Some(word) = rest.next() {
        if literal {
            positionals.push(word.clone());
        } else if word == "--" {
            literal = true;
        } else if word == "--json" && !json {
            json = true;
        } else if let Some(flag) = word.strip_prefix("--").filter(|flag| !flag.is_empty()) {
            if let Some((name, value)) = flag.split_once('=') {
                flags.insert(name.to_string(), value.to_string());
            } else if let Some(name) = flag.strip_prefix("no-") {
                flags.insert(name.to_string(), "false".into());
            } else {
                // A switch takes the next word only when it is a boolean.
                let takes_value = rest.peek().is_some_and(|next| {
                    !next.starts_with("--")
                        && (!is_switch(flag)
                            || ["true", "false", "yes", "no", "1", "0"].contains(&next.as_str()))
                });
                let value = if takes_value {
                    rest.next().cloned().unwrap_or_default()
                } else {
                    "true".into()
                };
                flags.insert(flag.to_string(), value);
            }
        } else {
            positionals.push(word.clone());
        }
    }
    Words {
        positionals,
        flags,
        json,
    }
}

/// Flags that take no value unless one of true/false follows.
fn is_switch(flag: &str) -> bool {
    matches!(flag, "wait" | "require-new-output" | "wait-for-idle")
}

impl Words {
    pub(crate) fn number(&self, names: &[&str]) -> Result<Option<u64>, Outcome> {
        for name in names {
            if let Some(value) = self.flags.get(*name) {
                return value.parse().map(Some).map_err(|_| {
                    Outcome::usage(&format!("--{name} takes a whole number"), "cherry --help")
                });
            }
        }
        Ok(None)
    }

    pub(crate) fn switch(&self, names: &[&str], default: bool) -> bool {
        names
            .iter()
            .find_map(|name| self.flags.get(*name))
            .map(|value| matches!(value.as_str(), "true" | "yes" | "1"))
            .unwrap_or(default)
    }
}

/// Who asks: the socket's owner and Mac, and the caller's session.
pub struct Caller<'a> {
    pub owner: &'a str,
    pub machine: &'a str,
    pub session: Option<String>,
    /// The agent socket the request came on.
    pub socket: &'a str,
    /// The agents the app launches (`ServeAgents`).
    pub templates: &'a [cherry_protocol::AgentTemplate],
}

/// The answer line for a command `answers` accepted.
pub fn answer(host: &Arc<Host>, caller: &Caller, invocation: &Invocation) -> String {
    run(host, caller, invocation).line()
}

fn run(host: &Arc<Host>, caller: &Caller, invocation: &Invocation) -> Outcome {
    let words = words(&invocation.arguments);
    let Some((command, positionals)) = words.positionals.split_first() else {
        return Outcome::usage("No command.", "cherry COMMAND");
    };
    let human = invocation.standard_output_is_terminal && !words.json;
    let tabs = Tabs::of(host, caller, words.flags.get("project-root").cloned());
    let result = match command.as_str() {
        "ls" => list(&tabs, &words),
        "show" => tabs.find(positionals.first()).and_then(|tab| status(&tab)),
        "read" => tabs
            .find(positionals.first())
            .and_then(|tab| read(&tab, &words, None)),
        "wait" => tabs
            .find(positionals.first())
            .and_then(|tab| wait_command(host, &tab, &words, 50_000)),
        "send" => {
            let Some(target) = positionals.first() else {
                return Outcome::usage(
                    "cherry send needs a tab: its ID or name.",
                    "cherry send ID [TEXT | -] [--no-wait]",
                );
            };
            let text = match positionals.get(1).map(String::as_str) {
                Some("-") | None => match &invocation.standard_input {
                    Some(text) => text.clone(),
                    None if positionals.get(1).is_some() || invocation.standard_input_is_piped => {
                        return Outcome {
                            needs_standard_input: true,
                            ..Outcome::default()
                        }
                    }
                    None => {
                        return Outcome::usage(
                            "cherry send needs the text to send.",
                            "cherry send ID [TEXT | -] [--no-wait]",
                        )
                    }
                },
                Some(text) => text.to_string(),
            };
            tabs.find(Some(target))
                .and_then(|tab| send(host, &tab, &words, &text))
        }
        "keys" => {
            let Some((target, keys)) = positionals
                .split_first()
                .filter(|(_, keys)| !keys.is_empty())
            else {
                return Outcome::usage("cherry keys needs a tab and keys.", "cherry keys ID KEY…");
            };
            let bytes = match key_bytes(keys) {
                Ok(bytes) => bytes,
                Err(message) => return Outcome::usage(&message, "cherry keys ID KEY…"),
            };
            tabs.find(Some(target)).and_then(|tab| press(&tab, bytes))
        }
        "whoami" => Ok(whoami(&tabs, caller)),
        "spawn" if positionals.first().map(String::as_str) == Some("agent") => {
            crate::agent_tasks::spawn(
                host,
                &crate::agent_tasks::Spawner {
                    owner: caller.owner,
                    session: caller.session.as_deref(),
                    socket: caller.socket,
                    templates: caller.templates,
                    working_directory: invocation.working_directory.as_deref(),
                },
                &tabs,
                positionals.get(1),
                &words,
                invocation.standard_input.as_deref(),
            )
        }
        "task" => crate::agent_tasks::run(
            host,
            caller.owner,
            caller.session.as_deref(),
            positionals,
            &words,
            invocation.standard_input.as_deref(),
        ),
        "subscribe" | "events" | "unsubscribe" | "subscriptions" => crate::agent_monitors::run(
            host,
            caller.owner,
            caller.session.as_deref(),
            &tabs,
            command,
            positionals,
            &words,
        ),
        other => Err(Refusal(
            "cherry_unreachable",
            format!("`cherry {other}` needs Cherry, which is not connected."),
        )),
    };
    match result {
        Ok(value) if human => Outcome::output(render(command, &value)),
        Ok(value) => Outcome::output(value.to_string()),
        Err(Refusal("needs_standard_input", _)) => Outcome {
            needs_standard_input: true,
            ..Outcome::default()
        },
        Err(Refusal("usage", message)) => Outcome {
            standard_error: message,
            exit_code: 2,
            ..Outcome::default()
        },
        Err(Refusal(code, message)) => Outcome::error(code, &message),
    }
}

/// The tabs a caller reaches: sessions of the socket's owner with a tab.
pub(crate) struct Tabs {
    pub(crate) all: Vec<Tab>,
    /// The caller's own tab, when it runs in one.
    pub(crate) own: Option<Tab>,
    /// The project the caller works in: its tab's, or `--project-root`.
    pub(crate) project: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Tab {
    pub(crate) id: String,
    pub(crate) info: SessionInfo,
    pub(crate) session: Arc<Session>,
}

impl Tab {
    pub(crate) fn kind(&self) -> &str {
        self.info
            .tags
            .get(KIND)
            .map(String::as_str)
            .unwrap_or("terminal")
    }

    pub(crate) fn is_agent(&self) -> bool {
        self.kind() == "agent"
    }

    fn project(&self) -> Option<&str> {
        self.info.tags.get(PROJECT).map(String::as_str)
    }

    pub(crate) fn output(&self) -> u64 {
        self.session.output.load(Ordering::SeqCst)
    }

    pub(crate) fn refresh(&mut self) {
        self.info = self.session.snapshot_info();
    }

    pub(crate) fn name(&self) -> String {
        if !self.info.name.is_empty() {
            return self.info.name.clone();
        }
        for tag in [COMMAND, AGENT] {
            if let Some(name) = self.info.tags.get(tag).filter(|name| !name.is_empty()) {
                return name.clone();
            }
        }
        self.info
            .command
            .first()
            .map(|program| program.rsplit('/').next().unwrap_or(program).to_string())
            .unwrap_or_default()
    }
}

/// Whether a project tag names `root`: the same, or a device's key of it
/// (`device:<uuid>:<root>`).
fn same_project(tag: &str, root: &str) -> bool {
    tag == root || tag.strip_suffix(root).is_some_and(|key| key.ends_with(':'))
}

impl Tabs {
    fn of(host: &Host, caller: &Caller, project_root: Option<String>) -> Self {
        let sessions: Vec<Arc<Session>> = host.registry().sessions.values().cloned().collect();
        let mut all: Vec<Tab> = sessions
            .into_iter()
            .filter_map(|session| {
                let info = session.snapshot_info();
                let id = info.tags.get(TAB)?.to_uppercase();
                (info.owner.as_deref() == Some(caller.owner)).then_some(Tab { id, info, session })
            })
            .collect();
        all.sort_by_key(|tab| tab.info.created_at);
        let own = caller
            .session
            .as_ref()
            .and_then(|session| all.iter().find(|tab| &tab.info.id == session).cloned());
        let project = project_root.or_else(|| {
            own.as_ref()
                .and_then(|tab| tab.project())
                .map(str::to_string)
        });
        Self { all, own, project }
    }

    pub(crate) fn in_project(&self) -> impl Iterator<Item = &Tab> {
        self.all
            .iter()
            .filter(|tab| match (&self.project, tab.project()) {
                (Some(project), Some(tag)) => tag == project || same_project(tag, project),
                (Some(_), None) => false,
                (None, _) => true,
            })
    }

    /// A tab by ID (any of the owner's, or a unique prefix of 8 or more),
    /// by name (in the caller's project first), or the caller's own.
    pub(crate) fn find(&self, selector: Option<&String>) -> Result<Tab, Refusal> {
        let Some(selector) = selector else {
            return self.own.clone().ok_or_else(|| {
                Refusal(
                    "missing_process_selector",
                    "Provide process_id or process_name.".into(),
                )
            });
        };
        let upper = selector.to_uppercase();
        if let Some(tab) = self
            .all
            .iter()
            .find(|tab| tab.id == upper || tab.info.id == *selector)
        {
            return Ok(tab.clone());
        }
        let by_name = |tabs: Vec<&Tab>| -> Result<Option<Tab>, Refusal> {
            let lower = selector.to_lowercase();
            let named: Vec<&Tab> = tabs
                .into_iter()
                .filter(|tab| {
                    [
                        tab.info.tags.get(COMMAND),
                        tab.info.tags.get(AGENT),
                        Some(&tab.name()),
                    ]
                    .into_iter()
                    .flatten()
                    .any(|name| name.to_lowercase() == lower)
                })
                .collect();
            match named.as_slice() {
                [] => Ok(None),
                [tab] => Ok(Some((*tab).clone())),
                _ => Err(Refusal(
                    "ambiguous_process_name",
                    format!(
                        "More than one Cherry process is named {selector}: {}.",
                        named
                            .iter()
                            .map(|tab| tab.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                )),
            }
        };
        if let Some(tab) = by_name(self.in_project().collect())? {
            return Ok(tab);
        }
        if upper.len() >= 8 && upper.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            let prefixed: Vec<&Tab> = self
                .all
                .iter()
                .filter(|tab| tab.id.starts_with(&upper))
                .collect();
            match prefixed.as_slice() {
                [tab] => return Ok((*tab).clone()),
                [] => {}
                _ => {
                    return Err(Refusal(
                        "ambiguous_process_id",
                        format!("More than one Cherry terminal's id starts with {selector}."),
                    ))
                }
            }
        }
        if let Ok(uuid) = uuid::Uuid::parse_str(selector) {
            return Err(Refusal(
                "terminal_not_found",
                format!(
                    "No Cherry terminal exists with id {}.",
                    uuid.hyphenated().to_string().to_uppercase()
                ),
            ));
        }
        Err(Refusal(
            "process_not_found",
            format!("No Cherry process exists with name {selector}."),
        ))
    }
}

/// The program's own status record, the root one.
pub(crate) fn root_status(info: &SessionInfo) -> Option<&ProgramStatus> {
    info.program_status
        .iter()
        .find(|record| record.id.is_empty())
}

pub(crate) fn activity(info: &SessionInfo) -> &'static str {
    match root_status(info) {
        None => "unknown",
        Some(record) => match record.state {
            ProgramStatusState::Idle | ProgramStatusState::Done => "idle",
            ProgramStatusState::Working => "working",
            ProgramStatusState::Blocked => match record.kind {
                Some(ProgramStatusKind::Question) | Some(ProgramStatusKind::Auth) => "needs_input",
                _ => "permission",
            },
            ProgramStatusState::Error => "error",
            ProgramStatusState::Unknown => "unknown",
        },
    }
}

pub(crate) fn state(info: &SessionInfo) -> String {
    match info.state {
        SessionState::Running => "live".into(),
        SessionState::Exited => match info.exit_code {
            Some(code) => format!("exit {code}"),
            None => "failed".into(),
        },
    }
}

/// The program an agent or command tab runs: the line its shell runs.
fn command_line(info: &SessionInfo) -> String {
    match info.command.iter().position(|word| word == "-c") {
        Some(index) if index + 1 < info.command.len() => info.command[index + 1].clone(),
        _ => info.command.join(" "),
    }
}

/// A `ProcessSummary` as the app encodes it, for what the host knows.
pub(crate) fn summary(tab: &Tab, line_count: Option<usize>) -> Value {
    let info = &tab.info;
    let mut process = Map::new();
    let running = info.state == SessionState::Running;
    process.insert("accepts_input".into(), json!(running));
    process.insert("id".into(), json!(tab.id));
    process.insert("kind".into(), json!(tab.kind()));
    process.insert("name".into(), json!(tab.name()));
    process.insert("output_version".into(), json!(tab.output()));
    process.insert("content_version".into(), json!(tab.output()));
    process.insert("selected".into(), json!(false));
    process.insert("state".into(), json!(state(info)));
    process.insert("working_directory".into(), json!(info.cwd));
    process.insert("uses_alternate_screen".into(), json!(info.alternate_screen));
    if let Some(count) = line_count {
        process.insert("line_count".into(), json!(count));
    }
    if let Some(pid) = info.pid.filter(|_| running) {
        process.insert("pid".into(), json!(pid));
    }
    if let Some(code) = info.exit_code {
        process.insert("exit_code".into(), json!(code));
    }
    if info.created_at > 0 {
        process.insert(
            "started_at".into(),
            json!(info.created_at as f64 / 1000.0 - REFERENCE_DATE),
        );
    }
    if let Some(name) = info.tags.get(COMMAND).filter(|name| !name.is_empty()) {
        process.insert("command_name".into(), json!(name));
    }
    if tab.kind() != "terminal" {
        process.insert("command_line".into(), json!(command_line(info)));
    }
    if tab.is_agent() {
        if let Some(name) = info.tags.get(AGENT).filter(|name| !name.is_empty()) {
            process.insert("agent_name".into(), json!(name));
        }
        process.insert("agent_activity_state".into(), json!(activity(info)));
    }
    if let Some(record) = root_status(info) {
        if let Ok(Value::Object(mut status)) = serde_json::to_value(record) {
            status.remove("id");
            process.insert("program_status".into(), Value::Object(status));
        }
    }
    Value::Object(process)
}

fn list(tabs: &Tabs, words: &Words) -> Answer {
    let kind = words.flags.get("kind");
    if let Some(kind) = kind {
        if !["terminal", "agent", "command"].contains(&kind.as_str()) {
            return Err(Refusal(
                "invalid_process_kind",
                format!("Unknown process kind {kind}; use terminal, agent or command."),
            ));
        }
    }
    let processes: Vec<Value> = tabs
        .in_project()
        .filter(|tab| kind.is_none_or(|kind| tab.kind() == kind))
        .map(|tab| summary(tab, None))
        .collect();
    let mut result = Map::new();
    result.insert("processes".into(), Value::Array(processes));
    if let Some(project) = &tabs.project {
        result.insert("active_project_root".into(), json!(project));
    }
    Ok(Value::Object(result))
}

/// The session's text: its history and screen, one line each.
pub(crate) fn screen_lines(tab: &Tab) -> Result<(Vec<String>, bool), Refusal> {
    let (reply, replied) = mpsc::sync_channel(1);
    let unreadable = || {
        Refusal(
            "output_unavailable",
            format!("Could not read the output of {}.", tab.name()),
        )
    };
    tab.session
        .send(Command::Screen {
            scrollback: true,
            max_lines: None,
            reply,
        })
        .map_err(|_| unreadable())?;
    match replied.recv_timeout(SCREEN_TIMEOUT) {
        Ok(ServerMessage::ScreenText {
            text,
            alternate_screen,
            ..
        }) => {
            let mut lines: Vec<String> = text
                .split('\n')
                .map(|line| line.strip_suffix('\r').unwrap_or(line).to_string())
                .collect();
            while lines.last().is_some_and(|line| line.trim().is_empty()) {
                lines.pop();
            }
            Ok((lines, alternate_screen))
        }
        _ => Err(unreadable()),
    }
}

fn status(tab: &Tab) -> Answer {
    let (lines, _) = screen_lines(tab)?;
    Ok(json!({"process": summary(tab, Some(lines.len()))}))
}

/// `get_process_output`: the last `line_limit` lines (200), or those from
/// `start_line`.
fn read(tab: &Tab, words: &Words, default_limit: Option<u64>) -> Answer {
    let limit = words
        .number(&["lines", "line-limit"])
        .map_err(|usage| Refusal("usage", usage.standard_error))?
        .or(default_limit)
        .unwrap_or(200)
        .clamp(1, 2000) as usize;
    let start = words
        .number(&["from", "start-line"])
        .map_err(|usage| Refusal("usage", usage.standard_error))?;
    output(tab, limit, start.map(|start| start as usize))
}

pub(crate) fn output(tab: &Tab, limit: usize, start: Option<usize>) -> Answer {
    let version = tab.output();
    let (lines, alternate) = screen_lines(tab)?;
    let total = lines.len();
    let start = start
        .map(|start| start.min(total))
        .unwrap_or(total.saturating_sub(limit));
    let end = total.min(start + limit);
    Ok(json!({
        "content_version": version,
        "end_line_exclusive": end,
        "lines": lines[start..end],
        "output_version": version,
        "screen": if alternate { "alternate" } else { "primary" },
        "start_line": start,
        "terminal_id": tab.id,
        "total_lines": total,
    }))
}

/// What the host typed into a session last: the output offset then, when,
/// and whether its agent was at work.
#[derive(Clone, Copy)]
pub(crate) struct Typed {
    pub(crate) output: u64,
    pub(crate) at: Instant,
    pub(crate) agent_was_working: bool,
}

pub(crate) fn typed() -> &'static Mutex<HashMap<String, Typed>> {
    static TYPED: OnceLock<Mutex<HashMap<String, Typed>>> = OnceLock::new();
    TYPED.get_or_init(Default::default)
}

/// One typist per session: two commands' lines never interleave.
pub(crate) fn typing_lock(session: &str) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();
    let mut locks = LOCKS
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    locks.retain(|_, lock| Arc::strong_count(lock) > 1);
    locks.entry(session.to_string()).or_default().clone()
}

/// Writes to a session's terminal as `SendInput` does, within its input gate.
pub(crate) fn type_bytes(tab: &Tab, data: &[u8]) -> Result<(), Refusal> {
    let session = &tab.session;
    let not_running = || {
        Refusal(
            "process_not_accepting_input",
            format!("{} is not running.", tab.name()),
        )
    };
    if !session.is_running() {
        return Err(not_running());
    }
    if session.input.full() && !session.input.wait_for_room(daemon::config().input_wait) {
        return Err(Refusal(
            "input_not_delivered",
            format!("{} is not reading its input.", tab.name()),
        ));
    }
    session.input.reserve(data.len());
    if session
        .send(Command::Send {
            data: data.to_vec(),
        })
        .is_err()
    {
        session.input.release(data.len());
        return Err(not_running());
    }
    Ok(())
}

/// When `tab`'s output last changed, as far as the host looked: the first
/// look counts as a change.
pub(crate) fn quiet_since(tab: &Tab) -> Instant {
    static SEEN: OnceLock<Mutex<HashMap<String, (u64, Instant)>>> = OnceLock::new();
    let mut seen = SEEN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let output = tab.output();
    let entry = seen
        .entry(tab.info.id.clone())
        .or_insert((output, Instant::now()));
    if entry.0 != output {
        *entry = (output, Instant::now());
    }
    entry.1
}

/// Whether an agent can take a line of Cherry's now: running, idle (as
/// it reports, else its output still for 2 s), and nothing typed into it
/// for 10 s (`subscriberTakesWakeLine`).
pub(crate) fn takes_line(tab: &Tab) -> bool {
    if tab.info.state != SessionState::Running || !tab.is_agent() {
        return false;
    }
    let idle = match root_status(&tab.info) {
        Some(_) => activity(&tab.info) == "idle",
        None => true,
    };
    let typed_recently = typed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&tab.info.id)
        .is_some_and(|typed| typed.at.elapsed() < Duration::from_secs(10));
    idle && !typed_recently && quiet_since(tab).elapsed() >= Duration::from_secs(2)
}

/// Types a line of Cherry's (a wake line) into an agent: its text, then
/// Enter on its own, under the tab's typing lock.
pub(crate) fn type_cherry_line(tab: &Tab, text: &str) -> Result<(), Refusal> {
    let mut tab = tab.clone();
    let lock = typing_lock(&tab.info.id);
    let _typing = lock.lock().unwrap_or_else(|e| e.into_inner());
    tab.refresh();
    refuse_blocked(&tab)?;
    let before = Typed {
        output: tab.output(),
        at: Instant::now(),
        agent_was_working: activity(&tab.info) == "working",
    };
    type_bytes(&tab, text.as_bytes())?;
    thread::sleep(ENTER_DELAY);
    type_bytes(&tab, b"\r")?;
    typed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(tab.info.id.clone(), before);
    Ok(())
}

fn refuse_blocked(tab: &Tab) -> Result<(), Refusal> {
    let Some(record) =
        root_status(&tab.info).filter(|record| record.state == ProgramStatusState::Blocked)
    else {
        return Ok(());
    };
    let question = matches!(
        record.kind,
        Some(ProgramStatusKind::Question) | Some(ProgramStatusKind::Auth)
    );
    let said = if record.message.is_empty() {
        String::new()
    } else {
        format!(": {}", record.message)
    };
    Err(if question {
        Refusal(
            "agent_awaiting_input",
            format!("Agent '{}' is waiting for an answer{said}", tab.name()),
        )
    } else {
        Refusal(
            "agent_awaiting_permission",
            format!("Agent '{}' is waiting for permission{said}", tab.name()),
        )
    })
}

/// `send_agent_message` into an agent (its text, then Enter, and by default
/// a wait for its turn to end), else `send_process_input` with Enter.
fn send(host: &Host, tab: &Tab, words: &Words, text: &str) -> Answer {
    let mut tab = tab.clone();
    let lock = typing_lock(&tab.info.id);
    let _typing = lock.lock().unwrap_or_else(|e| e.into_inner());
    tab.refresh();
    if tab.is_agent() {
        refuse_blocked(&tab)?;
    }
    let trimmed = text.trim_end_matches(['\r', '\n']);
    let body: Vec<u8> = if tab.is_agent() && trimmed.contains(['\n', '\r']) {
        let text = trimmed.replace("\r\n", "\n").replace('\r', "\n");
        if tab.info.bracketed_paste == Some(false) {
            text.into_bytes()
        } else {
            [b"\x1b[200~".as_slice(), text.as_bytes(), b"\x1b[201~"].concat()
        }
    } else {
        trimmed
            .replace("\r\n", "\r")
            .replace('\n', "\r")
            .into_bytes()
    };
    let before = Typed {
        output: tab.output(),
        at: Instant::now(),
        agent_was_working: activity(&tab.info) == "working",
    };
    type_bytes(&tab, &body)?;
    thread::sleep(ENTER_DELAY);
    type_bytes(&tab, b"\r")?;
    typed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(tab.info.id.clone(), before);
    let sent = body.len() + 1;
    drop(_typing);
    tab.refresh();
    if !tab.is_agent() {
        return Ok(json!({"process_id": tab.id, "sent_bytes": sent}));
    }
    let waits = words.switch(&["wait", "wait-for-idle"], true);
    if !waits {
        return Ok(json!({"process": summary(&tab, None), "sent_bytes": sent}));
    }
    let wait = wait_command(host, &tab, words, 40_000)?;
    let output = wait.get("output").cloned().unwrap_or(Value::Null);
    let process = wait.get("process").cloned().unwrap_or(Value::Null);
    Ok(json!({"output": output, "process": process, "sent_bytes": sent, "wait": wait}))
}

/// `wait_for_process_idle`: until the tab printed something since the last
/// input the host typed (or now) and went quiet; an agent that reports its
/// status, until it reports idle after its turn started.
fn wait_command(host: &Host, tab: &Tab, words: &Words, default_timeout: u64) -> Answer {
    let usage = |usage: Outcome| Refusal("usage", usage.standard_error);
    let timeout = words
        .number(&["timeout", "timeout-ms"])
        .map_err(usage)?
        .unwrap_or(default_timeout);
    let timeout = Duration::from_millis(timeout.clamp(1, 300_000));
    let quiet = Duration::from_millis(
        words
            .number(&["quiet", "quiet-ms"])
            .map_err(usage)?
            .unwrap_or(1_000),
    )
    .min(timeout);
    let limit = words
        .number(&["lines", "line-limit"])
        .map_err(usage)?
        .unwrap_or(200)
        .clamp(1, 2000) as usize;
    let last = typed()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&tab.info.id)
        .copied();
    let since = words
        .number(&["since-output-version"])
        .map_err(usage)?
        .or(last.map(|last| last.output))
        .unwrap_or_else(|| tab.output());
    let require_new = words.switch(&["require-new-output"], true);
    let mut tab = tab.clone();
    let started = Instant::now();
    let mut seen = tab.output();
    let mut changed = Instant::now();
    let mut turn_started = last.is_some_and(|last| last.agent_was_working);
    let reports = |tab: &Tab| tab.is_agent() && root_status(&tab.info).is_some();
    let reason = loop {
        tab.refresh();
        let gone = !host.registry().sessions.contains_key(&tab.info.id);
        if gone && tab.info.state == SessionState::Running {
            break "closed";
        }
        if tab.info.state == SessionState::Exited {
            break "exited";
        }
        let now = tab.output();
        if now != seen {
            seen = now;
            changed = Instant::now();
        }
        let new_output = now > since || !require_new;
        let still = changed.elapsed() >= quiet;
        if reports(&tab) {
            match activity(&tab.info) {
                "permission" => break "permission",
                "needs_input" => break "needs_input",
                "error" => break "agent_error",
                "working" => turn_started = true,
                "idle" => {
                    let grace = last.is_none_or(|last| last.at.elapsed() >= TURN_START_GRACE);
                    if new_output && still && (turn_started || grace) {
                        break "idle";
                    }
                }
                _ => {}
            }
        } else if new_output && still {
            break "idle";
        }
        if started.elapsed() >= timeout {
            break "timed_out";
        }
        thread::sleep(POLL);
    };
    let output = output(&tab, limit, None).unwrap_or(Value::Null);
    let mut result = Map::new();
    result.insert("reason".into(), json!(reason));
    result.insert("timed_out".into(), json!(reason == "timed_out"));
    result.insert("observed_new_output".into(), json!(tab.output() > since));
    result.insert("output_version".into(), json!(tab.output()));
    result.insert("since_output_version".into(), json!(since));
    result.insert("output".into(), output);
    result.insert("process".into(), summary(&tab, None));
    if tab.is_agent() {
        result.insert("agent_activity_state".into(), json!(activity(&tab.info)));
        if reports(&tab) && last.is_some() {
            result.insert("turn_started".into(), json!(turn_started));
        }
    }
    Ok(Value::Object(result))
}

/// The bytes of `cherry keys` names, as the app's `CherryCLI.keyBytes`.
fn key_bytes(keys: &[String]) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    for key in keys {
        let lower = key.to_lowercase();
        let named: Option<&[u8]> = match lower.as_str() {
            "up" => Some(b"\x1b[A"),
            "down" => Some(b"\x1b[B"),
            "right" => Some(b"\x1b[C"),
            "left" => Some(b"\x1b[D"),
            "enter" | "return" => Some(b"\r"),
            "tab" => Some(b"\t"),
            "shift-tab" => Some(b"\x1b[Z"),
            "esc" | "escape" => Some(b"\x1b"),
            "space" => Some(b" "),
            "backspace" => Some(b"\x7f"),
            "delete" => Some(b"\x1b[3~"),
            "home" => Some(b"\x1b[H"),
            "end" => Some(b"\x1b[F"),
            "pageup" => Some(b"\x1b[5~"),
            "pagedown" => Some(b"\x1b[6~"),
            "f1" => Some(b"\x1bOP"),
            "f2" => Some(b"\x1bOQ"),
            "f3" => Some(b"\x1bOR"),
            "f4" => Some(b"\x1bOS"),
            _ => None,
        };
        if let Some(named) = named {
            bytes.extend_from_slice(named);
            continue;
        }
        let control = lower
            .strip_prefix("ctrl-")
            .or_else(|| lower.strip_prefix("c-"))
            .filter(|rest| rest.chars().count() == 1);
        if let Some(rest) = control {
            let character = rest.to_uppercase().chars().next().unwrap_or(' ');
            if ('@'..='_').contains(&character) {
                bytes.push(character as u8 & 0x1f);
                continue;
            }
        }
        if key.chars().count() == 1 {
            bytes.extend_from_slice(key.as_bytes());
            continue;
        }
        return Err(format!("Unknown key {key}."));
    }
    Ok(bytes)
}

/// Arrows, Home and End as the program reads them: `ESC O x` while it set
/// application cursor keys (and no kitty keyboard flags).
fn cursor_keys(info: &SessionInfo, bytes: Vec<u8>) -> Vec<u8> {
    if !info.application_cursor_keys || info.kitty_keyboard_flags != 0 {
        return bytes;
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index..].starts_with(b"\x1b[")
            && bytes
                .get(index + 2)
                .is_some_and(|byte| b"ABCDHF".contains(byte))
        {
            out.extend_from_slice(&[0x1b, b'O', bytes[index + 2]]);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    out
}

fn press(tab: &Tab, bytes: Vec<u8>) -> Answer {
    let mut tab = tab.clone();
    let lock = typing_lock(&tab.info.id);
    let _typing = lock.lock().unwrap_or_else(|e| e.into_inner());
    tab.refresh();
    let bytes = cursor_keys(&tab.info, bytes);
    type_bytes(&tab, &bytes)?;
    Ok(json!({"process_id": tab.id, "sent_bytes": bytes.len()}))
}

fn whoami(tabs: &Tabs, caller: &Caller) -> Value {
    let mut result = Map::new();
    if let Some(own) = &tabs.own {
        result.insert("caller_process_id".into(), json!(own.id));
    }
    if let Some(project) = &tabs.project {
        result.insert("effective_project_root".into(), json!(project));
    }
    result.insert(
        "cherry".into(),
        json!(format!(
            "Cherry on {} is not connected; this Mac's session host answered.",
            caller.machine
        )),
    );
    Value::Object(result)
}

/// What a terminal shows instead of JSON (`CherryCLIRunner`'s renderings).
fn render(command: &str, value: &Value) -> String {
    match command {
        "ls" => {
            let mut rows = vec![format!("{:<10} {:<9} {:<10} NAME", "ID", "KIND", "STATE")];
            for process in value["processes"].as_array().into_iter().flatten() {
                let id = process["id"].as_str().unwrap_or_default();
                rows.push(format!(
                    "{:<10} {:<9} {:<10} {}",
                    id.get(..8).unwrap_or(id),
                    process["kind"].as_str().unwrap_or_default(),
                    process["state"].as_str().unwrap_or_default(),
                    process["name"].as_str().unwrap_or_default(),
                ));
            }
            rows.join("\n")
        }
        "read" => value["lines"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        "show" => value["process"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, value)| match value {
                Value::String(text) => format!("{key}: {text}"),
                other => format!("{key}: {other}"),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => serde_json::to_string_pretty(value).unwrap_or_default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| word.to_string()).collect()
    }

    #[test]
    fn a_run_command_line_is_read_plain_or_in_a_devices_envelope() {
        let plain = r#"{"runCommand":{"_0":{"arguments":["ls","--json"],"context":{"callerProcessID":"X"},"standardOutputIsTerminal":true,"standardInputIsPiped":false}}}"#;
        let invocation = invocation(plain).unwrap();
        assert_eq!(invocation.arguments, args(&["ls", "--json"]));
        assert!(invocation.standard_output_is_terminal);
        assert!(answers(&invocation));
        let wrapped =
            format!(r#"{{"cherryAuth":{{"token":"t","processID":"p"}},"request":{plain}}}"#);
        assert_eq!(super::invocation(&wrapped).unwrap(), invocation);
        assert!(super::invocation(r#"{"appInfo":{}}"#).is_none());
        let todo =
            super::invocation(r#"{"runCommand":{"_0":{"arguments":["todo","ls"]}}}"#).unwrap();
        assert!(!answers(&todo));
    }

    #[test]
    fn words_split_flags_and_positionals_as_the_apps_parser() {
        let parsed = words(&args(&[
            "send",
            "Claude",
            "--no-wait",
            "--timeout",
            "5",
            "--json",
            "--",
            "--literal",
        ]));
        assert_eq!(parsed.positionals, args(&["send", "Claude", "--literal"]));
        assert_eq!(parsed.flags["wait"], "false");
        assert_eq!(parsed.flags["timeout"], "5");
        assert!(parsed.json);
        let parsed = words(&args(&["send", "x", "--wait", "hello"]));
        assert_eq!(parsed.flags["wait"], "true");
        assert_eq!(parsed.positionals, args(&["send", "x", "hello"]));
    }

    #[test]
    fn keys_are_the_apps_bytes_and_follow_application_cursor_mode() {
        assert_eq!(
            key_bytes(&args(&["up", "ctrl-c", "Enter", "x"])).unwrap(),
            b"\x1b[A\x03\rx"
        );
        assert!(key_bytes(&args(&["hyper-q"])).is_err());
        let mut info: SessionInfo = serde_json::from_value(json!({
            "id": "s", "name": "", "cwd": "/", "command": ["sh"], "cols": 80, "rows": 24,
            "state": "running", "pid": null, "exit_code": null, "attached": false, "exit_signal": null
        }))
        .unwrap();
        assert_eq!(cursor_keys(&info, b"\x1b[A".to_vec()), b"\x1b[A");
        info.application_cursor_keys = true;
        assert_eq!(
            cursor_keys(&info, b"\x1b[A\x1b[3~".to_vec()),
            b"\x1bOA\x1b[3~"
        );
        info.kitty_keyboard_flags = 1;
        assert_eq!(cursor_keys(&info, b"\x1b[A".to_vec()), b"\x1b[A");
    }

    #[test]
    fn a_device_project_key_names_its_folder() {
        assert!(same_project("/work/app", "/work/app"));
        assert!(same_project("device:1234:/work/app", "/work/app"));
        assert!(!same_project("/work/app2", "/work/app"));
    }

    #[test]
    fn the_answer_line_has_the_apps_run_command_shape() {
        let line =
            Outcome::error("process_not_found", "No Cherry process exists with name x.").line();
        let value: Value = serde_json::from_str(&line).unwrap();
        let result = &value["result"]["runCommand"]["_0"];
        assert_eq!(result["exitCode"], 1);
        assert_eq!(
            result["standardError"],
            "process_not_found: No Cherry process exists with name x.\n"
        );
    }
}
