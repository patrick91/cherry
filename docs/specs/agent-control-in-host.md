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
| Waits, monitors, wake lines, reply watches (phase 3) | `cherry-host agentd` on that Mac |
| Tasks and runs, spawned workers (phase 4) | `agentd`, with the app's launch templates |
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

### Phase 3: `agentd`

`cherry-host agentd`, a client of its daemon started on demand, restartable
on its own, takes subscriptions, wake lines and reply watches from the app's
`AgentMonitorRegistry`, driven by host events (program status changes,
exits) instead of 250 ms samples, and types its lines through the host
(`SendInput`) under one typing lock per session.

### Phase 4: spawning and tasks

The app pushes launch templates (per agent CLI: command, flags, approvals,
environment, colours) to each host it connects to; `agentd` keeps them, and
`spawn_agent`, tasks and runs (`AgentTasks.swift`) move into it with their
state saved on that Mac (an import of `agent-tasks.json` once). A spawned
worker is a session tagged `cherry.parent` (its orchestrator's tab), its
project and window; the app shows it in that window when it next connects
(adoption by tag, which device windows gain). The sidebar's task marks and
worker summaries become projections of `agentd`'s events.

### Phase 5

The Swift twins of what moved are deleted, except what native tabs (no host)
still need.

## Phase status

- [x] 0: forwards follow master restarts (#107).
- [x] 1: agent socket and relay.
- [x] 2: session commands in the host.
- [ ] 3: agentd: monitors and waits.
- [ ] 4: spawn and tasks.
- [ ] 5: cleanup.
