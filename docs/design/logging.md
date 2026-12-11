# Logging

Status: decided by the human on 2026-12-09; unbuilt. This page owns Corvette's log lines:
the crate that writes them, the line grammar, the levels, the component list, the
`[log]` configuration, the level assigned to each event family, and the build order. The
facts about today's writers and readers come from the issue #39 inventory
(`.agents/issue-39/REPORT-log-inventory.md`, file:line citations point at the code).

## The line grammar

Every log line, in every process, has the same shape:

```text
HH:MM:SS LEVEL component sentence
```

- **Time** is `HH:MM:SS` in UTC. A pod's host clock and time zone are outside the
  operator's control, and one UTC column on every line lets a line be compared with any
  other process's log without knowing where the container ran.
- **Level** occupies five columns: `ERROR`, `WARN `, `INFO `, `DEBUG`, `TRACE`.
- **Component** occupies nine columns, left-aligned, then one space. The fixed-width
  columns make the sentences start in the same column on every line, which is what makes
  a log readable at a glance.
- **Sentence** is one human-readable sentence with its values inline:
  `17:05:01 INFO  recorder  checked 34,306 files in 17 s; nothing to repair`,
  `17:05:02 INFO  cameras   on: front, back   off: living`,
  `17:06:10 WARN  mqtt      no still picture yet for front`.
- **Camera first.** Where a camera is the subject, the sentence opens with the camera name
  and a colon: `rtsp      front: reconnect attempt 3`. The name is plain text, never quoted
  or escaped; the camera-name character rule (`api-contracts.md:2060-2065`) keeps a name
  from forging a line.
- **The start line carries the full date**, plus the program, version and commit:
  `17:04:59 INFO  nvr       starting 2026-12-09: corvette-nvr 0.4.0 commit 9f3c2ab`. It
  stays the first line the process writes, before any configuration can fail
  (`corvette-nvr/src/main.rs:24`, test `tests/starting_line_first.rs:5`).
- **A line is one line.** A newline inside a message becomes a single space. A sentence
  longer than 300 bytes is kept to its last whole word at or before byte 280 (a character
  boundary) and ends with ` …`; the crate states the cut length after the ellipsis. No
  format string may emit two lines.
- **A log line never carries a secret.** No line holds a password, a token, or a URL with
  embedded credentials. The crate helps by design: a call receives one finished sentence
  the caller wrote, and the crate adds nothing it fetched — no environment, no
  configuration, no error chain. `api-contracts.md:2055-2058` already states the rule for
  detection lines, and the crate makes it the rule everywhere.

## Levels

Five levels, one default: `error`, `warn`, `info`, `debug`, `trace`; `info` is the default.
A fatal condition is one `error` line naming it followed by a non-zero exit; there is no
separate fatal level. Quiet logs decide what appears at info: at startup the service
reports its environment, and afterwards info carries state changes and finished passes —
no per-piece, per-tick or per-client lines at info. Those lines exist at `debug`.

## Components

A component is one of a fixed set of short names; every line carries exactly one. The
crate defines them as a closed set, so the list below is complete. Each current writer
unit from the inventory maps to one component:

| Component | Writes about | Today's units and writers |
|---|---|---|
| `nvr` | process start, environment, ready, shutdown | startup unit + plain lines: `startup.rs`, `main.rs:50-114,308-311,385` |
| `cameras` | the start-on / start-off line | `startup.rs:50-52` cameras announce |
| `api` | the API socket and every request fault | `api_server.rs:61` units listener, http, status, still, database, route units |
| `detect` | the detection service and camera detection state | `detect_service.rs:1040` unit `service`, `detect.rs:118` camera units, config and toggle audits |
| `worker` | the detection worker process and its supervision | `corvette-detect-worker/src/main.rs` plain lines, `detect/supervised.rs` |
| `mqtt` | the broker connection and Home Assistant payloads | `mqtt/service.rs:63` |
| `rtsp` | camera RTSP sources and the restream | `corvette-rtsp-client` events, `rtsp-restream/src/server.rs:59` |
| `recorder` | recording pipeline: recovery, watchdog, transitions, cutoffs | bridge `recovery.rs`, record lines, recovery step |
| `gate` | the recording gate's per-piece decisions | bridge `gate-*` events |
| `staging` | the staging directory and its sweep | bridge `staging-sweep`, leftover lines |
| `storage` | expiry and disk pressure | bridge `expiry-*`, `pressure-*` events, `pressure.rs:388` |
| `scrub` | the strip picture store and its hour expiry | strip writer and strip expiry sentences; `picture-sweep` |
| `index` | the events index | bridge `index.rs` write failures, index-open step |
| `events` | the track-events socket and consumer | bridge `events-*`, `track-events-*` |
| `serve` | live serving sockets (HLS, fMP4, restream feeds) | bridge serving disconnect/fault lines |

Camera names live in the sentence, never in the component column.

## The crate: `corvette-log`

A new leaf crate, `crates/corvette-log`, with no dependencies of its own. The workspace
member list at `Cargo.toml:3-18` gains it, and it becomes a dependency of corvette-nvr,
corvette-media-bridge, corvette-rtsp-client, rtsp-restream and corvette-detect-worker.
Nothing about it is generic: it exists to write the one grammar above, and command output
(a help text, `corvette-detect-tools`' results, the worker's usage error at
`corvette-detect-worker/src/main.rs:122-126`) is program output to a pipe and stays a
direct write.

- **A call takes a level, a component and a message.** Five entry points, one per level;
  the component is a value of the crate's closed set, and the message is built with the
  standard formatting machinery, so a call site reads like one sentence of prose.
- **Formatting happens only for an enabled line.** The entry point checks the level first;
  a disabled call formats nothing and allocates nothing.
- **The level check is one atomic load.** Each component's effective level sits in one
  byte of a fixed static array, set once at startup after configuration is read. A call
  indexes the array by its component (free, the set is closed) and does one relaxed load
  and one compare. A live change of one component's level is one relaxed store.
- **One write syscall per line.** The line is composed in a small stack buffer (the
  truncation rule bounds it), then handed to stderr in a single write, so lines from
  different threads cannot interleave inside one another.
- **Capture for tests.** A test installs a capture that replaces the destination with an
  in-memory list of `(level, component, sentence)` triples. Tests then assert on the
  triple, not on a raw line, and count matches by component and sentence prefix. This is
  the one facility behind today's three mirrors: `TEST_LOG` in `startup.rs:15-16` and
  `detect.rs:116`, and `captured_logs()` in the bridge's `supervise.rs:50-56`. Capture is
  test-only plumbing: production builds never compile it in.
- **Time comes from the crate.** It reads the clock once per line and converts epoch
  seconds to the UTC time of day with a hand-written calendar computation, keeping the
  crate dependency-free.
- **Migration of an existing writer.** Each area's single helper — `log_event` at
  `detect.rs:118`, `detect_service.rs:1040` and `api_server.rs:61`, `log_line` at
  `startup.rs:26`, the bridge's `supervise.rs:40`, and the plain `eprintln!` sites — keeps
  its name and signature and gains a crate call inside. Call sites keep supplying unit,
  event and detail; the helper turns unit into component (the table above), and event and
  detail into the sentence. A crate therefore converts with its helper plus per-call
  wording, crate by crate.

## Configuration

`[log]` is a table in the operator's config file, read with the rest of the file
(`corvette-nvr/src/detect/config.rs:325` `from_toml`). The file's known top-level keys
(`config.rs:32-41`: `worker_socket`, `labels`, `deadline_ms`, `access`, `media`, `mqtt`,
`web`, `cameras`, plus `storage`) hold no `log` key today, and an unknown top-level key is
already refused as `unknown key` (`config.rs:386,1807`), so `[log]` slots in beside the
other tables as one new known key with its own key list.

```toml
[log]
level    = "info"   # default for every component
recorder = "debug"  # one line's maker: any component name from the table above
```

- The table holds `level` (optional, default `info`) and any number of per-component keys
  whose names are exactly the component names and whose values are exactly the five level
  names.
- An unknown level name or an unknown component key stops startup with a sentence naming
  the key, the same shape as every other config refusal.
- A component's effective level is `level`, overridden by its own key.
- Live reload can own `log.level` later. The level is one atomic load per line and a
  live reload needs one store (`live-config-reload.md`), so the key is a natural addition
  when that design's stage two opens shared settings. Until then a level change is
  restart-required.

**The worker process.** The detection worker is a separate process launched with flags
(`corvette-nvr/src/detect_service.rs:844-865`). The supervisor resolves the effective
level for `worker` and passes it as one more flag, `--log-level <level>`. The worker's
flag parser gains one slot beside the existing `--device`
(`corvette-detect-worker/src/main.rs:153`), and its usage text names the new flag; no existing
flag changes meaning. The child writes its own stderr through the crate at that level; the
launch inherits the parent's stderr and adds nothing to the child's lines.

## Level assignment

Rules by event class, not per event:

- **error** — an operation failed and the system is doing less than asked, and a human is
  needed: a write, bind, spawn or model-load failure, a panic, a worker that cannot be
  restarted, a config that cannot be read at startup.
- **warn** — a failure that corrects itself, or an expectation that did not hold while the
  system keeps running: a source gap, a runner restart, a reconnect, a switch refused,
  pressure alerts, a second stop signal.
- **info** — state changes and audits: process start and ready, a camera connecting or
  recovering, a config applied, a toggle (with the user), one line per finished long pass
  with counts and elapsed time, the environment report.
- **debug** — the per-piece, per-tick and per-attempt detail that quiet logs moved off
  info: per staging piece, per watchdog tick, per client disconnect, per reconnect
  attempt, progress lines inside a long background pass, per-object detection audit.
  Startup progress lines are info (see Startup sequence): an operator watching a start
  sees every step each time.
- **trace** — detail no operator reads routinely: per-packet content, per-frame values.

Anything that can fire once per packet or per damaged line while a stream misbehaves is
rate-limited so it cannot flood: the first occurrence logs at warn immediately, further
occurrences in the same 60-second window are counted quietly, and the window closes with
one line giving the count. A counter keys on the component plus the camera where a camera
is in scope, and on the component alone where none is. A camera is in scope for
`depacketize_error` (`corvette-rtsp-client/src/client/task.rs:157`), and its summary opens
with the camera name: `front: depacketize 412 lines rejected in 60 s`. No camera is in
scope at the restream's `packetize_error` call site (`rtsp-restream/src/server.rs:203`
passes the context and the error only), so its key is the component and the summary reads
without a camera prefix: `packetize 412 lines rejected in 60 s`. A window with no repeats
emits nothing. Where an operator would want every occurrence for one camera, `trace`
carries the detail instead.

Applying the rules to the inventory's families:

| Family | Level |
|---|---|
| process start, environment report, ready, shutdown steps | info |
| camera start/stop at startup, cameras on/off line | info |
| camera feed: first frame, frames returned, inference restored | info |
| camera feed: source gap, inference unavailable | warn |
| runner failed, runner restart, worker exit, worker restart, camera start failure | warn; one feed is missing while the rest run |
| switch refused: unknown camera, off-settle timeout | warn; the switch does not land |
| worker spawn failure, worker fatal | error |
| object-confirmed, object-ended (per object) | debug |
| config loaded/applied and toggle audits | info |
| config read refused at startup | error; a degraded unreadable read warn |
| detection-service socket and lifecycle faults: `ipc-socket-refused`, `socket-unlink-failed`, `socket-mode-failed`, `serve-ended`, `signal-failed`, `runtime-failed`, `camera-plan-failed`, `probe-failed` | error; the detection service cannot run |
| service-socket per-request faults, `event-stream-limit` | warn; a refused event stream or failed service request |
| enabled-state failures: fail-closed, toggle write failed, switch state unreadable | error when a state cannot be trusted, warn when only unreadable |
| API socket bind | info success, error failure |
| per-client serving disconnects (HLS, fMP4, restream) | debug |
| per-connection faults: accept, read, write, timeout, handshake | warn, rate-limited as a family |
| `fmp4-ws-unknown-camera` | warn; a viewer asks for a camera that is not there |
| API per-request faults (route fetch, database, index unreadable) | warn; a route fault that answers 503 warn, a broken dependency error |
| gate per-piece moves, drops, leftover sweep | debug |
| gate swap, gate query/move failures | warn / error |
| gate staging unreadable, readable again | warn on unreadable, info on the return |
| expiry and pressure per-piece and per-tick lines | debug |
| expiry and pressure pass summaries | info with counts and elapsed |
| expiry refused, alert, pass failed; pressure alerts | warn; unreadable disk error |
| strip expiry refused, strip tree shape, strip hour tally failed | warn |
| recording write failed, index write failed | error |
| record lagged, discontinuity, watchdog, record index queue full | warn; back-pressure that clears |
| record-camera-unknown | warn; a record request names no known camera |
| transitions-dropped | warn; the review runs on without the dropped transitions |
| reviews-off | error; review publication stopped and waits for attention |
| review-picture failure with the running count | warn; the next picture can still land |
| cutoff-close, record-resumed | info; segment and recording state changes |
| track-events per-line and per-chunk faults | warn, rate-limited |
| track-events dial attempts | debug; giving up on the socket warn |
| track-events-socket-unbacked | warn; the events socket has no service behind it |
| mqtt broker connected / lost | info / warn |
| mqtt missing still picture | warn |
| mqtt command without login | warn; the command is refused |
| rtsp connect, frames returned | info |
| rtsp disconnect, reconnect attempts | warn once per gap, attempts debug |
| rtsp depacketize fault, restream packetize fault | warn, rate-limited; per-packet detail trace |
| second stop signal, settle-lost, runtime-still-shared, joins that timed out | warn; a shutdown that cannot settle cleanly |
| component-ended and drain summaries, panic lines | info / error |

Wording versus level. Lines written today through a `unit=`/`event=`/`detail=` helper —
detect, detect_service, api_server, startup, the bridge's supervise — keep their event
words and values but re-spell them as sentences (`front: source-gap no_frames_for_ms=15000`);
that is a wording change, not a meaning change. Plain-sentence lines (`main.rs` startup
lines, the bridge's pass summaries, the worker's device and model lines, the mqtt still
lines) keep their sentences and only gain the time, level and component columns. Lines
whose level moves: object-confirmed/object-ended, per-client disconnects, progress lines
during a long pass, `gate-cap-move` and the per-piece expiry lines drop to `debug`; a
reconnect line collapses to warn-once-plus-attempts-debug.

## Startup sequence

One info line per finished step, carrying the elapsed time; the begin/end pair today
(`startup.rs:83-108`, bridge `{step}-begin/-end`) collapses into the end line. A step
still running past five seconds gets one progress line every five seconds after that.
No line carries explanatory prose: the "doing" strings at `startup.rs:5-11` ("starting
the camera feeds and binding the media serving sockets", the model-load note at
`corvette-detect-worker/src/main.rs:197`) live in the operator documentation, and the
startup code keeps the step name and counts. The environment report — config path, camera
count, media root (`main.rs:308-311`) — is part of the startup sequence at info. A whole
startup reads:

```text
17:04:59 INFO  nvr       starting 2026-12-09: corvette-nvr 0.4.0 commit 9f3c2ab
17:04:59 INFO  nvr       config /etc/corvette/config.toml: 3 cameras; media root /srv/corvette/media
17:04:59 INFO  api       socket /run/corvette/api.sock bound in 1 ms
17:05:00 INFO  index     index opened: 41,208 rows in 12 ms
17:05:00 INFO  recorder  recovery: checked 34,306 files in 17 s; nothing to repair
17:05:00 INFO  storage   expiry: 224 files deleted in 90 ms
17:05:00 INFO  staging   staging sweep: 2 pieces moved in 40 ms
17:05:01 INFO  scrub     strip writer started: 3 cameras
17:05:01 INFO  recorder  recovery: 21 gaps repaired in 780 ms
17:05:01 INFO  cameras   on: front, back   off: living
17:05:01 INFO  worker    device cpu: model yolo26n loaded in 1.9 s
17:05:01 INFO  detect    worker ready: socket /run/corvette/worker.sock
17:05:02 INFO  mqtt      broker home.local:1883 connected
17:05:02 INFO  nvr       ready in 3.1 s: api socket, 2 camera streams, detection
```

A long step looks like: `17:05:04 INFO  recorder  recovery in progress: 8 s, 12,412 of 34,306 files`.
Per-camera `camera-started` lines stay at info when a camera joins after startup; the
startup summary above already names every camera on the `cameras` line, so during startup
they are debug. The level filter follows the config file: the process announces itself at
the default `info`, and the configured levels take effect the moment the config is read.
An operator who sets `[log] level = "error"` gets a silent startup — a stated consequence.

## Readers and what they assert afterwards

- **Bridge tests** — `tests/hold.rs`, `tests/pressure.rs`, `tests/pressure_monitor.rs`,
  `tests/expiry.rs`, `tests/strip_expiry.rs`, `tests/gate_tick.rs`, and the inline
  tests behind `supervise::captured_logs()`. Each installs the crate capture and asserts
  the triple: component (`storage`, `scrub`, `gate`…), level, and sentence or sentence
  prefix; a count assertion counts captured triples with a component and prefix.
  `tests/record_role.rs:625` counts watchdog firings in a child's stderr; after the move it
  counts the `warn` sentences under component `recorder` that name the watchdog.
- **nvr tests** — `tests/service.rs` (no `stop-timeout`, a config-loaded line, the exact
  refused-socket line) and `tests/playlist.rs`, `tests/download.rs`,
  `tests/recovery_command.rs`, plus the inline tests behind `detect::TEST_LOG` and
  `startup::captured_logs()`. Same switch to the capture; "exact line" becomes "exact
  triple", so `playlist` asserts component `api` and the sentence the new format carries.
  Subprocess-stderr counters move the same way: `tests/cameras_status.rs:1039,1044` counts
  `api` sentences — `warn` while the recording index is unreadable, `info` when it is
  readable again; `tests/enabled_state_persists.rs:284` counts one `error` sentence under
  component `detect` naming the fail-closed switch state; `tests/scrub_chunk.rs:630` counts
  chunk builds — the chunk line is a routine per-request line under component `api` at
  `debug`, so that test runs its child with `[log] api = "debug"` and counts the chunk
  sentences.
- **`tests/starting_line_first.rs:5`** — still the subprocess check that the first stderr
  line is the start line; it now matches the new sentence holding version and commit under
  `INFO  nvr`.
- **`corvette-detect-worker/tests/cli.rs:203`** — asserts the device line in the new
  grammar: first stderr line `… INFO  worker   device cpu: …`.
- **`scripts/check_corvette_container_gate.sh:169`** — greps for the config-loaded event; it
  greps the new sentence (`config loaded` under the `detect` line) instead.
- **`scripts/check_detect_worker_oci_layout.sh:169-171`** — asserts that a usage-error run
  of the worker writes stderr starting `corvette-detect-worker:` and holding the usage
  line. Both assertions keep their text exactly: command output stays direct writes, so
  this reader's expectations are unchanged by the move. The device-line assertion lives in
  `cli.rs:203`, not in this script.
- **`docs/design/api-contracts.md:2029-2065`** — the detection-lifecycle lines contract. Its
  line-shape sentence is updated to the new grammar in this change; event names and their
  values stay as sentence contents, and the no-secrets paragraph already states the rule.

## Build order

Each step compiles and passes its tests alone.

1. `corvette-log`: the grammar, levels, components, capture, truncation; its own tests,
   including the interleaving and capture guards below.
2. `corvette-rtsp-client`, then `rtsp-restream`: the smallest writers; the grammar proves
   itself against real camera lines.
3. `corvette-media-bridge` with the bridge's test readers (`hold.rs`, `pressure.rs`,
   `expiry.rs`, `strip_expiry.rs`, `gate_tick.rs`, `record_role.rs`, inline
   captures).
4. `corvette-nvr` with its test readers (`service.rs`, `playlist.rs`, `download.rs`,
   `recovery_command.rs`, `cameras_status.rs`, `enabled_state_persists.rs`,
   `scrub_chunk.rs`, `starting_line_first.rs`, inline captures), the `[log]` config
   key and validation, and the `--log-level` flag for the worker launch; then
   `corvette-detect-worker` and the two scripts it owns (`cli.rs`, the two scripts above).
   nvr and worker move together because the flag couples them.

The readers move with the crate that owns them, so every test asserts the format its own
crate writes.

### The mixed period

While the steps run, one stderr carries lines from two or three generations at once: the
bridge still writes its `corvette-media-bridge unit=...` lines until step 3, the rtsp
crates already write grammar lines from step 2, and the worker child still writes
`corvette-detect-worker: ...` lines until step 4:

```text
corvette-media-bridge unit="front" event=gate-swap detail="piece swapped"
17:05:01 INFO  rtsp      front: connected
corvette-detect-worker: device cpu: model yolo26n loaded in 1.9 s
```

Nothing parses across the generations: each old-format line is asserted only by readers
that move with the crate writing it, in that crate's step, and each new-format line only
by readers already switched in its own step. The worker child's pass-through stays verbatim
the whole time: `worker_command` (`detect_service.rs:844-865`) sets no stdio override and
`detect/supervised.rs` adds no wrapper, so the child's lines arrive exactly as written in
every mix of old and new writers.

## Risks and the checks that cover them

- **Lost interleaving.** The guarantee is one write syscall per line. Guard: a crate test
  starts several threads that each log distinct long lines to a pipe, reads the pipe, and
  asserts every line parses whole and carries exactly one producer's marker.
- **A test that stops asserting anything.** A capture wired to nothing returns an empty
  list and a count assertion on it passes vacuously. Guard: every capture-using test first
  asserts it captured at least the line it triggered, and a crate test proves the capture
  catches a line emitted through the production entry point and shows a removed log call
  making a reader test fail.
- **Cost of a disabled debug line in a hot loop.** The path is one array index and one
  relaxed load, no format call and no allocation. Guard: a crate test formats through a
  message type that fails if its formatting runs, and asserts a disabled call never does.
- **The worker child's lines.** The supervisor must not re-wrap them: the launch inherits
  stderr and adds no prefix, so the child's line appears as written. Guard: the oci-layout
  script runs the worker inside the container and asserts its usage-error prefix and usage
  line arrive verbatim in the container's stderr, and the worker's `cli.rs:203` test pins
  the device line in the new grammar.
- **A secret reaching a line.** The crate adds nothing by itself; the guards are the
  existing config refusals that never echo a value and `api-contracts.md:2055-2058`. A
  review rule for new call sites: pass a sentence, not a whole parsed object or URL.

## Decided here

- All of the human's 2026-12-09 decisions stand: the dependency-free `corvette-log` leaf
  crate, five levels with `info` default, the one line grammar with a five-column level and
  a nine-column component, `[log] level` with per-component keys, restart-required for now,
  no JSON output, no log shipper, quiet logs.
- Time of day is UTC; the start line carries the full date with program, version and commit.
- Sentences cap at 300 bytes with a word-boundary cut at 280 and a stated length; a
  newline in a message becomes a space.
- Fifteen components: `nvr`, `cameras`, `api`, `detect`, `worker`, `mqtt`, `rtsp`,
  `recorder`, `gate`, `staging`, `storage`, `scrub`, `index`, `events`, `serve`; camera
  names live in the sentence.
- Per-component levels resolve once at startup into one byte per component; changing a
  level is one store.
- The worker receives its level through one new `--log-level` flag from the supervisor;
  its usage text gains the flag, and the child's lines reach the parent's stderr unwrapped.
- Rate limiting: first occurrence warn, repeats counted, one summary line per 60-second
  window per component and camera.
- Command output (help text, `corvette-detect-tools` results, the worker's usage error)
  stays direct writes; every service line goes through the crate.
- Build order: crate, rtsp-client, restream, media-bridge, nvr plus worker and their
  readers together; each step builds and passes alone.

## Open questions

- Is the 60-second rate window right? What would answer it: one test window with a damaged
  stream while the events consumer and rtsp client run at `warn`, counting lines produced
  per minute at the default limit.
- Should `trace` lines compile out of release builds entirely, so a per-packet call costs
  nothing there? What would answer it: measuring the disabled-line cost in the rtsp
  depacketize loop on real footage; if one relaxed load is below noise, trace stays a
  runtime level.
- Whether the media bridge's own binary should keep its component vocabulary separate from
  the nvr's once the nvr embeds the bridge in-process: what would answer it is the first
  run of the bridge binary standing alone after migration, checking that `serve` and
  `recorder` lines read the same there as inside the nvr.
