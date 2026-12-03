//! Spawned workers and their tasks, kept by the host while no app serves
//! its agents (docs/specs/agent-control-in-host.md, phase 4): `cherry spawn
//! agent NAME --task …` starts the agent from the app's template
//! (`AgentTemplate`, sent with `ServeAgents`) as a session tagged with its
//! orchestrator (`cherry.parent`), types the app's kickoff line once it is
//! ready, and `cherry task mine|report|progress|get|list|wait|cancel` follow
//! the app's shapes (Sources/Cherry/AgentTasks.swift). Tasks and runs the
//! host made are `task-h…` and `run-h…`; they, and the commands of a worker
//! the host spawned, stay the host's to answer once an app serves the
//! socket again. They are saved in the state directory (`agent-tasks.json`)
//! and survive the daemon.
use crate::{
    agent_commands::{
        activity, root_status, screen_lines, summary, takes_line, type_cherry_line, Answer,
        Refusal, Tab, Tabs, Words, PARENT, REFERENCE_DATE,
    },
    connection,
    daemon::{log, Host},
};
use cherry_protocol::{AgentTemplate, ServerMessage, SessionState};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
    sync::{atomic::AtomicBool, atomic::Ordering, Arc, Condvar, Mutex, MutexGuard, OnceLock},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const TASK_PREFIX: &str = "task-h";
pub const RUN_PREFIX: &str = "run-h";
const STATE_FILE: &str = "agent-tasks.json";
const SAMPLE: Duration = Duration::from_millis(500);
const READY_WAIT: Duration = Duration::from_secs(30);
const KICKOFF_RETRY: Duration = Duration::from_secs(20);
const MAX_KICKOFFS: u32 = 3;
const NUDGE_SETTLE: Duration = Duration::from_secs(10);
const REPORT_INTERVAL: Duration = Duration::from_secs(2);
const PROGRESS_INTERVAL: Duration = Duration::from_secs(5);
const WAKE_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BRIEF_BYTES: usize = 256 * 1024;
const MAX_RESULT_BYTES: usize = 256 * 1024;
const WAIT_CAP: u64 = 50_000;
const NUDGE: &str = "Please run cherry task report with your result.";

const OPEN: [&str; 4] = ["queued", "working", "needs_input", "awaiting_approval"];

fn now_reference() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or_default()
        - REFERENCE_DATE
}

fn short_id(prefix: &str) -> String {
    format!(
        "{prefix}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..11]
    )
}

/// Clips to `chars` characters.
fn clip(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Task {
    task_id: String,
    run_id: String,
    owner: String,
    worker_session: String,
    worker_tab: String,
    label: String,
    #[serde(default)]
    phase: Option<String>,
    brief: String,
    #[serde(default)]
    result_schema: Option<Value>,
    #[serde(default)]
    allow_subagents: bool,
    #[serde(default)]
    codex: bool,
    state: String,
    created_at: f64,
    #[serde(default)]
    started_at: Option<f64>,
    #[serde(default)]
    settled_at: Option<f64>,
    #[serde(default)]
    progress: Option<String>,
    #[serde(default)]
    progress_at: Option<f64>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    result_version: u64,
    #[serde(default)]
    nudged: bool,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    fetched: bool,
    #[serde(default)]
    kickoffs: u32,
    #[serde(default)]
    settled_seq: u64,
    #[serde(default)]
    attention_seq: u64,
    #[serde(skip)]
    runtime: Runtime,
}

/// What a task's sampler remembers between looks (not saved).
#[derive(Debug, Clone, Default)]
struct Runtime {
    kicked_off_at: Option<Instant>,
    nudged_at: Option<Instant>,
    saw_working: bool,
    last_report: Option<Instant>,
    last_progress: Option<Instant>,
}

impl Task {
    fn is_open(&self) -> bool {
        OPEN.contains(&self.state.as_str())
    }

    fn info(&self) -> Value {
        let mut info = Map::new();
        info.insert("task_id".into(), json!(self.task_id));
        info.insert("run_id".into(), json!(self.run_id));
        info.insert("process_id".into(), json!(self.worker_tab));
        info.insert("label".into(), json!(self.label));
        if let Some(phase) = &self.phase {
            info.insert("phase".into(), json!(phase));
        }
        info.insert("state".into(), json!(self.state));
        info.insert("created_at".into(), json!(self.created_at));
        for (key, value) in [
            ("started_at", self.started_at),
            ("settled_at", self.settled_at),
            ("progress_at", self.progress_at),
        ] {
            if let Some(value) = value {
                info.insert(key.into(), json!(value));
            }
        }
        if let Some(progress) = &self.progress {
            info.insert("progress".into(), json!(progress));
        }
        if let Some(result) = &self.result {
            info.insert("result_status".into(), result["status"].clone());
            if let Some(summary) = result.get("summary") {
                info.insert("result_summary".into(), summary.clone());
            }
            info.insert("result_version".into(), json!(self.result_version));
        }
        info.insert("nudged".into(), json!(self.nudged));
        if let Some(reason) = &self.reason {
            info.insert("reason".into(), json!(reason));
        }
        Value::Object(info)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Run {
    run_id: String,
    owner: String,
    #[serde(default)]
    owner_session: Option<String>,
    #[serde(default)]
    owner_tab: Option<String>,
    created_at: f64,
    #[serde(default)]
    implicit: bool,
    #[serde(default)]
    wake: bool,
    #[serde(default)]
    settle_woken: bool,
    #[serde(default)]
    approval_woken_seq: u64,
    #[serde(skip)]
    last_wake: Option<Instant>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    runs: BTreeMap<String, Run>,
    #[serde(default)]
    tasks: BTreeMap<String, Task>,
    #[serde(default)]
    events: Vec<Value>,
    #[serde(default)]
    next_seq: u64,
}

impl Store {
    fn run_info(&self, run: &Run) -> Value {
        let mut counts: BTreeMap<&str, u64> = [
            "total",
            "queued",
            "working",
            "needs_input",
            "awaiting_approval",
            "reported",
            "no_report",
            "failed",
            "cancelled",
        ]
        .into_iter()
        .map(|key| (key, 0))
        .collect();
        let mut settled = true;
        for task in self.tasks.values().filter(|task| task.run_id == run.run_id) {
            *counts.get_mut("total").unwrap() += 1;
            if let Some(count) = counts.get_mut(task.state.as_str()) {
                *count += 1;
            }
            settled &= !task.is_open();
        }
        let mut info = Map::new();
        info.insert("run_id".into(), json!(run.run_id));
        if let Some(tab) = &run.owner_tab {
            info.insert("owner_process_id".into(), json!(tab));
        }
        info.insert("created_at".into(), json!(run.created_at));
        info.insert("counts".into(), json!(counts));
        info.insert("settled".into(), json!(settled));
        info.insert("wake".into(), json!(run.wake));
        Value::Object(info)
    }

    fn run_settled(&self, run_id: &str) -> bool {
        self.tasks
            .values()
            .filter(|task| task.run_id == run_id)
            .all(|task| !task.is_open())
    }

    /// Records an event, one per task and kind (a newer one replaces it).
    fn event(&mut self, task_id: &str, kind: &str, text: Option<String>) -> u64 {
        self.next_seq += 1;
        let seq = self.next_seq;
        let Some(task) = self.tasks.get(task_id) else {
            return seq;
        };
        let mut event = Map::new();
        event.insert("seq".into(), json!(seq));
        event.insert("task_id".into(), json!(task.task_id));
        event.insert("run_id".into(), json!(task.run_id));
        event.insert("process_id".into(), json!(task.worker_tab));
        event.insert("kind".into(), json!(kind));
        event.insert("state".into(), json!(task.state));
        event.insert("label".into(), json!(task.label));
        if let Some(phase) = &task.phase {
            event.insert("phase".into(), json!(phase));
        }
        event.insert("at".into(), json!(now_reference()));
        if let Some(text) = text {
            event.insert("text".into(), json!(clip(&text, 120)));
        }
        if kind == "reported" {
            event.insert("version".into(), json!(task.result_version));
        }
        self.events
            .retain(|old| !(old["task_id"] == task_id && old["kind"] == kind));
        self.events.push(Value::Object(event));
        if self.events.len() > 4000 {
            self.events.remove(0);
        }
        seq
    }

    /// Moves a task to `state`, recording `kind` (and settling it when the
    /// kind does).
    fn transition(&mut self, task_id: &str, state: &str, kind: &str, text: Option<String>) {
        let Some(task) = self.tasks.get_mut(task_id) else {
            return;
        };
        task.state = state.to_string();
        let settles = ["reported", "failed", "no_report", "cancelled"].contains(&kind);
        if settles {
            task.settled_at = Some(now_reference());
        }
        if state == "working" && task.started_at.is_none() {
            task.started_at = Some(now_reference());
        }
        let seq = self.event(task_id, kind, text);
        let task = self.tasks.get_mut(task_id).unwrap();
        if settles {
            task.settled_seq = seq;
        }
        if state == "needs_input" || state == "awaiting_approval" {
            task.attention_seq = seq;
        }
    }
}

struct Tasks {
    store: Mutex<Option<Store>>,
    path: Mutex<Option<PathBuf>>,
    changed: Condvar,
    sampling: AtomicBool,
}

fn tasks() -> &'static Tasks {
    static TASKS: OnceLock<Tasks> = OnceLock::new();
    TASKS.get_or_init(|| Tasks {
        store: Mutex::new(None),
        path: Mutex::new(None),
        changed: Condvar::new(),
        sampling: AtomicBool::new(false),
    })
}

/// The store, read from the state directory the first time.
fn store(host: &Host) -> MutexGuard<'static, Option<Store>> {
    let mut store = tasks().store.lock().unwrap_or_else(|e| e.into_inner());
    if store.is_none() {
        let path = host.state.join(STATE_FILE);
        let loaded = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Store>(&bytes).ok())
            .unwrap_or_default();
        *tasks().path.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
        *store = Some(loaded);
    }
    store
}

fn save(store: &Store) {
    let Some(path) = tasks()
        .path
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
    else {
        return;
    };
    let Ok(bytes) = serde_json::to_vec(store) else {
        return;
    };
    let temporary = path.with_extension("json.tmp");
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .and_then(|mut file| file.write_all(&bytes).and_then(|()| file.sync_all()))
        .and_then(|()| fs::rename(&temporary, &path));
    if let Err(error) = written {
        log(format_args!("cannot save agent tasks: {error}"));
    }
    tasks().changed.notify_all();
}

/// Starts the sampler for tasks a previous daemon left open.
pub fn restore(host: &Arc<Host>) {
    let open = {
        let guard = store(host);
        guard
            .as_ref()
            .is_some_and(|store| store.tasks.values().any(Task::is_open))
    };
    if open {
        start_sampling(host.clone());
    }
}

/// Whether the host answers this task command itself, even while an app
/// serves the socket: it names a task or run of the host's, or comes from
/// a worker the host spawned, or from an orchestrator with open runs here.
pub fn names_host_state(host: &Host, words: &[String], caller: Option<&str>) -> bool {
    match words {
        [task, sub, rest @ ..] if task == "task" => {
            let named = rest
                .iter()
                .any(|word| word.starts_with(TASK_PREFIX) || word.starts_with(RUN_PREFIX));
            if named {
                return true;
            }
            let Some(caller) = caller else {
                return false;
            };
            let guard = store(host);
            let Some(store) = guard.as_ref() else {
                return false;
            };
            match sub.as_str() {
                "mine" | "report" | "progress" => store
                    .tasks
                    .values()
                    .any(|task| task.worker_session == caller),
                "wait" | "list" => store.runs.values().any(|run| {
                    run.owner_session.as_deref() == Some(caller) && !store.run_settled(&run.run_id)
                }),
                _ => false,
            }
        }
        _ => false,
    }
}

/// The task of the worker running in `session`.
fn task_of_worker(store: &Store, session: Option<&str>) -> Result<String, Refusal> {
    let session = session.ok_or_else(|| {
        Refusal(
            "no_assignment",
            "Cherry could not tell which of its tabs this command runs in, so it has no task for it. Run cherry inside the agent's own Cherry tab.".into(),
        )
    })?;
    store
        .tasks
        .values()
        .filter(|task| task.worker_session == session)
        .max_by(|a, b| a.created_at.total_cmp(&b.created_at))
        .map(|task| task.task_id.clone())
        .ok_or_else(|| {
            Refusal(
                "no_assignment",
                "This tab has no Cherry task: only agents spawned with spawn_agent's task have one."
                    .into(),
            )
        })
}

fn cancelled(task: &Task) -> Refusal {
    Refusal(
        "task_cancelled",
        match &task.reason {
            Some(reason) => format!(
                "Cherry task {} was cancelled: {reason}. Stop working on it; nothing more is recorded for it.",
                task.task_id
            ),
            None => format!(
                "Cherry task {} was cancelled. Stop working on it; nothing more is recorded for it.",
                task.task_id
            ),
        },
    )
}

/// The kickoff line (`kickoffLine`).
fn kickoff_line(task: &Task) -> String {
    let how = if task.codex {
        "as one single-quoted argument, no heredoc or pipe, with any ' in it written \\u0027"
    } else {
        "on standard input, in a heredoc"
    };
    format!(
        "You are Cherry task {}: run cherry task mine for your brief, do it, then report with cherry task report (a JSON object {{\"value\":…,\"status\":\"ok\",\"summary\":\"…\"}} {how}).",
        task.task_id
    )
}

/// The rules a worker gets with its brief (`workerRules`).
fn rules(task: &Task) -> Vec<String> {
    let mut rules = vec![
        if task.allow_subagents {
            "Do the brief in this tab. You may use your own CLI's subagents for parts of it, but not cherry spawn agent with --task: Cherry tasks are one level deep."
        } else {
            "Do the brief in this tab. Don't hand parts of it to other agents: Cherry tasks are one level deep."
        }
        .to_string(),
        "Finish with cherry task report: value (matching result_schema when there is one), status ok or failed, and a summary of at most 400 characters.".into(),
        "If you need your orchestrator's approval or an answer before you go on (a plan to approve, a question), run cherry task progress --awaiting-approval with the whole plan or question (at most 4000 characters, lines kept; - or a heredoc reads it from standard input), then end your turn: the task waits, and the answer comes as a message in this tab.".into(),
        "If you cannot finish otherwise, report status failed with the reason in summary.".into(),
        "For long work you may run cherry task progress with a short message (at most one every few seconds is kept).".into(),
        "If you get more instructions in this tab later, report again: the newest report replaces the earlier one.".into(),
    ];
    rules.push(if task.codex {
        r#"Report as one single-quoted argument: cherry task report '{"value":{"key":"result"},"status":"ok","summary":"one sentence"}' (one valid JSON object, no placeholders such as …; write any ' inside it as ')."#.into()
    } else {
        r#"Report with a heredoc, so the JSON needs no shell quoting: cherry task report <<'EOF', then {"value":{"key":"result"},"status":"ok","summary":"one sentence"}, then EOF (one valid JSON object, no placeholders such as …)."#.into()
    });
    rules
}

/// What a spawn needs from its caller.
pub(crate) struct Spawner<'a> {
    pub owner: &'a str,
    pub session: Option<&'a str>,
    pub socket: &'a str,
    pub templates: &'a [AgentTemplate],
    pub working_directory: Option<&'a str>,
}

/// A project tag's folder on this Mac: a device's key is
/// `device:<uuid>:<path>`.
fn project_folder(tag: &str) -> &str {
    match tag.strip_prefix("device:") {
        Some(rest) => rest.split_once(':').map(|(_, path)| path).unwrap_or(rest),
        None => tag,
    }
}

/// A text argument: the word, or standard input for `-`.
fn text_argument(
    value: Option<&String>,
    standard_input: Option<&str>,
) -> Result<Option<String>, Refusal> {
    match value.map(String::as_str) {
        None => Ok(None),
        Some("-") => standard_input
            .map(|text| Some(text.to_string()))
            .ok_or(Refusal("needs_standard_input", String::new())),
        Some(text) => Ok(Some(text.to_string())),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    host: &Arc<Host>,
    spawner: &Spawner,
    tabs: &Tabs,
    name: Option<&String>,
    words: &Words,
    standard_input: Option<&str>,
) -> Answer {
    let name = name.ok_or_else(|| {
        Refusal(
            "missing_argument",
            "Name the agent: cherry spawn agent NAME.".into(),
        )
    })?;
    let template = spawner
        .templates
        .iter()
        .find(|template| template.name.trim().to_lowercase() == name.trim().to_lowercase())
        .ok_or_else(|| {
            Refusal(
                "agent_not_found",
                format!("No Cherry agent is configured with name {name}."),
            )
        })?;
    let brief = text_argument(words.flags.get("task"), standard_input)?;
    let message = text_argument(words.flags.get("message"), standard_input)?;
    if brief.is_some() && message.is_some() {
        return Err(Refusal(
            "invalid_argument",
            "Pass either task or message, not both.".into(),
        ));
    }
    let schema = match words.flags.get("schema") {
        None => None,
        Some(source) => {
            let text = if source == "-" {
                standard_input
                    .map(str::to_string)
                    .ok_or(Refusal("needs_standard_input", String::new()))?
            } else if source.trim_start().starts_with('{') {
                source.clone()
            } else {
                let path = match spawner.working_directory {
                    Some(directory) if !source.starts_with('/') => {
                        PathBuf::from(directory).join(source)
                    }
                    _ => PathBuf::from(source),
                };
                fs::read_to_string(&path).map_err(|error| {
                    Refusal(
                        "invalid_result_schema",
                        format!("Cannot read {}: {error}", path.display()),
                    )
                })?
            };
            let schema: Value = serde_json::from_str(&text).map_err(|error| {
                Refusal(
                    "invalid_result_schema",
                    format!("The result schema is not JSON: {error}"),
                )
            })?;
            if !schema.is_object() {
                return Err(Refusal(
                    "invalid_result_schema",
                    "The result schema must be a JSON object.".into(),
                ));
            }
            Some(schema)
        }
    };
    let task_flags = ["label", "phase", "run", "schema", "allow-subagents"];
    if brief.is_none()
        && task_flags
            .iter()
            .any(|flag| words.flags.contains_key(*flag))
    {
        return Err(Refusal(
            "invalid_process_request",
            "label, phase, run, schema and allow-subagents go with a task.".into(),
        ));
    }
    if let Some(brief) = &brief {
        if brief.trim().is_empty() || brief.len() > MAX_BRIEF_BYTES {
            return Err(Refusal(
                "invalid_process_request",
                "A task is 1 character to 256 KiB.".into(),
            ));
        }
    }
    let own = tabs.own.as_ref();
    if brief.is_some() {
        let guard = store(host);
        if let (Some(store), Some(caller)) = (guard.as_ref(), spawner.session) {
            if store
                .tasks
                .values()
                .any(|task| task.worker_session == caller && task.is_open())
            {
                return Err(Refusal(
                    "nested_task",
                    "A worker of a Cherry task cannot give tasks of its own: tasks are one level deep."
                        .into(),
                ));
            }
        }
    }

    // The worker's tab.
    let tab_id = uuid::Uuid::new_v4().hyphenated().to_string().to_uppercase();
    let placeholder = &template.placeholder;
    let fill = |text: &String| {
        if placeholder.is_empty() {
            text.clone()
        } else {
            text.replace(placeholder, &tab_id)
                .replace(&placeholder.to_lowercase(), &tab_id.to_lowercase())
        }
    };
    let command: Vec<String> = template.command.iter().map(fill).collect();
    let mut env: BTreeMap<String, String> = template
        .env
        .iter()
        .map(|(key, value)| (key.clone(), fill(value)))
        .collect();
    env.remove("CHERRY_MCP_TOKEN");
    env.insert("CHERRY_PROCESS_ID".into(), tab_id.clone());
    env.insert("CHERRY_AGENT_ID".into(), tab_id.clone());
    env.insert("CHERRY_CONTROL_SOCKET".into(), spawner.socket.to_string());
    let project = own.and_then(|tab| tab.info.tags.get("cherry.project").cloned());
    if let Some(project) = &project {
        env.insert(
            "CHERRY_PROJECT_ROOT".into(),
            project_folder(project).to_string(),
        );
    }
    let cwd = words
        .flags
        .get("working-directory")
        .map(|directory| match spawner.working_directory {
            Some(base) if !directory.starts_with('/') && !directory.starts_with('~') => {
                PathBuf::from(base).join(directory).display().to_string()
            }
            _ => directory.clone(),
        })
        .or_else(|| {
            project
                .as_deref()
                .map(|tag| project_folder(tag).to_string())
        })
        .or_else(|| own.map(|tab| tab.info.cwd.clone()))
        .unwrap_or_else(|| "~".into());
    let label = words
        .flags
        .get("label")
        .or_else(|| words.flags.get("title"))
        .cloned()
        .or_else(|| {
            brief.as_ref().map(|brief| {
                clip(
                    &brief
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .take(6)
                        .collect::<Vec<_>>()
                        .join(" "),
                    40,
                )
            })
        })
        .map(|label| clip(&label, 80));
    let mut tags = BTreeMap::from([
        ("cherry.tab".to_string(), tab_id.clone()),
        ("cherry.kind".to_string(), "agent".to_string()),
        ("cherry.agent".to_string(), template.name.clone()),
        (
            "cherry.launch".to_string(),
            uuid::Uuid::new_v4().hyphenated().to_string(),
        ),
        ("cherry.spawned-by".to_string(), "host".to_string()),
    ]);
    if let Some(project) = &project {
        tags.insert("cherry.project".into(), project.clone());
    }
    if let Some(own) = own {
        tags.insert(PARENT.into(), own.id.clone());
        if let Some(window) = own.info.tags.get("cherry.window") {
            tags.insert("cherry.window".into(), window.clone());
        }
    }
    let (cols, rows) = own
        .map(|tab| (tab.info.cols, tab.info.rows))
        .unwrap_or((120, 32));
    let created = connection::create(
        host,
        uuid::Uuid::new_v4().to_string(),
        label.clone().unwrap_or_else(|| template.name.clone()),
        cwd,
        command,
        env,
        cols,
        rows,
        Some(spawner.owner.to_string()),
        tags,
        None,
        None,
    )
    .map_err(|error| Refusal("spawn_failed", format!("{error:#}")))?;
    let ServerMessage::Created { session: info } = created else {
        return Err(Refusal(
            "spawn_failed",
            "The host did not start the agent.".into(),
        ));
    };
    let session = host
        .registry()
        .sessions
        .get(&info.id)
        .cloned()
        .ok_or_else(|| Refusal("spawn_failed", "The agent's session went at once.".into()))?;
    let worker = Tab {
        id: tab_id.clone(),
        info: info.clone(),
        session,
    };
    let mut result = Map::new();
    result.insert("sent_bytes".into(), json!(0));
    let codex = template.name.to_lowercase().contains("codex")
        || template.command.iter().any(|word| word.contains("codex"));
    if let Some(brief) = brief {
        let mut guard = store(host);
        let store = guard.as_mut().unwrap();
        let run_id = match words.flags.get("run") {
            Some(run) => {
                let known = store.runs.get(run).filter(|known| {
                    known.owner == spawner.owner
                        && known.owner_session.as_deref() == spawner.session
                });
                known.map(|run| run.run_id.clone()).ok_or_else(|| {
                    Refusal("unknown_run", format!("No Cherry run {run} of yours."))
                })?
            }
            None => store
                .runs
                .values()
                .filter(|run| {
                    run.implicit
                        && run.owner == spawner.owner
                        && run.owner_session.as_deref() == spawner.session
                })
                .filter(|run| !store.run_settled(&run.run_id))
                .max_by(|a, b| a.created_at.total_cmp(&b.created_at))
                .map(|run| run.run_id.clone())
                .unwrap_or_else(|| {
                    let run = Run {
                        run_id: short_id(RUN_PREFIX),
                        owner: spawner.owner.to_string(),
                        owner_session: spawner.session.map(str::to_string),
                        owner_tab: own.map(|tab| tab.id.clone()),
                        created_at: now_reference(),
                        implicit: true,
                        wake: own.is_some_and(Tab::is_agent),
                        settle_woken: false,
                        approval_woken_seq: 0,
                        last_wake: None,
                    };
                    let id = run.run_id.clone();
                    store.runs.insert(id.clone(), run);
                    id
                }),
        };
        let task = Task {
            task_id: short_id(TASK_PREFIX),
            run_id: run_id.clone(),
            owner: spawner.owner.to_string(),
            worker_session: info.id.clone(),
            worker_tab: tab_id.clone(),
            label: label.clone().unwrap_or_else(|| template.name.clone()),
            phase: words.flags.get("phase").map(|phase| clip(phase, 60)),
            brief,
            result_schema: schema,
            allow_subagents: words.switch(&["allow-subagents"], false),
            codex,
            state: "queued".into(),
            created_at: now_reference(),
            started_at: None,
            settled_at: None,
            progress: None,
            progress_at: None,
            result: None,
            result_version: 0,
            nudged: false,
            reason: None,
            fetched: false,
            kickoffs: 0,
            settled_seq: 0,
            attention_seq: 0,
            runtime: Runtime::default(),
        };
        let task_id = task.task_id.clone();
        result.insert("task".into(), task.info());
        store.tasks.insert(task_id.clone(), task);
        store.event(&task_id, "queued", None);
        result.insert("task_id".into(), json!(task_id));
        result.insert("run_id".into(), json!(run_id));
        save(store);
        drop(guard);
        {
            let host = host.clone();
            let worker = worker.clone();
            thread::Builder::new()
                .name("cherry-kickoff".into())
                .spawn(move || kick_off(&host, &worker, &task_id))
                .ok();
        }
        start_sampling(host.clone());
    } else if let Some(message) = message {
        let worker = worker.clone();
        thread::Builder::new()
            .name("cherry-first-message".into())
            .spawn(move || {
                wait_until_ready(&worker);
                let _ = type_cherry_line(&worker, &message);
            })
            .ok();
    }
    let mut process = summary(&worker, None);
    if let (Some(object), Some(own)) = (process.as_object_mut(), own) {
        object.insert("parent_agent_id".into(), json!(own.id));
    }
    result.insert("process".into(), process);
    Ok(Value::Object(result))
}

/// Waits until a just-started agent can take a line: it reports idle, or
/// (reporting nothing) printed something and went still for 1.5 s; at
/// most 30 s.
fn wait_until_ready(worker: &Tab) {
    let mut worker = worker.clone();
    let started = Instant::now();
    let first = worker.output();
    let mut seen = first;
    let mut still = Instant::now();
    while started.elapsed() < READY_WAIT {
        thread::sleep(Duration::from_millis(100));
        worker.refresh();
        if worker.info.state != SessionState::Running {
            return;
        }
        if root_status(&worker.info).is_some() {
            if activity(&worker.info) == "idle" {
                return;
            }
            continue;
        }
        let output = worker.output();
        if output != seen {
            seen = output;
            still = Instant::now();
        }
        if output > first && still.elapsed() >= Duration::from_millis(1500) {
            return;
        }
    }
}

/// Types a task's kickoff into its worker once it is ready.
fn kick_off(host: &Arc<Host>, worker: &Tab, task_id: &str) {
    wait_until_ready(worker);
    let line = {
        let mut guard = store(host);
        let Some(task) = guard
            .as_mut()
            .and_then(|store| store.tasks.get_mut(task_id))
        else {
            return;
        };
        if !task.is_open() {
            return;
        }
        task.kickoffs += 1;
        task.runtime.kicked_off_at = Some(Instant::now());
        kickoff_line(task)
    };
    if let Err(Refusal(code, message)) = type_cherry_line(worker, &line) {
        log(format_args!(
            "kickoff of {task_id} not typed: {code}: {message}"
        ));
    }
    if let Some(store) = store(host).as_ref() {
        save(store);
    }
}

fn start_sampling(host: Arc<Host>) {
    if tasks().sampling.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = thread::Builder::new()
        .name("cherry-tasks".into())
        .spawn(move || sample(&host));
    if spawned.is_err() {
        tasks().sampling.store(false, Ordering::SeqCst);
    }
}

/// The owner's tabs now, by session.
fn live(host: &Host) -> HashMap<String, Tab> {
    let sessions: Vec<_> = host.registry().sessions.values().cloned().collect();
    sessions
        .into_iter()
        .filter_map(|session| {
            let info = session.snapshot_info();
            let id = info.tags.get("cherry.tab")?.to_uppercase();
            Some((info.id.clone(), Tab { id, info, session }))
        })
        .collect()
}

/// What the sampler will type, outside the store's lock.
enum Line {
    Kickoff(Tab, String),
    Nudge(Tab),
    Wake(Tab, String),
}

/// Every 500 ms while a task is open or a run's wake is due: follows each
/// worker (`sampleTasks`) and wakes owners whose runs settled.
fn sample(host: &Arc<Host>) {
    loop {
        thread::sleep(SAMPLE);
        if host.stopping.load(Ordering::SeqCst) {
            tasks().sampling.store(false, Ordering::SeqCst);
            return;
        }
        let tabs = live(host);
        let mut lines = Vec::new();
        {
            let mut guard = store(host);
            let Some(store) = guard.as_mut() else {
                continue;
            };
            let mut changed = false;
            let open: Vec<String> = store
                .tasks
                .values()
                .filter(|task| task.is_open())
                .map(|task| task.task_id.clone())
                .collect();
            for task_id in &open {
                changed |= follow(store, task_id, &tabs, &mut lines);
            }
            let runs: Vec<String> = store.runs.keys().cloned().collect();
            let mut waking = false;
            for run_id in runs {
                waking |= wake_owner(store, &run_id, &tabs, &mut lines);
            }
            if changed {
                save(store);
            }
            if open.is_empty() && !waking && lines.is_empty() {
                tasks().sampling.store(false, Ordering::SeqCst);
                return;
            }
        }
        for line in lines {
            let (tab, text) = match line {
                Line::Kickoff(tab, text) | Line::Wake(tab, text) => (tab, text),
                Line::Nudge(tab) => (tab, NUDGE.to_string()),
            };
            if let Err(Refusal(code, message)) = type_cherry_line(&tab, &text) {
                log(format_args!(
                    "line for {} not typed: {code}: {message}",
                    tab.id
                ));
            }
        }
    }
}

/// One open task's worker: whether the task changed.
fn follow(
    store: &mut Store,
    task_id: &str,
    tabs: &HashMap<String, Tab>,
    lines: &mut Vec<Line>,
) -> bool {
    let task = store.tasks[task_id].clone();
    let Some(worker) = tabs.get(&task.worker_session) else {
        store.tasks.get_mut(task_id).unwrap().reason =
            Some("its tab was closed before it reported".into());
        store.transition(
            task_id,
            "cancelled",
            "cancelled",
            Some("Its tab was closed.".into()),
        );
        return true;
    };
    if worker.info.state == SessionState::Exited {
        let reason = match worker.info.exit_code {
            Some(code) => format!("it ended (exit {code}) before it reported"),
            None => "it ended before it reported".into(),
        };
        let tail = screen_tail(worker);
        let task = store.tasks.get_mut(task_id).unwrap();
        task.reason = Some(reason.clone());
        task.result = Some(
            json!({"value": tail, "status": "failed", "summary": reason, "version": task.result_version, "source": "screen_tail"}),
        );
        store.transition(task_id, "failed", "failed", Some(reason));
        return true;
    }
    let state = activity(&worker.info);
    if state == "working" {
        store.tasks.get_mut(task_id).unwrap().runtime.saw_working = true;
    }
    match (task.state.as_str(), state) {
        ("awaiting_approval", _) => return false,
        (_, "permission") | (_, "needs_input") if task.state != "needs_input" => {
            let text = if state == "permission" {
                "It waits for a permission answer."
            } else {
                "It asks the user a question."
            };
            store.transition(task_id, "needs_input", "needs_input", Some(text.into()));
            return true;
        }
        ("needs_input", "working") | ("needs_input", "idle") => {
            store.transition(task_id, "working", "resumed", None);
            return true;
        }
        _ => {}
    }
    // The turn ended without a report.
    let idle = takes_line(worker);
    let task = store.tasks.get_mut(task_id).unwrap();
    let kicked = task.runtime.kicked_off_at;
    if !idle || kicked.is_none_or(|at| at.elapsed() < KICKOFF_RETRY / 2) {
        return false;
    }
    if !task.fetched {
        if kicked.is_some_and(|at| at.elapsed() >= KICKOFF_RETRY) {
            if task.kickoffs >= MAX_KICKOFFS {
                task.reason = Some("it never fetched its task".into());
                store.transition(
                    task_id,
                    "failed",
                    "failed",
                    Some("It never fetched its task.".into()),
                );
                return true;
            }
            task.kickoffs += 1;
            task.runtime.kicked_off_at = Some(Instant::now());
            let line = kickoff_line(task);
            store.event(task_id, "kickoff_retry", None);
            lines.push(Line::Kickoff(worker.clone(), line));
            return true;
        }
        return false;
    }
    if task.result.is_some() {
        return false;
    }
    if !task.nudged {
        task.nudged = true;
        task.runtime.nudged_at = Some(Instant::now());
        store.event(task_id, "nudged", None);
        lines.push(Line::Nudge(worker.clone()));
        return true;
    }
    if task
        .runtime
        .nudged_at
        .is_none_or(|at| at.elapsed() >= NUDGE_SETTLE)
    {
        let tail = screen_tail(worker);
        task.result = Some(
            json!({"value": tail, "status": "no_report", "version": task.result_version, "source": "screen_tail"}),
        );
        store.transition(
            task_id,
            "no_report",
            "no_report",
            Some("It ended its turn without a report.".into()),
        );
        return true;
    }
    false
}

/// The last 40 lines of a worker's screen, as one string.
fn screen_tail(worker: &Tab) -> String {
    screen_lines(worker)
        .map(|(lines, _)| {
            let start = lines.len().saturating_sub(40);
            clip(&lines[start..].join("\n"), 4000)
        })
        .unwrap_or_default()
}

/// Types a run's settle or approval line into its owner when it can take
/// one; whether the run still has one to type.
fn wake_owner(
    store: &mut Store,
    run_id: &str,
    tabs: &HashMap<String, Tab>,
    lines: &mut Vec<Line>,
) -> bool {
    let run = store.runs[run_id].clone();
    if !run.wake {
        return false;
    }
    let Some(owner) = run
        .owner_session
        .as_ref()
        .and_then(|session| tabs.get(session))
    else {
        return false;
    };
    let in_run: Vec<&Task> = store
        .tasks
        .values()
        .filter(|task| task.run_id == run_id)
        .collect();
    let approvals: Vec<&&Task> = in_run
        .iter()
        .filter(|task| {
            task.state == "awaiting_approval" && task.attention_seq > run.approval_woken_seq
        })
        .collect();
    let settled = !in_run.is_empty() && in_run.iter().all(|task| !task.is_open());
    let due = (settled && !run.settle_woken) || !approvals.is_empty();
    if !due {
        return false;
    }
    if run.last_wake.is_some_and(|at| at.elapsed() < WAKE_INTERVAL) || !takes_line(owner) {
        return true;
    }
    let line = if !approvals.is_empty() {
        let newest = approvals
            .iter()
            .map(|task| task.attention_seq)
            .max()
            .unwrap_or(0);
        let count = approvals.len();
        let text = format!(
            "[cherry] Run {run_id}: {count} {} your approval. Run cherry task wait {run_id} to read the questions, and answer each worker with cherry send.",
            if count == 1 { "task awaits" } else { "tasks await" }
        );
        store.runs.get_mut(run_id).unwrap().approval_woken_seq = newest;
        text
    } else {
        let mut parts = Vec::new();
        for (state, name) in [
            ("reported", "reported"),
            ("failed", "failed"),
            ("no_report", "no report"),
            ("cancelled", "cancelled"),
        ] {
            let count = in_run.iter().filter(|task| task.state == state).count();
            if count > 0 {
                parts.push(format!("{count} {name}"));
            }
        }
        let total = in_run.len();
        store.runs.get_mut(run_id).unwrap().settle_woken = true;
        format!(
            "[cherry] Run {run_id}: {total} {} settled ({}). Run cherry task wait {run_id} to read them, and cherry task get for each result.",
            if total == 1 { "task" } else { "tasks" },
            parts.join(", ")
        )
    };
    store.runs.get_mut(run_id).unwrap().last_wake = Some(Instant::now());
    save(store);
    lines.push(Line::Wake(owner.clone(), line));
    false
}

/// `cherry task …`.
pub(crate) fn run(
    host: &Arc<Host>,
    owner: &str,
    caller: Option<&str>,
    positionals: &[String],
    words: &Words,
    standard_input: Option<&str>,
) -> Answer {
    let Some((sub, rest)) = positionals.split_first() else {
        return Err(Refusal(
            "usage",
            "usage: cherry task mine|report|progress|get|list|wait|cancel\n".into(),
        ));
    };
    if sub == "wait" {
        return wait(host, owner, caller, rest, words);
    }
    let mut guard = store(host);
    let store = guard.as_mut().unwrap();
    let answer = match sub.as_str() {
        "mine" => {
            let task_id = task_of_worker(store, caller)?;
            let task = store.tasks.get_mut(&task_id).unwrap();
            if task.state == "cancelled" {
                return Err(cancelled(task));
            }
            task.fetched = true;
            let first = task.state == "queued";
            let mut result = Map::new();
            result.insert("task_id".into(), json!(task.task_id));
            result.insert("run_id".into(), json!(task.run_id));
            result.insert("label".into(), json!(task.label));
            if let Some(phase) = &task.phase {
                result.insert("phase".into(), json!(phase));
            }
            result.insert("brief".into(), json!(task.brief));
            if let Some(schema) = &task.result_schema {
                result.insert("result_schema".into(), schema.clone());
            }
            result.insert("rules".into(), json!(rules(task)));
            result.insert("result_version".into(), json!(task.result_version));
            if first {
                store.transition(&task_id, "working", "started", None);
            }
            result.insert("state".into(), json!(store.tasks[&task_id].state));
            Value::Object(result)
        }
        "report" => {
            let task_id = task_of_worker(store, caller)?;
            let task = store.tasks.get_mut(&task_id).unwrap();
            if task.state == "cancelled" {
                return Err(cancelled(task));
            }
            if task
                .runtime
                .last_report
                .is_some_and(|at| at.elapsed() < REPORT_INTERVAL)
            {
                return Err(Refusal(
                    "rate_limited",
                    "Report again in a moment: one report every 2 seconds is kept.".into(),
                ));
            }
            let text = match rest.first().map(String::as_str) {
                Some("-") | None => standard_input
                    .map(str::to_string)
                    .ok_or(Refusal("needs_standard_input", String::new()))?,
                Some(text) => text.to_string(),
            };
            if text.len() > MAX_RESULT_BYTES {
                return Err(Refusal(
                    "result_too_large",
                    "A result is at most 256 KiB.".into(),
                ));
            }
            let parsed: Value = serde_json::from_str(text.trim()).map_err(|_| {
                Refusal(
                    "usage",
                    "The report is not JSON: pass one JSON object, {\"value\":…,\"status\":\"ok\",\"summary\":\"…\"}.\n".into(),
                )
            })?;
            let mut status = words.flags.get("status").cloned();
            let mut summary = words.flags.get("summary").cloned();
            let value = match parsed.as_object() {
                Some(object)
                    if object.contains_key("value")
                        && object
                            .keys()
                            .all(|key| ["value", "status", "summary"].contains(&key.as_str())) =>
                {
                    status = status.or_else(|| object.get("status").and_then(Value::as_str).map(str::to_string));
                    summary = summary.or_else(|| object.get("summary").and_then(Value::as_str).map(str::to_string));
                    object["value"].clone()
                }
                _ => parsed,
            };
            let status = status.unwrap_or_else(|| "ok".into());
            if status != "ok" && status != "failed" {
                return Err(Refusal(
                    "invalid_argument",
                    format!("status is ok or failed, not {status}."),
                ));
            }
            if status == "ok" {
                if let Some(schema) = &task.result_schema {
                    let mut problems = Vec::new();
                    check_schema(&value, schema, "value", &mut problems);
                    if !problems.is_empty() {
                        problems.truncate(20);
                        return Err(Refusal(
                            "schema_mismatch",
                            format!(
                                "The result does not match its schema; nothing was recorded. {}",
                                problems.join("; ")
                            ),
                        ));
                    }
                }
            }
            let truncated = summary.as_ref().is_some_and(|summary| summary.chars().count() > 400);
            let summary = summary.map(|summary| clip(&summary, 400));
            task.result_version += 1;
            task.runtime.last_report = Some(Instant::now());
            let mut result = Map::new();
            result.insert("value".into(), value);
            result.insert("status".into(), json!(status));
            if let Some(summary) = &summary {
                result.insert("summary".into(), json!(summary));
            }
            result.insert("version".into(), json!(task.result_version));
            result.insert("reported_at".into(), json!(now_reference()));
            result.insert("source".into(), json!("report_result"));
            task.result = Some(Value::Object(result));
            let version = task.result_version;
            let run_id = task.run_id.clone();
            let state = if status == "ok" { "reported" } else { "failed" };
            store.transition(&task_id, state, state, summary);
            json!({"task_id": task_id, "run_id": run_id, "version": version, "state": state, "summary_truncated": truncated})
        }
        "progress" => {
            let task_id = task_of_worker(store, caller)?;
            let message = match rest.first().map(String::as_str) {
                Some("-") | None => standard_input
                    .map(str::to_string)
                    .ok_or(Refusal("needs_standard_input", String::new()))?,
                Some(_) => rest.join(" "),
            };
            let message = message.trim().to_string();
            if message.is_empty() {
                return Err(Refusal("invalid_argument", "message is empty.".into()));
            }
            let task = store.tasks.get_mut(&task_id).unwrap();
            if task.state == "cancelled" {
                return Err(cancelled(task));
            }
            if words.switch(&["awaiting-approval"], false) && task.is_open() {
                task.progress = Some(clip(&message, 200));
                task.progress_at = Some(now_reference());
                store.transition(&task_id, "awaiting_approval", "awaiting_approval", Some(clip(&message, 4000)));
                json!({"task_id": task_id, "recorded": true, "state": "awaiting_approval"})
            } else {
                if let Some(at) = task.runtime.last_progress {
                    if at.elapsed() < PROGRESS_INTERVAL {
                        let wait = (PROGRESS_INTERVAL - at.elapsed()).as_millis() as u64;
                        return Ok(json!({"task_id": task_id, "recorded": false, "retry_after_milliseconds": wait, "state": task.state}));
                    }
                }
                let line = clip(&message.split_whitespace().collect::<Vec<_>>().join(" "), 200);
                task.runtime.last_progress = Some(Instant::now());
                task.progress = Some(line.clone());
                task.progress_at = Some(now_reference());
                match task.state.as_str() {
                    "queued" => store.transition(&task_id, "working", "started", None),
                    "awaiting_approval" => store.transition(
                        &task_id,
                        "working",
                        "resumed",
                        Some("It went on without an answer.".into()),
                    ),
                    _ => {}
                }
                let state = store.tasks[&task_id].state.clone();
                store.event(&task_id, "progress", Some(line));
                json!({"task_id": task_id, "recorded": true, "state": state})
            }
        }
        "get" => {
            let id = rest
                .first()
                .ok_or_else(|| Refusal("missing_argument", "Name the task.".into()))?;
            let task = store
                .tasks
                .get(id)
                .filter(|task| task.owner == owner)
                .ok_or_else(|| Refusal("unknown_task", format!("No Cherry task {id}.")))?;
            let mut result = Map::new();
            result.insert("task".into(), task.info());
            result.insert("brief".into(), json!(task.brief));
            if let Some(schema) = &task.result_schema {
                result.insert("result_schema".into(), schema.clone());
            }
            if let Some(value) = &task.result {
                result.insert("result".into(), value.clone());
            }
            Value::Object(result)
        }
        "list" => {
            let runs = selected_runs(store, owner, caller, words.flags.get("run").or(rest.first()))?;
            let state = words.flags.get("state");
            let tasks: Vec<Value> = store
                .tasks
                .values()
                .filter(|task| runs.contains(&task.run_id))
                .filter(|task| state.is_none_or(|state| &task.state == state))
                .map(Task::info)
                .collect();
            let runs: Vec<Value> = runs.iter().map(|id| store.run_info(&store.runs[id])).collect();
            json!({"runs": runs, "tasks": tasks})
        }
        "cancel" => {
            let mut chosen: Vec<String> = rest.iter().filter(|id| store.tasks.contains_key(*id)).cloned().collect();
            if let Some(run) = words.flags.get("run") {
                chosen.extend(store.tasks.values().filter(|task| &task.run_id == run).map(|task| task.task_id.clone()));
            }
            if chosen.is_empty() {
                return Err(Refusal("missing_argument", "Name the tasks, or --run.".into()));
            }
            let close = words.switch(&["close"], false);
            let (mut cancelled, mut closed, mut already) = (Vec::new(), Vec::new(), Vec::new());
            for id in chosen {
                let task = &store.tasks[&id];
                if task.owner != owner {
                    continue;
                }
                let worker = task.worker_session.clone();
                if task.is_open() {
                    store.tasks.get_mut(&id).unwrap().reason = Some("cancelled by the orchestrator".into());
                    store.transition(&id, "cancelled", "cancelled", Some("Cancelled by the orchestrator.".into()));
                    cancelled.push(id.clone());
                } else {
                    already.push(id.clone());
                }
                if close {
                    if let Some(session) = host.registry().sessions.get(&worker).cloned() {
                        session.kill();
                        closed.push(store.tasks[&id].worker_tab.clone());
                    }
                }
            }
            json!({"cancelled": cancelled, "closed": closed, "already_settled": already})
        }
        other => {
            return Err(Refusal(
                "usage",
                format!("Unknown task command {other}.\nusage: cherry task mine|report|progress|get|list|wait|cancel\n"),
            ))
        }
    };
    save(store);
    Ok(answer)
}

/// `cherry task wait`: until a task of the runs settles or asks (`any`), or
/// all settled (`all`).
fn wait(
    host: &Arc<Host>,
    owner: &str,
    caller: Option<&str>,
    rest: &[String],
    words: &Words,
) -> Answer {
    let usage = |outcome: crate::agent_commands::Outcome| Refusal("usage", outcome.standard_error);
    let runs = {
        let guard = store(host);
        selected_runs(
            guard.as_ref().unwrap(),
            owner,
            caller,
            words.flags.get("run").or(rest.first()),
        )?
    };
    let only: Option<Vec<String>> = words
        .flags
        .get("task-ids")
        .map(|ids| ids.split(',').map(|id| id.trim().to_string()).collect());
    let until_all = match words.flags.get("until").map(String::as_str) {
        None | Some("any") => false,
        Some("all") => true,
        Some(other) => {
            return Err(Refusal(
                "invalid_argument",
                format!("until is any or all, not {other}."),
            ))
        }
    };
    let timeout = Duration::from_millis(
        words
            .number(&["timeout", "timeout-ms"])
            .map_err(usage)?
            .unwrap_or(WAIT_CAP)
            .min(WAIT_CAP),
    );
    let max = words
        .number(&["max-events"])
        .map_err(usage)?
        .unwrap_or(100)
        .clamp(1, 500) as usize;
    let mut cursor = words.number(&["cursor"]).map_err(usage)?.unwrap_or(0);
    let mut reset = false;
    if cursor > store(host).as_ref().unwrap().next_seq {
        cursor = 0;
        reset = true;
    }
    let deadline = Instant::now() + timeout;
    loop {
        let mut guard = store(host);
        let store = guard.as_mut().unwrap();
        let chosen: Vec<&Task> = store
            .tasks
            .values()
            .filter(|task| runs.contains(&task.run_id))
            .filter(|task| only.as_ref().is_none_or(|ids| ids.contains(&task.task_id)))
            .collect();
        let pending = chosen.iter().any(|task| task.is_open());
        let news = chosen
            .iter()
            .any(|task| task.settled_seq > cursor || task.attention_seq > cursor);
        let ready = reset || !pending || (!until_all && news);
        if ready || Instant::now() >= deadline {
            let events: Vec<Value> = store
                .events
                .iter()
                .filter(|event| event["seq"].as_u64().unwrap_or(0) > cursor)
                .filter(|event| {
                    runs.iter().any(|run| event["run_id"] == run.as_str())
                        && only
                            .as_ref()
                            .is_none_or(|ids| ids.iter().any(|id| event["task_id"] == id.as_str()))
                })
                .cloned()
                .collect();
            let more = events.len().saturating_sub(max);
            let events: Vec<Value> = events.into_iter().take(max).collect();
            let next = if more == 0 {
                store.next_seq.max(cursor)
            } else {
                events
                    .last()
                    .and_then(|event| event["seq"].as_u64())
                    .unwrap_or(cursor)
            };
            let completed: Vec<Value> = chosen
                .iter()
                .filter(|task| !task.is_open())
                .map(|task| task.info())
                .collect();
            let pending: Vec<Value> = chosen
                .iter()
                .filter(|task| task.is_open())
                .map(|task| task.info())
                .collect();
            let run_infos: Vec<Value> = runs
                .iter()
                .map(|id| store.run_info(&store.runs[id]))
                .collect();
            // The owner read its run's news: no wake line for it.
            for id in &runs {
                let settled = store.run_settled(id);
                let attention = store
                    .tasks
                    .values()
                    .filter(|task| &task.run_id == id)
                    .map(|task| task.attention_seq)
                    .max()
                    .unwrap_or(0);
                if let Some(run) = store.runs.get_mut(id) {
                    if run.owner_session.as_deref() == caller {
                        run.settle_woken |= settled;
                        run.approval_woken_seq = run.approval_woken_seq.max(attention);
                    }
                }
            }
            let mut result = json!({
                "events": events,
                "completed": completed,
                "pending": pending,
                "cursor": next,
                "timed_out": !ready,
                "more_events": more,
                "events_dropped": false,
                "runs": run_infos,
            });
            if reset {
                result["cursor_reset"] = json!(true);
            }
            save(store);
            return Ok(result);
        }
        let wait = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(250));
        let _ = tasks().changed.wait_timeout(guard, wait);
    }
}

/// The runs a `task list`/`wait` reads: the one named, else the caller's
/// open runs, else its latest.
fn selected_runs(
    store: &Store,
    owner: &str,
    caller: Option<&str>,
    named: Option<&String>,
) -> Result<Vec<String>, Refusal> {
    if let Some(run) = named {
        return store
            .runs
            .get(run)
            .filter(|known| known.owner == owner)
            .map(|run| vec![run.run_id.clone()])
            .ok_or_else(|| Refusal("unknown_run", format!("No Cherry run {run}.")));
    }
    let mine: Vec<&Run> = store
        .runs
        .values()
        .filter(|run| run.owner == owner && run.owner_session.as_deref() == caller)
        .collect();
    let open: Vec<String> = mine
        .iter()
        .filter(|run| !store.run_settled(&run.run_id))
        .map(|run| run.run_id.clone())
        .collect();
    if !open.is_empty() {
        return Ok(open);
    }
    mine.iter()
        .max_by(|a, b| a.created_at.total_cmp(&b.created_at))
        .map(|run| vec![run.run_id.clone()])
        .ok_or_else(|| {
            Refusal(
                "missing_argument",
                "This caller has no Cherry runs: name the tasks with run_id or task_ids.".into(),
            )
        })
}

/// A small JSON Schema check: type, required, properties,
/// additionalProperties false, items, enum, minItems.
fn check_schema(value: &Value, schema: &Value, at: &str, problems: &mut Vec<String>) {
    if let Some(types) = schema.get("type") {
        let wanted: Vec<&str> = match types {
            Value::String(name) => vec![name.as_str()],
            Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        let fits = |name: &str| match name {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => true,
        };
        if !wanted.is_empty() && !wanted.iter().any(|name| fits(name)) {
            problems.push(format!("{at} is not {}", wanted.join(" or ")));
            return;
        }
    }
    if let Some(options) = schema.get("enum").and_then(Value::as_array) {
        if !options.contains(value) {
            problems.push(format!("{at} is not one of the allowed values"));
        }
    }
    if let Some(object) = value.as_object() {
        for key in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(key) = key.as_str() {
                if !object.contains_key(key) {
                    problems.push(format!("{at}.{key} is missing"));
                }
            }
        }
        let properties = schema.get("properties").and_then(Value::as_object);
        for (key, item) in object {
            match properties.and_then(|properties| properties.get(key)) {
                Some(property) => check_schema(item, property, &format!("{at}.{key}"), problems),
                None if schema.get("additionalProperties") == Some(&Value::Bool(false)) => {
                    problems.push(format!("{at}.{key} is not allowed"))
                }
                None => {}
            }
        }
    }
    if let Some(items) = value.as_array() {
        if let Some(minimum) = schema.get("minItems").and_then(Value::as_u64) {
            if (items.len() as u64) < minimum {
                problems.push(format!("{at} has fewer than {minimum} items"));
            }
        }
        if let Some(item_schema) = schema.get("items") {
            for (index, item) in items.iter().enumerate() {
                check_schema(item, item_schema, &format!("{at}[{index}]"), problems);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_is_checked_against_its_schema() {
        let schema = json!({"type": "object", "required": ["files"], "properties": {"files": {"type": "array", "items": {"type": "string"}}}, "additionalProperties": false});
        let mut problems = Vec::new();
        check_schema(
            &json!({"files": ["a", "b"]}),
            &schema,
            "value",
            &mut problems,
        );
        assert!(problems.is_empty(), "{problems:?}");
        check_schema(
            &json!({"files": [1], "extra": true}),
            &schema,
            "value",
            &mut problems,
        );
        assert_eq!(
            problems,
            ["value.extra is not allowed", "value.files[0] is not string"]
        );
    }

    #[test]
    fn a_device_project_key_is_its_folder() {
        assert_eq!(project_folder("device:1234-5678:/work/app"), "/work/app");
        assert_eq!(project_folder("/work/app"), "/work/app");
    }
}
