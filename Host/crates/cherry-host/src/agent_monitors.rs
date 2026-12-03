//! Monitors the host keeps for agents while no app serves their socket
//! (docs/specs/agent-control-in-host.md, phase 3): `cherry subscribe`,
//! `events`, `unsubscribe` and `subscriptions`, with the app's shapes
//! (Sources/Cherry/AgentMonitors.swift), and the wake line typed into an idle
//! subscriber. A subscription the host made has an ID starting `mon-h`
//! (the app's are `mon-` and 16 hex digits), and stays the host's: once the
//! app serves the socket again, requests naming it are still answered here.
use crate::{
    agent_commands::{
        activity, root_status, screen_lines, type_cherry_line, typed, Answer, Refusal, Tab, Tabs,
        Words, REFERENCE_DATE,
    },
    daemon::{log, Host},
};
use cherry_protocol::SessionState;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    hash::{DefaultHasher, Hash, Hasher},
    sync::{atomic::AtomicBool, atomic::Ordering, Arc, Condvar, Mutex, OnceLock},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub const PREFIX: &str = "mon-h";
const TYPES: [&str; 7] = [
    "done",
    "needs_input",
    "permission",
    "error",
    "exited",
    "closed",
    "output_match",
];
const SAMPLE: Duration = Duration::from_millis(250);
const MAX_SUBSCRIPTIONS: usize = 32;
const MAX_PROCESSES: usize = 64;
const MAX_PENDING: usize = 200;
const QUIET_DONE: Duration = Duration::from_secs(2);
const IDLE_HOLD: Duration = Duration::from_millis(1500);
const WAKE_INTERVAL: Duration = Duration::from_secs(5);
const TYPED_RECENTLY: Duration = Duration::from_secs(10);
const SUBSCRIBER_QUIET: Duration = Duration::from_secs(2);
const UNREAD_LIFETIME: Duration = Duration::from_secs(3600);
const MATCH_SCAN: Duration = Duration::from_secs(1);
const WAIT_CAP: u64 = 50_000;

fn now_reference() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or_default()
        - REFERENCE_DATE
}

/// A watched tab: what it was last seen as.
struct Watched {
    tab: String,
    name: String,
    kind: String,
    status: Option<String>,
    output: u64,
    changed: Instant,
    /// The host-typed submit the last quiet `done` answered.
    quiet_done_for: Option<Instant>,
    matched: VecDeque<u64>,
    scanned: Option<Instant>,
    agent_turn: u64,
    exit_code: Option<u32>,
}

struct Subscription {
    id: String,
    owner: String,
    subscriber: Option<String>,
    subscriber_tab: Option<String>,
    sub_agents: bool,
    types: Vec<String>,
    pattern: Option<String>,
    wake: bool,
    wake_reason: Option<String>,
    created_at: f64,
    watched: BTreeMap<String, Watched>,
    events: VecDeque<Value>,
    next_seq: u64,
    ack: u64,
    dropped: u64,
    last_woken: u64,
    last_wake: Option<Instant>,
    waiting: usize,
    last_read: Instant,
}

impl Subscription {
    fn info(&self) -> Value {
        let mut info = Map::new();
        info.insert("subscription_id".into(), json!(self.id));
        if let Some(tab) = &self.subscriber_tab {
            info.insert("subscriber_process_id".into(), json!(tab));
        }
        let ids: Vec<&String> = self.watched.values().map(|watched| &watched.tab).collect();
        info.insert("process_ids".into(), json!(ids));
        info.insert("sub_agents".into(), json!(self.sub_agents));
        info.insert("events".into(), json!(self.types));
        if let Some(pattern) = &self.pattern {
            info.insert("output_pattern".into(), json!(pattern));
        }
        info.insert("wake".into(), json!(self.wake));
        if let Some(reason) = &self.wake_reason {
            info.insert("wake_unavailable_reason".into(), json!(reason));
        }
        info.insert("created_at".into(), json!(self.created_at));
        info.insert("cursor".into(), json!(self.ack));
        let pending = self
            .events
            .iter()
            .filter(|event| event["seq"].as_u64().unwrap_or(0) > self.ack)
            .count();
        info.insert("pending_events".into(), json!(pending));
        Value::Object(info)
    }

    fn watching(&self) -> Vec<Value> {
        self.watched
            .values()
            .map(|watched| {
                let mut status = Map::new();
                status.insert("process_id".into(), json!(watched.tab));
                status.insert("name".into(), json!(watched.name));
                status.insert("kind".into(), json!(watched.kind));
                status.insert(
                    "status".into(),
                    json!(watched.status.as_deref().unwrap_or("unknown")),
                );
                if let Some(code) = watched.exit_code {
                    status.insert("exit_code".into(), json!(code));
                }
                Value::Object(status)
            })
            .collect()
    }

    fn push(&mut self, watched: &Watched, kind: &str, extra: Map<String, Value>, initial: bool) {
        if !self.types.iter().any(|wanted| wanted == kind) {
            return;
        }
        self.next_seq += 1;
        let mut event = Map::new();
        event.insert("seq".into(), json!(self.next_seq));
        event.insert("type".into(), json!(kind));
        event.insert("process_id".into(), json!(watched.tab));
        event.insert("process_name".into(), json!(watched.name));
        event.insert("kind".into(), json!(watched.kind));
        event.insert("at".into(), json!(now_reference()));
        event.insert("initial".into(), json!(initial));
        if watched.kind == "agent" {
            event.insert("agent_turn".into(), json!(watched.agent_turn));
        }
        event.extend(extra);
        self.events.push_back(Value::Object(event));
        while self.events.len() > MAX_PENDING {
            self.events.pop_front();
            self.dropped += 1;
        }
    }
}

#[derive(Default)]
struct State {
    subscriptions: HashMap<String, Subscription>,
}

struct Monitors {
    state: Mutex<State>,
    changed: Condvar,
    sampling: AtomicBool,
}

fn monitors() -> &'static Monitors {
    static MONITORS: OnceLock<Monitors> = OnceLock::new();
    MONITORS.get_or_init(|| Monitors {
        state: Mutex::new(State::default()),
        changed: Condvar::new(),
        sampling: AtomicBool::new(false),
    })
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    monitors().state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `id` names a subscription the host made.
pub fn is_host_subscription(id: &str) -> bool {
    id.starts_with(PREFIX)
}

fn new_id() -> String {
    format!(
        "{PREFIX}{}",
        &uuid::Uuid::new_v4().simple().to_string()[..15]
    )
}

fn watched(tab: &Tab) -> Watched {
    Watched {
        tab: tab.id.clone(),
        name: tab.name(),
        kind: tab.kind().to_string(),
        status: None,
        output: tab.output(),
        changed: Instant::now(),
        quiet_done_for: None,
        matched: VecDeque::new(),
        scanned: None,
        agent_turn: 0,
        exit_code: None,
    }
}

/// A tab's status as monitors see it (`monitorStatus`).
fn status(tab: Option<&Tab>, watched: &Watched) -> String {
    let Some(tab) = tab else {
        return "closed".into();
    };
    if tab.info.state == SessionState::Exited {
        return "exited".into();
    }
    if !tab.is_agent() {
        return "running".into();
    }
    let reported = activity(&tab.info);
    if reported == "idle" && watched.changed.elapsed() < IDLE_HOLD {
        return "working".into();
    }
    reported.into()
}

pub(crate) fn run(
    host: &Arc<Host>,
    owner: &str,
    caller: Option<&str>,
    tabs: &Tabs,
    command: &str,
    positionals: &[String],
    words: &Words,
) -> Answer {
    match command {
        "subscribe" => subscribe(host, owner, caller, tabs, positionals, words),
        "events" => {
            let id = positionals
                .first()
                .ok_or_else(|| Refusal("missing_argument", "Name the subscription.".into()))?;
            events(id, words)
        }
        "unsubscribe" => {
            let id = positionals
                .first()
                .ok_or_else(|| Refusal("missing_argument", "Name the subscription.".into()))?;
            let removed = lock().subscriptions.remove(id).is_some();
            Ok(json!({"subscription_id": id, "removed": removed}))
        }
        "subscriptions" => {
            let state = lock();
            let mut listed: Vec<&Subscription> = state
                .subscriptions
                .values()
                .filter(|subscription| {
                    subscription.owner == owner && subscription.subscriber.as_deref() == caller
                })
                .collect();
            listed.sort_by(|a, b| a.created_at.total_cmp(&b.created_at));
            Ok(json!({"subscriptions": listed.iter().map(|s| s.info()).collect::<Vec<_>>()}))
        }
        _ => Err(Refusal(
            "invalid_argument",
            format!("Unknown command {command}."),
        )),
    }
}

fn subscribe(
    host: &Arc<Host>,
    owner: &str,
    caller: Option<&str>,
    tabs: &Tabs,
    positionals: &[String],
    words: &Words,
) -> Answer {
    let mut types: Vec<String> = match words.flags.get("events") {
        Some(list) => {
            let mut types = Vec::new();
            for name in list.split(',').map(|name| name.trim().to_lowercase()) {
                if name.is_empty() {
                    continue;
                }
                if !TYPES.contains(&name.as_str()) {
                    return Err(Refusal(
                        "invalid_argument",
                        format!("Unknown event type {name}: use {}.", TYPES.join(", ")),
                    ));
                }
                if !types.contains(&name) {
                    types.push(name);
                }
            }
            types
        }
        None => TYPES[..6].iter().map(|name| name.to_string()).collect(),
    };
    let pattern = words
        .flags
        .get("pattern")
        .or_else(|| words.flags.get("output-pattern"))
        .filter(|pattern| !pattern.is_empty())
        .cloned();
    if pattern.is_some() && !types.iter().any(|name| name == "output_match") {
        types.push("output_match".into());
    }
    if pattern.is_none() && types.iter().any(|name| name == "output_match") {
        return Err(Refusal(
            "invalid_argument",
            "output_match events need output_pattern.".into(),
        ));
    }
    let sub_agents = words.switch(&["sub-agents"], false);
    let own = tabs.own.as_ref();
    if sub_agents && own.is_none() {
        return Err(Refusal(
            "subscriber_unknown",
            "sub_agents needs a subscriber Cherry can identify: run cherry in an agent's own tab."
                .into(),
        ));
    }
    let mut targets: Vec<Tab> = Vec::new();
    for selector in positionals {
        targets.push(tabs.find(Some(selector))?);
    }
    if sub_agents {
        targets.extend(children(tabs, own));
    }
    if targets.is_empty() {
        return Err(Refusal(
            "missing_argument",
            "Name the processes to watch, or pass --sub-agents.".into(),
        ));
    }
    if targets.len() > MAX_PROCESSES {
        return Err(Refusal(
            "too_many_processes",
            format!("A subscription watches at most {MAX_PROCESSES} processes."),
        ));
    }
    let wake_reason = if !words.switch(&["wake"], true) {
        Some("wake is false; poll with wait_for_events.")
    } else if own.is_none() {
        Some("This command does not run in a Cherry agent tab Cherry can identify; poll with wait_for_events.")
    } else if own.is_some_and(|tab| !tab.is_agent()) {
        Some("The subscriber is not an agent tab; poll with wait_for_events.")
    } else {
        None
    };
    let mut state = lock();
    let count = state
        .subscriptions
        .values()
        .filter(|subscription| subscription.subscriber.as_deref() == caller)
        .count();
    if count >= MAX_SUBSCRIPTIONS {
        return Err(Refusal(
            "too_many_subscriptions",
            format!(
                "A tab keeps at most {MAX_SUBSCRIPTIONS} subscriptions; unsubscribe one first."
            ),
        ));
    }
    let mut subscription = Subscription {
        id: new_id(),
        owner: owner.to_string(),
        subscriber: caller.map(str::to_string),
        subscriber_tab: own.map(|tab| tab.id.clone()),
        sub_agents,
        types,
        pattern,
        wake: wake_reason.is_none(),
        wake_reason: wake_reason.map(str::to_string),
        created_at: now_reference(),
        watched: BTreeMap::new(),
        events: VecDeque::new(),
        next_seq: 0,
        ack: 0,
        dropped: 0,
        last_woken: 0,
        last_wake: None,
        waiting: 0,
        last_read: Instant::now(),
    };
    for tab in &targets {
        subscription
            .watched
            .entry(tab.info.id.clone())
            .or_insert_with(|| watched(tab));
    }
    let live = live_tabs(host, owner);
    evaluate(&mut subscription, &live);
    let result = json!({"subscription": subscription.info(), "watching": subscription.watching()});
    state
        .subscriptions
        .insert(subscription.id.clone(), subscription);
    drop(state);
    start_sampling(host.clone());
    Ok(result)
}

/// Agents spawned under `parent` (`cherry.parent`, the host's workers).
fn children<'a>(tabs: &'a Tabs, parent: Option<&'a Tab>) -> impl Iterator<Item = Tab> + 'a {
    tabs.all
        .iter()
        .filter(move |tab| {
            parent.is_some_and(|parent| {
                tab.info.tags.get(crate::agent_commands::PARENT) == Some(&parent.id)
            })
        })
        .cloned()
}

fn events(id: &str, words: &Words) -> Answer {
    let usage = |outcome: crate::agent_commands::Outcome| Refusal("usage", outcome.standard_error);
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
        .unwrap_or(50)
        .clamp(1, 200) as usize;
    let cursor = words.number(&["cursor"]).map_err(usage)?;
    let unknown = || {
        Refusal(
            "unknown_subscription",
            format!("No monitor subscription {id}: it was removed (unsubscribe, its subscriber's tab closed, or it went unread for an hour) or its host restarted. Subscribe again."),
        )
    };
    let deadline = Instant::now() + timeout;
    let mut state = lock();
    {
        let subscription = state.subscriptions.get_mut(id).ok_or_else(unknown)?;
        subscription.waiting += 1;
        if let Some(cursor) = cursor {
            subscription.ack = subscription.ack.max(cursor);
            let ack = subscription.ack;
            subscription
                .events
                .retain(|event| event["seq"].as_u64().unwrap_or(0) > ack);
        }
    }
    loop {
        let Some(subscription) = state.subscriptions.get_mut(id) else {
            return Err(unknown());
        };
        subscription.last_read = Instant::now();
        let after = subscription.ack;
        let available: Vec<&Value> = subscription
            .events
            .iter()
            .filter(|event| event["seq"].as_u64().unwrap_or(0) > after)
            .collect();
        let now = Instant::now();
        if !available.is_empty() || now >= deadline {
            let returned: Vec<Value> = available.iter().take(max).map(|v| (*v).clone()).collect();
            let more = available.len() - returned.len();
            let last = returned
                .last()
                .and_then(|event| event["seq"].as_u64())
                .unwrap_or(after);
            if cursor.is_none() {
                subscription.ack = last;
                subscription
                    .events
                    .retain(|event| event["seq"].as_u64().unwrap_or(0) > last);
            }
            subscription.waiting -= 1;
            return Ok(json!({
                "subscription_id": id,
                "events": returned,
                "cursor": last,
                "timed_out": returned.is_empty(),
                "dropped_events": subscription.dropped,
                "more_events": more,
                "watching": subscription.watching(),
            }));
        }
        state = monitors()
            .changed
            .wait_timeout(state, (deadline - now).min(Duration::from_millis(100)))
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
}

/// The owner's tabs as the host sees them now, by session.
fn live_tabs(host: &Host, owner: &str) -> HashMap<String, Tab> {
    let sessions: Vec<_> = host.registry().sessions.values().cloned().collect();
    sessions
        .into_iter()
        .filter_map(|session| {
            let info = session.snapshot_info();
            let id = info.tags.get("cherry.tab")?.to_uppercase();
            (info.owner.as_deref() == Some(owner))
                .then(|| (info.id.clone(), Tab { id, info, session }))
        })
        .collect()
}

/// Looks at each watched tab and records what changed.
fn evaluate(subscription: &mut Subscription, live: &HashMap<String, Tab>) {
    if subscription.sub_agents {
        if let Some(parent) = &subscription.subscriber_tab {
            for tab in live.values() {
                if tab.info.tags.get(crate::agent_commands::PARENT) == Some(parent)
                    && !subscription.watched.contains_key(&tab.info.id)
                    && subscription.watched.len() < MAX_PROCESSES
                {
                    subscription
                        .watched
                        .insert(tab.info.id.clone(), watched(tab));
                }
            }
        }
    }
    let sessions: Vec<String> = subscription.watched.keys().cloned().collect();
    let mut ended = Vec::new();
    for session in sessions {
        let mut watched = subscription.watched.remove(&session).unwrap();
        let tab = live.get(&session);
        if let Some(tab) = tab {
            let output = tab.output();
            if output != watched.output {
                watched.output = output;
                watched.changed = Instant::now();
            }
            watched.name = tab.name();
            watched.exit_code = tab.info.exit_code;
        }
        let now = status(tab, &watched);
        let previous = watched.status.clone();
        let initial = previous.is_none();
        let mut extra = Map::new();
        if previous.as_deref() != Some(now.as_str()) {
            match now.as_str() {
                "idle" if !initial => {
                    watched.agent_turn += 1;
                    subscription.push(&watched, "done", Map::new(), false);
                }
                "needs_input" | "permission" | "error" => {
                    if let Some(record) = tab.and_then(|tab| root_status(&tab.info)) {
                        if !record.message.is_empty() {
                            extra.insert(
                                "prompt".into(),
                                json!({"kind": if now == "permission" {"permission"} else {"question"}, "question": record.message, "options": []}),
                            );
                        }
                    }
                    let kind = now.clone();
                    subscription.push(&watched, &kind, extra.clone(), initial);
                }
                "exited" => {
                    if let Some(code) = watched.exit_code {
                        extra.insert("exit_code".into(), json!(code));
                    }
                    subscription.push(&watched, "exited", extra.clone(), initial);
                }
                "closed" => {
                    if !initial {
                        subscription.push(&watched, "closed", Map::new(), false);
                    }
                    ended.push(session.clone());
                }
                _ => {}
            }
        }
        // An agent that reports no status: done once its output went quiet
        // after a submit the host typed.
        if let Some(tab) = tab.filter(|tab| tab.is_agent() && root_status(&tab.info).is_none()) {
            let submit = typed()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&session)
                .copied();
            if let Some(submit) = submit {
                let answered = watched.quiet_done_for == Some(submit.at);
                if !answered
                    && tab.output() > submit.output
                    && watched.changed > submit.at
                    && watched.changed.elapsed() >= QUIET_DONE
                {
                    watched.quiet_done_for = Some(submit.at);
                    watched.agent_turn += 1;
                    let mut basis = Map::new();
                    basis.insert("basis".into(), json!("output_quiet"));
                    subscription.push(&watched, "done", basis, false);
                }
            }
        }
        if let (Some(pattern), Some(tab)) = (subscription.pattern.clone(), tab) {
            if watched.scanned.is_none_or(|at| at.elapsed() >= MATCH_SCAN) {
                let first = watched.scanned.is_none();
                watched.scanned = Some(Instant::now());
                let needle = pattern.to_lowercase();
                if let Ok((lines, _)) = screen_lines(tab) {
                    let start = lines.len().saturating_sub(200);
                    for line in &lines[start..] {
                        if !line.to_lowercase().contains(&needle) {
                            continue;
                        }
                        let mut hasher = DefaultHasher::new();
                        line.hash(&mut hasher);
                        let hash = hasher.finish();
                        if watched.matched.contains(&hash) {
                            continue;
                        }
                        watched.matched.push_back(hash);
                        if watched.matched.len() > 512 {
                            watched.matched.pop_front();
                        }
                        if !first {
                            let matched: String = line.chars().take(300).collect();
                            let mut extra = Map::new();
                            extra.insert("matched_line".into(), json!(matched));
                            subscription.push(&watched, "output_match", extra, false);
                        }
                    }
                }
            }
        }
        watched.status = Some(now);
        subscription.watched.insert(session, watched);
    }
    for session in ended {
        subscription.watched.remove(&session);
    }
}

/// The wake line for a subscription's unread events (`wakeLine`).
fn wake_line(subscription: &Subscription) -> Option<(String, u64)> {
    let unread: Vec<&Value> = subscription
        .events
        .iter()
        .filter(|event| event["seq"].as_u64().unwrap_or(0) > subscription.ack)
        .collect();
    let newest = unread.last()?["seq"].as_u64()?;
    if newest <= subscription.last_woken {
        return None;
    }
    let mut counts: BTreeMap<usize, (String, usize)> = BTreeMap::new();
    for event in &unread {
        let kind = event["type"].as_str().unwrap_or_default();
        let order = TYPES
            .iter()
            .position(|name| *name == kind)
            .unwrap_or(TYPES.len());
        counts.entry(order).or_insert((kind.to_string(), 0)).1 += 1;
    }
    let parts: Vec<String> = counts
        .values()
        .map(|(kind, count)| format!("{count} {kind}"))
        .collect();
    let total = unread.len();
    let id = &subscription.id;
    Some((
        format!(
            "[cherry] Monitor {id}: {total} {} ready ({}). Run cherry events {id} to read them.",
            if total == 1 { "event" } else { "events" },
            parts.join(", ")
        ),
        newest,
    ))
}

/// Whether the subscriber can take a line now (`subscriberTakesWakeLine`).
fn takes_line(tab: &Tab, quiet_since: Instant) -> bool {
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
        .is_some_and(|typed| typed.at.elapsed() < TYPED_RECENTLY);
    idle && !typed_recently && quiet_since.elapsed() >= SUBSCRIBER_QUIET
}

/// When each subscriber's output last changed.
fn subscriber_quiet() -> &'static Mutex<HashMap<String, (u64, Instant)>> {
    static QUIET: OnceLock<Mutex<HashMap<String, (u64, Instant)>>> = OnceLock::new();
    QUIET.get_or_init(Default::default)
}

fn start_sampling(host: Arc<Host>) {
    if monitors().sampling.swap(true, Ordering::SeqCst) {
        return;
    }
    let spawned = thread::Builder::new()
        .name("cherry-monitors".into())
        .spawn(move || sample(&host));
    if spawned.is_err() {
        monitors().sampling.store(false, Ordering::SeqCst);
    }
}

/// Every 250 ms while subscriptions exist: evaluate them, drop the dead,
/// and type wake lines.
fn sample(host: &Arc<Host>) {
    loop {
        thread::sleep(SAMPLE);
        if host.stopping.load(Ordering::SeqCst) {
            monitors().sampling.store(false, Ordering::SeqCst);
            return;
        }
        let mut wakes = Vec::new();
        {
            let mut state = lock();
            if state.subscriptions.is_empty() {
                monitors().sampling.store(false, Ordering::SeqCst);
                return;
            }
            let owners: HashSet<String> = state
                .subscriptions
                .values()
                .map(|subscription| subscription.owner.clone())
                .collect();
            let live: HashMap<String, HashMap<String, Tab>> = owners
                .into_iter()
                .map(|owner| {
                    let tabs = live_tabs(host, &owner);
                    (owner, tabs)
                })
                .collect();
            let mut quiet = subscriber_quiet().lock().unwrap_or_else(|e| e.into_inner());
            state.subscriptions.retain(|_, subscription| {
                let tabs = &live[&subscription.owner];
                match &subscription.subscriber {
                    Some(subscriber) => tabs.contains_key(subscriber),
                    None => subscription.last_read.elapsed() < UNREAD_LIFETIME,
                }
            });
            for subscription in state.subscriptions.values_mut() {
                let tabs = &live[&subscription.owner];
                evaluate(subscription, tabs);
                let Some(subscriber) = subscription.subscriber.clone() else {
                    continue;
                };
                let Some(tab) = tabs.get(&subscriber) else {
                    continue;
                };
                let output = tab.output();
                let entry = quiet
                    .entry(subscriber.clone())
                    .or_insert((output, Instant::now()));
                if entry.0 != output {
                    *entry = (output, Instant::now());
                }
                let due = subscription.wake
                    && subscription.waiting == 0
                    && subscription
                        .last_wake
                        .is_none_or(|at| at.elapsed() >= WAKE_INTERVAL);
                if !due || !takes_line(tab, entry.1) {
                    continue;
                }
                if let Some((line, newest)) = wake_line(subscription) {
                    subscription.last_wake = Some(Instant::now());
                    subscription.last_woken = newest;
                    wakes.push((tab.clone(), line));
                }
            }
            monitors().changed.notify_all();
        }
        for (tab, line) in wakes {
            if let Err(Refusal(code, message)) = type_cherry_line(&tab, &line) {
                log(format_args!(
                    "wake line for {} not typed: {code}: {message}",
                    tab.id
                ));
            }
        }
    }
}
