# Metrics page

Status: design for the human gate; unbuilt. GitHub issue 36 tracks it.

## The question the page answers

A useful model keeps up with every camera on this hardware. The page leads with that
verdict, right now and over the last half hour, and puts CPU, GPU and memory
underneath as the reasons.

## What the reader sees

The page opens from the System section of the main page and is built for a phone held
in one hand, then widened for a desktop: one column on a phone, two on a tablet,
three on a desktop. Sections, top to bottom:

1. **Verdict.** One large figure: worker load, the share of time the detection worker
   spends busy. The words beside it carry the state with an icon: "Keeps up",
   "Tight", "Falls behind", and a line naming the model: "yolov9t-640 is busy 38 % of
   the time", with the model's load time in the page's footer. Under 50 % keeps up, 50 to 85 % is tight, over 85 % falls behind. Frames
   dropped in at least three consecutive samples while load is over 50 % also set
   "Falls behind". One worker serves every camera, so load is the sum over all
   cameras and shows what the worker has left for another camera or a larger model.
2. **Inference time.** A line over the last 30 minutes of the mean time of one
   inference request per interval, with the slowest request of the interval as a
   light band above it. The line answers whether requests are quick; the verdict
   answers whether the worker has headroom.
3. **Cameras.** One row per camera in configuration order: name, a thin meter of the
   camera's share of worker time, frames per second in and processed, and frames
   dropped in the interval. A camera switched off shows "Off by choice" with its name
   and state, in its usual place.
4. **Host.** Meter rows each with a figure and a 30-minute sparkline: CPU (cores in
   use, of the core count), memory (working set against its limit), and Corvette's
   GPU time (busy share per engine, plus video memory). Each container has its own row in the two-container layout; one row covers both when
   the worker is the NVR's child.
5. **Table view.** A "Show as table" switch gives every plotted number as text, for
   assistive software and for copying.

A source missing on the machine shows "Not available on this hardware" as text in
place of the meter.

## Art direction

One restrained system, light and dark, tuned for a dark control room as much as for a
phone in daylight.

- **Surface and ink.** Light surface `#ffffff`, ink `#191919`, secondary ink
  `#666666`; dark surface `#191919`, ink `#efefef`, secondary `#9c9c9c`. Cards sit one
  step off the page with a 12 px radius. Gridlines are hairlines in `#e7e7e7` (light)
  and `#303030` (dark); axes and baselines `#c2c2c2` and `#474747`.
- **One data hue.** Lines and meter fills use the reference blue (`#257de0` light,
  `#338ced` dark): utilisation is magnitude, so one hue carries it. Orange
  (`#f47230`, `#e76624`) and aqua (`#00b894`, `#00a888`) tell series apart in the one
  chart that needs it, the worker's CPU against the NVR's; the three pass the palette
  validator in both modes, with the light-mode contrast relief met by direct labels
  and the table view.
- **Status colours belong to the verdict.** Good `#0aac23`, warning `#fbb315`,
  critical `#dc3c3d` appear on the verdict mark with an icon and a word beside them.
- **Type.** The system sans-serif stack. The verdict figure is 56 px, weight 600,
  proportional numerals; columns of figures use tabular numerals. Section titles 15 px
  weight 600; row labels and values 14 px; axis and tooltip text 12 px. Units sit in
  secondary ink beside the number ("38 ms").
- **Marks.** Lines 2 px; the slowest-request band at 15 % of the line hue; meters 8 px
  tall with a rounded end on a track of the same hue at 15 %; sparklines with a dot on
  the latest value; a 2 px surface gap between adjacent fills.
- **Motion.** Values change in place; the page has no motion.
- **Phone layout.** Touch targets are at least 44 px. The line chart takes the full
  width at 180 px height; touching it shows a crosshair and tooltip that stay until
  the next touch. Every reading works by touch.

## Chart forms, chosen per number

| Number | Form | Why |
|---|---|---|
| Does the worker keep up | Hero figure with a status word and icon | One headline answers the question |
| Request time over time | Line with a slowest-request band | Change over time |
| A camera's share of worker time | Meter row | One ratio against a whole, many rows |
| CPU, memory, GPU now | Meter row | A ratio against a limit |
| CPU, memory, GPU recently | Sparkline under the meter | Trend only |
| Frames in, processed, dropped | Plain figures | Three counts read as figures |

## What is measured

| Figure | Source | State today |
|---|---|---|
| Time of one inference request | Worker timing around the inference call, returned in each reply | Exists in whole milliseconds, latest value only; the worker will return microseconds |
| Round trip and lock wait per request | Measured by the NVR around each request | Exists, latest value only |
| Worker load | Link occupancy: the sum of round-trip time over all cameras in an interval, in microseconds, divided by the interval and capped at 100 % | New: an accumulator that lives with the shared link, so a camera restart keeps it |
| Mean and slowest request per interval | Sum, count and maximum accumulated per camera as each request completes, read and reset by the sampler | New: needs an accumulator |
| Frames in, processed per camera | NVR one-second rates | Exists on the detection status route |
| Frames dropped per interval | Change in the cumulative dropped counter between samples; a counter that went back to zero (a camera switched off and on) counts from zero | Exists as a cumulative count |
| Model name and load time | Measured and known inside the worker; the model name is the model file's stem without the format suffix | Logged only; the worker returns both in its health reply |
| CPU, memory of each container | cgroup `cpu.stat` microsecond delta over the interval; `memory.current` less `inactive_file` from `memory.stat` (the working set: reclaimable page cache is removed and the memory-backed staging volume stays, since it counts against the limit) | New reads |
| CPU limit | `cpu.max`; when it reads `max`, the online core count from `/proc/stat` | New reads |
| Worker CPU, GPU time and video memory | `/proc/self/stat` and the worker's DRM `fdinfo`, with the NVR reading the `fdinfo` of the decoder processes it starts (`drm-engine-*` nanosecond deltas, each `drm-client-id` counted once, one share per engine against the interval and the engine's `drm-engine-capacity-*`), plus the `mem_info_vram_*` files of the card the worker uses, on drivers that provide them (amdgpu today) | New reads |

One request is one region sent to the worker, and a frame sends zero or several, so
the page speaks of requests and uses worker load for the verdict. Reading
`/proc/<pid>` or `fdinfo` of another container needs a shared process namespace the
pod does not set, so each container reads its own figures. In the two-container
layout the worker returns its own CPU, memory and GPU readings, its model name and
its load time in its health reply, and the NVR reads its own; when the NVR starts the
worker as a child, the NVR container's figures include the worker and the page shows
one row. The GPU row reads "Corvette's GPU time", the share of each engine that
Corvette's processes use. Reads are plain file reads inside each process, once per
sample.

## Wire change

The health reply today carries an id and nothing else, and the rows reply carries
`worker_ms` as whole milliseconds. This work moves the detection protocol to the next
version: the rows reply carries the request time in microseconds (the detection status route keeps publishing milliseconds by converting), and the health reply
carries the worker's CPU, memory and GPU readings, model name and load time. The NVR
gains a health request that the sampler sends through the shared link's lock, so it
queues behind inference; its own time is excluded from worker load. The worker serves
one connection at a time, and sending health over that link removes the need for a second socket. The same change corrects the
socket section of `detection.md`, which today describes a separate health socket.

## What is kept

One sampler task in the NVR wakes every 10 seconds, takes the accumulated request
figures, reads the host figures, and pushes one sample into an in-memory ring of 180
slots, which is 30 minutes and well under 100 KB. A restart empties the ring; the page
then shows what has been collected since, with the time axis starting at the first
sample. A table in the recording index holding days of history is a later addition
that leaves the route unchanged.

## Contract

`GET /corvette/api/v1/performance` answers the current reading and the ring in one
reply: `now` (the verdict, the model name and the latest sample), `series` (samples
oldest first, with the interval in seconds), and `sources` (for each host source,
whether the machine provides it). A missing figure is omitted and named in `sources`.
The camera list follows the same visibility rule as the detection status route: each
caller sees the cameras their role allows, and a switched-off camera appears with its
name and state only, in its usual place. The reply holds figures and names. The page polls every 10 seconds while visible. The
route enters `docs/design/api-contracts.md` when the design is accepted.

## Decided here

- The verdict is worker load, with the thresholds above and a dropped-frames override.
- A 10-second sample over 30 minutes, kept in memory; disk history later.
- One data hue; status colours on the verdict.
- Each container reports its own figures; the worker sends its figures over the
  existing socket.
- GPU time comes from per-process engine times, which any driver can fill through the
  DRM interface.

## For the human gate

- Whether the page should answer "was it too slow last night" now. That adds a table
  to the recording index and a schema change; this design leaves it for later.
