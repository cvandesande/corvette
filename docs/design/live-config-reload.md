# Live configuration reload

Status: stage one approved at the human gate on 2026-12-15 (three keys, apply route as
the only trigger); unbuilt; GitHub issue 46 tracks it. It amends two contract statements
for the detection settings named below: "Every configuration change takes effect at the next
service restart" (decided 2026-11-20, `api-contracts.md:2405`) and "takes effect only as
a whole" (`:2428`).

## The problem

Every configuration change restarts the pod, and recording and detection stop until it
is back. The common change is tuning one camera's detection: a confirm threshold, an
area, a frame rate. The apply route writes the file and answers `restart_required` for
every path. Operators edit the file, and the service reads it at start.

## What shipped since the decision of 2026-11-20

The decision followed three review failures of a first live-replacement design: a
producer stalled on its source with no joiner, a back-off sleep outside the stop bound,
and a replacement that left a camera without detection while the answer claimed the
old configuration still ran. A stopper now ends a stalled decode child, the back-off
wait wakes on stop, and stops are bounded (15 seconds in detection). The third
failure is a property the new path states in terms it can keep.

## Scope: stage one

Stage one changes the detection settings of a camera that exists, and only the keys
that only the detection service consumes: `confirm_threshold`, `area.*` and `fps`.
Reads of these keys sit under `detect/`; `fps` sets only the detection service's own
decode child, and the strip writer gates its own picture rate.

Each other key stays restart-only for a stated reason:

- `decode`, `render_node`: they also drive the strip writer's pictures and the live-window
  stills.
- `width`, `height`: the API camera list holds the startup size.
- `source.*`: a changed address has no success test (the RTSP client redials with
  back-off forever, so a wrong address looks like a start that worked), and adding or
  removing `main` or `sub` changes the registrations the process holds.
- `name`: it keys index rows, directories, retained topics and the state file.
- `enabled`: the state file outranks the file's value, and the switch is live already.
- Shared settings (binds, worker socket, labels, deadline, MQTT, storage, access, web,
  retention): they are restart-only, and keeping retention there leaves one fewer way
  to delete the wrong footage.

Stage two (a changed stream address, camera add and remove, and the keys above that
need a success test or a new registration) gets its own design after stage one has run.

## How a change applies

1. The apply route validates, checks the revision, writes the file and answers. For
   a change of only stage-one keys the answer is `accepted` and names the cameras;
   every other path stays `restart_required`. The answer returns at once, because the
   relay to the detection service allows four seconds.
2. `classify` returns per path `live` for the three stage-one keys and
   `restart_required` for the rest. It compares the three keys against the saved file
   and also against the running recipe, so sending the same keys again after a failed
   replace is a change and tries again.
3. The detection service replaces the camera's three settings. It takes the camera's
   toggle lock, builds the new plan first (every other key, `width` and `height`
   included, stays as the process started; the three keys come from the saved file read under the apply lock),
   and only then stops the camera's detection threads and starts them from the new
   plan. The swap leaves the camera's entry `Live`, so the enabled snapshot, the state
   file, the bridge and MQTT see no switch. One replace runs per camera at a time.
4. A replace checks the service's closing flag before it starts and again after the
   stop. A shutdown that arrives mid-replace waits at most one stop bound, as it does
   for any stop.
5. `GET /corvette/api/v1/detection/status` gives each camera entry, switched off or
   running, a `settings` object: `{"state": "current" | "pending" | "failed",
   "reason": "..."}`, with `applying` shown during a replace. `pending` means the saved
   three keys differ from the running ones, computed at each status read from the
   running recipe and the saved file; `failed` carries the reason of the last failed
   replace, the same text the service logs, and takes precedence over `pending`. The
   `accepted` answer body is `{"status": "accepted", "revision": "...", "cameras":
   ["front"], "restart_required": []}`: `revision` is the token for the next `If-Match`
   and `restart_required` lists any paths of the same apply outside stage one.
   `running_revision` keeps its meaning, the revision loaded at start.

## What a replace affects

The swap ends the camera's open track lines and empties its frame ring, the effects of
the stop that `mark_stopped` performs. `alive` reads unavailable for the gap and the
bridge records the gap as lost coverage. An open review stays open and closes at its
cutoff. Recording, the live window, retained MQTT topics and the state file are
untouched. When recording is gated by detection and the camera's `when_detection_down`
is `drop`, the staged pieces covering the gap that no review or motion row matches are
dropped; a camera set to `keep` loses none.

## When a replace fails

The plan is built before anything stops, so a plan error changes nothing:

- **The plan does not build:** the camera keeps running its old settings, `settings`
  reads `failed` with the reason.
- **The threads do not start from the new plan:** the previous recipe starts and
  `settings` reads `failed`.
- **Nothing can start** (the previous recipe also fails, or the stop times out): the
  slot enters a third state, switched on and detection stopped. Every consumer of the
  switch (the enabled snapshot, the state file, the bridge, MQTT, the API's `enabled`)
  still reads the camera as on, because the operator's switch is unchanged; detection
  status reports the camera `failed` with zero rates and the reason, so the health line
  reads "No picture since" the time of the failure instead of the old runner's last healthy rate, and `settings`
  reads `failed`.
  Recording continues, and the camera follows its `when_detection_down` policy exactly
  as for any detection outage. A switch off ends the state, a switch on starts the
  camera from its current recipe, and an apply of working settings replaces from it. In
  the UI and Home Assistant the camera reads on, so the recovery there is a switch off
  and on.

The state adds two changes to the slot in `enabled.rs`: a switch off from a slot
without threads sends its switch event and ends the state, and the switch-on shortcut
"already in the asked state" tests whether threads exist before it returns.

The camera's toggle lock is held for the whole replace: a stop of up to 15 seconds, a
start of up to 10, and a start of the previous recipe of up to 10, which is 35 seconds
in the worst case. A switch for that camera waits behind it and then runs its own stop
of up to 15 seconds, 50 seconds in all; a switch queued ahead of the replace adds its
own time to that figure. These figures assume the default stop bound of 15
seconds; the limits follow the configured bound. The build raises the switch relay's
limit from 20 to 60 seconds and the API's whole-connection bound above it, and the contract
states both. One replace runs per camera at a time. The apply route sets the camera's
replace flag under the apply lock when it spawns the replace, and clears it when the
replace ends. An apply that arrives while a flag is set is refused whole, before any
write, with a 409 problem-details body coded `replace_in_progress` that names the busy
cameras; the client retries with the same revision once `settings` leaves `applying`.
At most one replace is ever ahead of a switch. A switch from MQTT waits behind a replace on the control
worker that serves every camera's switch.

A camera that is switched off takes the new three keys into its stored recipe and
starts with them at its next on; its `settings` is `current`.

## What must be built

- A replace operation in `detect/enabled.rs`: a recipe replaceable per slot, a thread
  swap that holds the entry `Live`, the rollback and the three failure outcomes.
- `classify` per key in `detect/config_change.rs`, and `config_routes.rs` returning the
  new answer shape.
- `settings` on the detection status entries (running and switched off), the swap that
  leaves the entry `Live` and calls `mark_stopped`, the start from a prebuilt plan,
  the third slot state with the two `enabled.rs` changes, the `failed` definition at
  `api-contracts.md:1988-1991`, the relay limit and the connection bound
  (`api-contracts.md:564-566`), and the `replace_in_progress` code (the list at `api-contracts.md:780-790`, and
  the identical-content rule at `:2214`).
- The contract text of the old rule: `api-contracts.md` at the section intro
  (`:2177-2182`), the `running_revision` definition (`:2007-2009`), the apply answer
  (`:2196-2210`, `:2345-2348`), the restart-required sections (`:2403-2446`,
  `:2461-2465`, `:2503-2508`, `:2545-2560`), the detection status entry list
  (`:1984-2010`), the `off` and `enabled: false` rules (`:1988`, `:2268-2269`), the
  switch relay limit, and the MQTT table (`:2850`);
  `architecture.md:83-85`; the doc comments in `config_change.rs` and `enabled.rs`. The
  MCP tools that report restart-required follow the answer shape.

About ten to fourteen files. Risk class Critical, because the replace stops and starts
the detection threads of a camera on the recording gate's path.

## The operator's view

No page edits configuration today, so the view is the file and the status route: after
an apply, `settings` shows `current`, or `failed` with the reason. A later page shows
it in one line: "front: applied", "yard: kept previous settings (the new settings did
not start)".

## Decided here

- Stage one is the three detection keys of an existing camera; the other keys stay
  restart-only until their own design.
- The replace swaps threads while the camera stays `Live`, inside the detection
  service; a successful replace has no bridge, MQTT, state-file or review effect.
- Success is a plan built and threads spawned; the camera's later state is its ordinary
  health.
- The answer is immediate; the outcome is a status field.

## For the human gate

- Whether stage one is worth building as scoped, or whether the first build should be
  the larger stage two that adds a changed stream address and camera add and remove.
- The trigger is the apply route only. A file edit, which is how operators change
  settings today, still waits for a restart; watching the file is a separate build.
