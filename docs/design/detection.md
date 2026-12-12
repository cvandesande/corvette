# Detection

Corvette detects objects with two cooperating processes: an inference worker
that owns the GPU, and a detection service that owns everything stateful. This
document states the boundary between them, who owns what, the rules both sides
keep and the decisions behind that shape.

Every value (sizes, thresholds, timeouts, exit codes, flags) has one owner in
the code or its tests. This document names the owner and leaves the value
there; [Where each fact lives](#where-each-fact-lives) lists them.

This document describes the target. Per-component status lives in
[issue #6][detection-issue] and the [roadmap][roadmap]. The wider system is in
[Architecture](architecture.md).

## Shape

```mermaid
flowchart TB
    cam["Camera"] --> bridge["Media bridge<br/>RTSP restream"]
    seg["Recorded segment<br/>replay"]

    subgraph svc["Detection service"]
        ingest["Ingest<br/>one ffmpeg child per camera"]
        stages["Motion, regions,<br/>filters, merge"]
        track["Tracker, zones,<br/>stationary state"]
        ingest --> stages --> track
    end

    subgraph wrk["Inference worker"]
        serve["Serving socket<br/>one request at a time"]
        engine["ncnn engine, decode, NMS<br/>holds the GPU"]
        serve --> engine
    end

    bridge --> ingest
    seg --> ingest
    stages <-->|"crops and deadlines, rows or errors"| serve
    track --> api["API server<br/>read-only Corvette routes"]
    kubelet["Kubelet"] -->|"liveness probe"| svc
    kubelet -.->|"restarts the container"| svc
    svc -->|"supervises, restarts on exit"| wrk
```

**The inference worker** is one process. It owns the ncnn Vulkan device, loads
the model once, runs one request at a time, decodes the network output (score
gate, box conversion, non-maximum suppression) and returns rows. Its state is
the loaded model and its sockets, so a restart costs the request in flight. It
ends itself on an engine failure, which it reports as a lost device, or when a
request outlives its deadline, because ncnn's Vulkan instance is process-wide
and a new device needs a new process.

**The detection service** owns the camera-facing and stateful work: one ffmpeg
child per camera, motion, regions, filters and merge, the tracker, zones and
stationary state. One code path reads a live restream or a recorded segment,
and the pipeline's clock is the frame timestamp, so a replay follows the same
rules as a live run. The service publishes tracked objects and its own health
as read-only Corvette routes that the API server relays. Their shapes are
recorded in [API and media contracts](api-contracts.md) when the routes are
specified.

## The socket boundary

The worker serves one local socket, the serving socket. The detection service
sends every request there, health included, and the worker takes one
connection at a time and one request at a time, so a health request queues
behind the inference in flight. A health reply carries the worker's own
figures: cpu time in microseconds, current working-set memory, the memory
limit, the model name and the device name. A figure the machine does not
provide travels as
`u64::MAX`, and the reader treats it as missing.

The bytes on the socket are defined once, in `corvette-detect-proto`: a
versioned header, then a body. Requests ask for decoded rows (production), the
raw network output (parity measurement) or health, and each carries its caller's
deadline. A failure travels as a typed error reply. The crate holds pure encode
and decode functions; the worker and its client own the read and write loops.

The detection service starts without waiting for the worker and reports
`inference_unavailable` until the worker answers.

## Event feed

The service streams each camera's track events, motion ticks and an alive line once per
camera per second to the recorder over the service's local ipc socket
(`GET /corvette/api/v1/events`). Every line ends with a per-camera line sequence number,
and the alive line carries the produced and processed frame counters and the skipped span
of its second, so a consumer can prove that detection processed a given time span before
it relies on that proof; gated recording drops staged footage only over proved spans, and
only a `when_detection_down = "drop"` camera ever drops unproved footage, once its grace
ends. Start and end lines survive the subscriber queue's soft bound; updates, motion ticks
and alive lines are the droppable kinds, so a sequence gap never hides an event's
existence. The line format and
the recorder's use of the proof are one contract, recorded in
[API and media contracts](api-contracts.md) ("The detection service streams an event
feed", "Gated recording holds undecided footage in memory").

## Worker lifecycle

```mermaid
stateDiagram-v2
    direction LR
    [*] --> Starting
    Starting --> Serving: model loaded, serving socket claimed
    Starting --> Exited: startup failure
    Serving --> Exited: device lost
    Serving --> Exited: serving socket fails
    Serving --> Exited: deadline overrun
    Serving --> Exited: service shutdown
    Exited --> Starting: service restarts the worker with back-off
    Exited --> Starting: kubelet restart
```

- **Startup order.** Device, model, serving socket, then a ready line.
- **Socket files.** Any socket file at a socket path is replaced, so a file left
  by an earlier run does not block a restart. Any other kind of file at a socket
  path stops startup and stays untouched.
- **Fatal paths.** An engine failure (reported as a lost device) and a deadline
  overrun each end the process with their own exit code. One function, `fatal`,
  takes the exit action as a `Terminator`; the process-exit implementation of
  that trait is the only call of process exit. The crate's tests record the code
  through a recording `Terminator`, and the end-to-end tests of the binary
  observe the real exit. Every other end of the process returns a status from
  `main`: help, usage, startup failure and a failed serving socket.
- **Deadlines.** Each inference request carries a deadline. The operator-set cap
  bounds it, and a watchdog thread enforces the result. A health request carries
  a deadline field that the worker does not use.
- **Liveness.** The container's probes run the service's probe mode:
  `corvette-detect-service --probe --socket PATH` exits `0` on HTTP `200` for
  the status route. Worker liveness rests on process exit plus the watchdog:
  the supervisor sees a worker exit as a child exit and restarts it. A worker
  hung inside an engine call ends in the watchdog's exit. A worker hung
  outside an engine call makes each camera's inference request time out, and
  the status body then shows `inference_unavailable`
  (`camera_runner.rs:187-189`); nothing restarts that worker and the probe
  still answers `200`.
- **Restart.** The detection service spawns the worker under `Supervised` and
  restarts it with the `DEFAULT_POLICY` back-off after an exit; the container
  keeps running across the worker's restart. The status body reports
  `worker_state` and `worker_restarts`.

## Rules both sides keep

| Rule | Enforced by |
|---|---|
| `unsafe` code lives in `ncnn-sys` and `corvette-ncnn`; every other detection crate forbids it | the compiler: `#![forbid(unsafe_code)]` in each crate root |
| ncnn runs in full precision; the half-precision options are set in one function | `configure_options` in `corvette-ncnn`; `fixture_loads_with_declared_blobs_and_fp32_options` reads the options back |
| The protocol's sizes match the decoder's | a compile-time assertion in the worker's crate root |
| A malformed frame is refused and never served as a request: an unknown version, an unknown kind byte or an oversize length from its header alone, before any body is allocated; a wrong length or a wrong direction by the decoder, after a body no larger than the maximum is read; a frame cut short on the wire ends the connection | `corvette-detect-proto` tests (`malformed.rs`) |
| A failed inference is an error value on every path, and no path turns it into an empty detection list | worker tests, for example `an_engine_failure_answers_device_lost_and_ends_the_server` |
| One call of process exit serves every fatal path; ordinary exits return a status from `main` | review of each change that touches `fatal.rs` or adds a `process::exit` |
| The protocol and decoder crates read no clock and perform no I/O | review of each change to those crates |

The checks named are those of the crates that exist. A rule that binds the
detection service gains its check when that crate is written. A rule enforced
by review is a candidate for a mechanical check; the strongest form of each rule
is the compiler or a test.

## Decisions of record

Adopted 2026-11-08 at the design gate for issue #6, under the human's
delegation, except a decision that names its own date and adopter.

- **Process split.** Adopted 2026-11-16 by the human, "for now"; extended
  2026-11-20. The design is three concerns: serving (Corvette's API and UI),
  media (transport) and detection. A container runtime — the kubelet on
  Kubernetes — supervises the containers. The detection container's main
  process is `corvette-detect-service`; it runs `corvette-detect-worker` as
  its supervised child and one `ffmpeg` decode child per camera, each decode
  child supervised by that camera's source. A worker exit restarts the worker
  inside the container. Today's code decodes on CPU, and GPU decode joins
  where the user chooses it; that path stays open design in [Open](#open).
- **Detection configuration.** Corvette owns its detection configuration file.
  A converter seeds it once from a snapshot of the current backing's resolved
  configuration (Frigate), and the file is Corvette's from then on. Comparison
  runs then test the code, and a transcription error cannot pass for a
  detection difference.
- **Equivalence is behavioural.** The pipeline keeps the stages and their order
  and takes constants from the current backing's source. Agreement is judged at
  the level of events, replayed from recorded sub-stream footage against the
  events the current backing produced for the same hours. The first comparison
  produces the numbers and the human sets the thresholds from them.
- **Public surface.** The detection service serves read-only routes on a local
  socket, and the API server relays them under `/corvette/api/v1/`. The API
  server stays the single public door.
- **Decode is the user's choice** (the human, 2026-11-09). CPU decode is
  acceptable where ffmpeg's decoders can use the host's vector instructions,
  which is expected to take little CPU and leave it for other work; the
  CPU-decode measurement on recorded footage tests that expectation and is
  tracked in [issue #6][detection-issue]. Where the GPU is faster and has
  capacity, GPU decode is used too. The choice is the user's: Corvette checks
  which vector instructions the host supports and presents the user with
  configuration options for decode.
- **The decode keys in the camera file.** A camera sets `decode` to `"cpu"` or
  `"vaapi"`; an absent key means `"cpu"`. The vaapi arm decodes and scales on
  the GPU at the render node the camera names with `render_node`, defaulting to
  `/dev/dri/renderD128`. After `hwdownload` the chain applies on the CPU the
  same gamma step the CPU arm applies, so each arm hands the pipeline the same
  `yuv420p` frames at the camera's size and rate. The runtime image ships
  `mesa-va-drivers`; the pod environment names the driver
  (`LIBVA_DRIVER_NAME=radeonsi`).
- **The objects table in the camera file.** `[cameras.<camera>.objects] track`
  lists the class names the camera tracks: lower-case slugs, no duplicates; an
  absent table means `["person"]`. Like every camera key, a changed track list
  takes effect at the next restart. The camera's Home Assistant occupancy sensor
  follows `review.alert_labels`, so a tracked animal reaches Home Assistant on
  the events topic while occupancy marks the alert classes.

## Open

- **The GPU decode path.** The vaapi arm is built and one camera selects it
  with its `decode` key. This item keeps open where the arm's ffmpeg children
  and the pod's GPU claim sit together: the claim today sits on one container,
  the current backing's, and GPU decode was placed inside the detection
  container, which holds the worker and the ffmpeg children together.

## Where each fact lives

| Fact | Owner |
|---|---|
| Frame layout, kinds, error codes, size limits | `corvette-detect-proto` (crate root constants, `header.rs`, `request.rs`, `reply.rs`) and its tests |
| Model input geometry | `corvette-yolo` (crate root constants) |
| Model output geometry, score gate, NMS threshold, maximum rows | `corvette-yolo` (`decode.rs` constants) |
| Fatal reasons and their exit codes | `FatalReason` and the `EXIT_*` constants in `corvette-detect-worker/src/fatal.rs` |
| Flags, startup and usage exit codes | the `USAGE` text and the `EXIT_*` constants in `corvette-detect-worker/src/main.rs`; `tests/cli.rs` checks the behaviour |
| Request deadline rule and cap | `serve` in `corvette-detect-worker/src/serve.rs` and its deadline tests |
| Event feed line format: kinds, alive fields, per-camera sequence | `corvette-detect-proto` (`track_events.rs`); the alive lines become proof in `crates/corvette-media-bridge/src/event_consumer.rs` and `coverage.rs`, and the gate decides with it in `gate.rs` |
| ncnn option settings | `configure_options` in `corvette-ncnn/src/net.rs` |
| Service flags, probe mode and exit codes | the `USAGE` text and `EXIT_*` constants in `crates/corvette-nvr/src/detect_service.rs`; `tests/args.rs` and `tests/service.rs` check the behaviour |
| Worker restart back-off | `DEFAULT_POLICY` in `crates/corvette-nvr/src/detect/backoff.rs` |
| Route shapes | [API and media contracts](api-contracts.md), once the routes are specified |
| Status and open work | [issue #6][detection-issue] |

## Changing this document

Change it when a boundary, a rule or a decision changes, with the human's
approval for a decision. A changed value changes the code and its tests, and
this document keeps pointing at the owner. When a rule gains a compiler check
or a test, update its row in [Rules both sides keep](#rules-both-sides-keep).

[detection-issue]: https://github.com/cvandesande/corvette/issues/6
[roadmap]: https://github.com/cvandesande/corvette/issues/1
