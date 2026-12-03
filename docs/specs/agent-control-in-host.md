# Agent Control In The Session Host

Status: in progress (phase 0 shipped in #107, phase 1 in #108; this document
is the plan for the rest).

## Problem

Agents use the `cherry` command (docs/specs/agent-cli.md) to list, read and
type into tabs, spawn workers, run tasks and wait for each other. Every such
command is a `runCommand` answered by the Cherry app. An agent on a device
(another Mac, docs/specs/remote-devices.md) reaches the app on the Mac that
opened its window through an `ssh -O forward -R` of a Unix socket on the
device's SSH master. So an agent on the Mac Studio, driving tabs that run on
the Mac Studio, fails whenever the laptop sleeps, travels, or its master
restarts (phase 0 fixed one way the forward was lost, not the dependency).

The session host already owns the sessions on each Mac: their processes,
screens (cherry-vt), program status (OSC 7501), resume records (OSC 7577),
exits, names and tags. What an agent asks for about a tab on its own Mac is
mostly the host's to answer. Rex (https://www.superlogical.com/rex/docs) is
built that way: its server holds the state and `rex ls/send/capture` work
with no app connected; the app is one client among others.

## Goal

Each Mac's `cherry-host` daemon is the authority for agent requests about
its own sessions. The app is a client: it shows windows and tabs, and it
answers the requests that need it (windows, projects, to-dos, Quick View,
launch policy). An agent on a Mac can list, read, type into and wait on the
tabs of its Mac with no app connected, and once the later phases land, spawn
workers and run tasks too.

Not a goal: routing between Macs without an app. An orchestrator on one Mac
with workers on another keeps needing the app that has both in its windows.

## The model

| Concern | Authority |
| --- | --- |
| Sessions, screens, input, program status, exits, names, tags | the host of the Mac they run on |
| Caller identity (which session a process belongs to) | that host: peer pid, the session's process tree |
| Waits, monitors, wake lines (phase 3) | that host, while no app serves its agents |
| Tasks and runs, spawned workers (phase 4) | that host, while no app serves its agents, with the app's agent list |
| Windows, projects, cherry.toml commands, to-dos, Quick View, selection | the app |

Tabs map to sessions by the `cherry.tab` tag (`PersistentSessionTag.tab`);
a session's owner (`Cherry`, `Cherry@<installation>`, `CherryDev`) says which
app's tabs it is.

## Wire (protocol 7, append-only)

Every addition is optional: an older host answers a new `op` with
`Error{unsupported_operation}` and the app falls back to the forward; an
older app never sends one and never receives the new messages. No
`PROTOCOL_VERSION` bump (a leased `HostControl` treats a mismatch as
permanent).

### Phase 1: the host's agent socket and the relay

- `ClientMessage::ServeAgents { owner, machine, directory }` (app → host, on
  its control connection): bind the agent socket
  `<DARWIN_USER_TEMP_DIR>/<directory>/control.sock` (the directory
  `RemoteMCPPaths.directoryName` names; the path device tabs already have in
  `CHERRY_CONTROL_SOCKET`, so running sessions keep working), and send this
  connection the requests made on it. Answered `ServingAgents { socket }`.
  The binding is saved in the host's state directory and outlives the
  connection and the daemon (a new daemon binds it again), so an agent always
  finds a listener: while no app serves it, the host answers itself (phase 1:
  `cherry_unreachable` "Cherry on <machine> is not connected"; phase 2: the
  session commands). The host makes the directory 0700 (an existing one must
  be this user's real directory, not a link), replaces a socket only when
  nothing listens on it, and refuses peers of another uid.
- `ServerMessage::AgentRequest { id, socket, session, line }` (host → the
  serving connection, never dropped, `Outbox::push_control`): `line` is the
  request line exactly as `cherry` sent it (its envelope and token
  included); `session` is the host session the caller's process belongs to,
  found from the peer pid (`LOCAL_PEERPID`) and the sessions' process trees,
  or absent.
- `ClientMessage::AgentAnswer { id, line }` (app → host): the answer line,
  written to the caller as is. Answered `Ok`.
- `ClientMessage::StopServingAgents { directory }`: the device was removed.

The app checks the token as before; when the host names a session, the
token's tab must be that session's tab (a token copied into another session
is refused). A request waits at most 345 s for its answer (`cherry` reads for
340 s); a connection that closes, or an app that disconnects, gets
`cherry_unreachable` for its pending requests. Limits: 8 MiB a request line,
read within 15 s, 64 agent connections at once.

The app sends `ServeAgents` when a device's control connects, before making
a forward; when the host answers it, no forward is made (one made earlier is
cancelled), so `RemoteMCPForwards` stays only for older hosts.

### Phase 2: the host answers session commands

While no app serves an agent socket, the host answers the `runCommand`
words of the commands that only need sessions itself
(`Host/crates/cherry-host/src/agent_commands.rs`): `cherry ls`, `show`,
`read`, `wait`, `send` (an agent's message with Enter and, by default, a wait
for its turn; a terminal's line), `keys` and `whoami`. The tabs it reaches
are the sessions of the socket's owner (the `ServeAgents` owner) that have a
`cherry.tab` tag; IDs are those tabs' (so an ID from the app still works),
names and `ls` stay in the caller's project (its session's `cherry.project`,
or `--project-root`). Output keeps the app's shapes as far as the host knows
them (`ProcessSummary` without window state, the tools' results, their error
codes, `needsStandardInput` for `-`); `output_version` is the host's output
offset. Typing goes through the host's input gate under one lock per session.
`wait` ends on the root program status record (OSC 7501) for an agent that
reports one, else on output going quiet. Every other command is
`cherry_unreachable` naming what still works.

While an app serves the socket, every request goes to it as in phase 1: the
app's typing locks, reply watches, task approvals and monitors stay
authoritative until they move (phases 3 and 4). So `output_version` and
`agent_turn` are each authority's own; an agent that switches between them
mid-wait sees a new baseline, which `wait` tolerates (it compares against
its own start).

### Phase 3: monitors in the host

While no app serves the socket, the host also answers `cherry subscribe`,
`events`, `unsubscribe` and `subscriptions`
(`Host/crates/cherry-host/src/agent_monitors.rs`), with the app's shapes
(`SubscriptionInfo`, `MonitorEvent`, the cursor rules of `wait_for_events`)
and its event rules as far as the host sees them: `done` when an agent's
reported status (OSC 7501) comes back to idle, or, for an agent that reports
none, once its output went quiet for 2 s after a line the host typed
(`basis: output_quiet`); `needs_input`, `permission` and `error` from the
status record; `exited`, `closed`; `output_match` over the last 200 lines.
A sampler thread (every 250 ms while subscriptions exist) types the app's
wake line ("[cherry] Monitor … ready (…). Run cherry events … to read
them.") into an idle subscriber, at most every 5 s, not within 10 s of a
line the host typed, under the session's typing lock. Subscriptions live in
the daemon's memory, as the app's do in its own.

A host subscription's ID starts `mon-h` (the app's are `mon-` and 16 hex
digits, never `h`), and `events`/`unsubscribe` naming one are answered by
the host even once an app serves the socket again, so an agent's wait never
lands on an authority that does not know its subscription. `subscriptions`
lists the answering authority's own.

This runs as a thread of the daemon, not the separate `agentd` process the
first draft proposed: it only reads session state and types through the
input gate, as an agent's own `SendInput` would, and a panic in it ends the
thread, not the daemon.

### Phase 4: spawning and tasks

`ServeAgents` carries the app's agents as templates (`AgentTemplate`: each
configured, launchable agent as a new tab of that Mac would start it, the
argv and environment `RemoteLaunchSpec` makes, built for a placeholder tab
ID; `RemoteDeviceStore.agentTemplates(for:)`). The host keeps them with the
binding. While no app serves the socket it answers `cherry spawn agent NAME`
(`Host/crates/cherry-host/src/agent_tasks.rs`): it creates the session
itself (`connection::create`) with the new tab's ID in place of the
placeholder, the served socket as `CHERRY_CONTROL_SOCKET`, no token, and the
tags an app's tab has (`cherry.tab`, `cherry.kind` agent, `cherry.agent`,
`cherry.project` and `cherry.window` of the caller) plus `cherry.parent`
(the caller's tab) and `cherry.spawned-by` `host`. With `--task` it records
a task in the caller's run and types the app's kickoff line once the agent
is ready (it reports idle, or printed something and went still for 1.5 s);
with `--message`, that message.

`cherry task mine|report|progress|get|list|wait|cancel` follow the app's
shapes and rules as the host can: the worker is the caller's session,
reports are checked against the result schema (type, required, properties,
`additionalProperties: false`, items, enum, minItems), progress and
`--awaiting-approval`, `wait` with `any`/`all` and cursors. A sampler (every
500 ms while a task is open) fails a worker that exited, cancels one whose
session went, marks `needs_input` from its status record, retypes the
kickoff of a worker that never fetched its task (3 at most), nudges once a
worker that ended its turn without a report and then settles it
`no_report` with its screen's tail, and types the run's settle and approval
wake lines into the orchestrator. Tasks and runs are saved in the state
directory (`agent-tasks.json`, 0600) and survive the daemon.

Tasks and runs the host made are `task-h…`/`run-h…`. The host answers, even
once an app serves the socket again: commands naming one, `task
mine|report|progress` of a worker it spawned, `task wait|list` of an
orchestrator with an open run of its own, and every command it can answer
for an agent it spawned (the app never gave that agent a token).

What is not done: the app does not show a worker the host spawned in its
window when it reconnects (it is one of Background Sessions'), and its
sidebar has no marks for the host's tasks.

### Phase 5: the app takes the host's workers back

A device window adopts the agents its host spawned while the app was away
(`RepositoryWorkspace.watchHostSpawnedAgents`): a session of this
installation tagged `cherry.spawned-by` `host`, with the window's own window
tag (none for the primary) and project, that no tab shows, becomes a tab of
that window as soon as the hosting's control lists it, nested under the
agent its `cherry.parent` names. Device windows run no orphan scan (it
compares creation times with this Mac's clock); these are told by their tag
alone. Their tasks and runs stay the host's (above), so the orchestrator's
`cherry task wait` goes on answering from the host after the app is back.

The Swift tool layer, tasks and monitors stay. The plan was to delete them
once the host had them all, but the host answers for a device's agents only
while no app serves them (the deviation above), and This Mac's tabs and
native tabs never go through a host's agent socket: the app keeps answering
those, and answers device agents again once it is back.

## Phase status

- [x] 0: forwards follow master restarts (#107).
- [x] 1: agent socket and relay.
- [x] 2: session commands in the host.
- [x] 3: monitors and wake lines in the host.
- [x] 4: spawn and tasks in the host.
- [x] 5: the app adopts the host's workers; the Swift tool layer stays (see Phase 5).
