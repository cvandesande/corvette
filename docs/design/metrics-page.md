# Metrics page

Status: built; the page, the sampler and the route exist. GitHub issue 36 tracks it.

## The question the page answers

A useful model keeps up with every camera on this hardware. The page leads with that
verdict, right now and over the last half hour, and puts CPU and memory underneath
as the reasons.

## What the reader sees

The page opens from the System section of the main page and is built for a phone held
in one hand, then widened for a desktop: one column on a phone, two on a tablet,
three on a desktop. Sections, top to bottom:

1. **Verdict.** One large figure: detector load, the share of time the detection worker
   spends busy. The words beside it carry the state with an icon: "Keeps up", "Tight",
   "Falls behind", and a line naming the model: "yolov9t-640 is busy 38 % of the time".
   Under the sentence a line names the detector: the device it runs on, beside the
   model name wherever the verdict sentence does not carry one. Under 50 % keeps up,
   50 to 85 % is tight, over 85 % falls behind. Frames dropped in at
   least three consecutive samples while load is over 50 % also set "Falls behind". One
   worker serves every camera, so load is the sum over all cameras and shows what the
   worker has left for another camera or a larger model. Under the detector line one
   figure carries request time for the last half hour: a typical value, the median of
   the per-sample means, beside the slowest request seen, both in whole milliseconds.
   The request time reads as two figures because it is nearly constant per request, so
   a history line would be a flat row of dots; a half hour with no request at all says
   "No requests in the last 30 minutes".
2. **Detector history.** A line of detector load percent for each sample over the last
   half hour, on a 0 to 100 axis, with faint reference lines at the verdict thresholds:
   the 50 % line reads "tight" and the 85 % line "falls behind", labelled in secondary
   ink. Load rises and falls with motion, so the history answers what one reading
   cannot: how often the half hour crossed a threshold. A sample with no load reading
   leaves a gap in the line.
3. **Cameras.** One row per camera in configuration order: name, a thin meter of the
   camera's share of worker time, frames per second in and processed, and frames
   dropped in the interval. A camera switched off shows "Off by choice" with its name
   and state, in its usual place.
4. **Host.** Meter rows each with a figure and a sparkline over the last half hour,
   in this order: "Container CPU" (cores the container used, of its core limit, or
   "N cores, no limit set" when the reply carries no limit), "Worker CPU" (cores the
   worker used, a plain "N cores" figure), carrying the note "part of the container's
   CPU", "Container memory" (the container's
   working set against its limit), then "Heap in use" carrying the note "memory the
   program is using" and "Heap freed, still held" carrying the note "freed memory the
   allocator has not returned to the system", then the card: "GPU load" and "GPU
   memory". When the allocator reports no figures, the two heap rows leave the card.
   The worker runs inside the NVR's container: its memory is the container's
   counter, so one memory row covers both, and the container's CPU already
   includes the worker, which is what the note says. Each GPU row carries the note
   "whole card, including video work": the load is the share of the interval the
   card spent busy, the mean of readings taken once a second, and the memory is
   the interval's last reading of video memory in use against the card's total.
   The figures cover every process using the card, ffmpeg included; when the host
   has several cards, the one with the largest total answers.
5. **Table view.** A "Show as table" switch gives every plotted number as text, for
   assistive software and for copying.

After a restart the charts start empty and fill from the first sample, and the time
axis begins there. A source missing on the machine shows "Not available on this
host" as text in place of the meter and its figures, never a zero.

## Art direction

One restrained system in the UI's own dark look, for a phone held in one hand and a
dark control room alike. The full build direction is kept with the plan.

- **Surface and ink.** The page uses the UI's own tokens: page `#101516`, card `#12191a`
  with a 12 px radius, hairline `#293233`, ink `#e8eeee`, and the UI's secondary ink.
  Gridlines are hairlines one step off the card; axes and baselines one step lighter.
- **One data hue.** Lines, sparklines and meter fills use teal `#3cb39b`, the UI accent
  stepped into the dark lightness band; it passes the palette validator on the card
  surface. Each chart plots one series, so the page needs no second hue.
- **Status colours belong to the verdict.** Good `#0aac23`, warning `#fbb315`,
  critical `#dc3c3d` appear on the verdict mark with an icon and a word beside them.
- **Type.** The UI's own sans-serif stack. The verdict figure is 56 px, weight 600,
  proportional numerals; columns of figures use tabular numerals. Section titles 15 px
  weight 600; row labels and values 14 px; axis and tooltip text 12 px. Units sit in
  secondary ink beside the number ("38 ms").
- **Marks.** Lines 2 px; the verdict threshold lines dashed one step off the gridlines,
  labelled in secondary ink; meters 8 px tall with a rounded end on a track of the same
  hue at 15 %; sparklines with a dot on the latest value; a 2 px surface gap between
  adjacent fills.
- **Motion.** Values change in place; the page has no motion.
- **Phone layout.** Touch targets are at least 44 px. The line chart takes the full
  width at 180 px height; touching it shows a crosshair and tooltip that stay until
  the next touch. Every reading works by touch.

## Chart forms, chosen per number

| Number | Form | Why |
|---|---|---|
| Does the worker keep up | Hero figure with a status word and icon | One headline answers the question |
| Detector load over time | Line with reference lines at the verdict thresholds | Change over time |
| Request time over the half hour | Figure: typical and slowest | The number is nearly constant; two figures carry it |
| A camera's share of worker time | Meter row | One ratio against a whole, many rows |
| CPU and memory now | Meter row | A ratio against a limit |
| CPU and memory recently | Sparkline under the meter | Trend only |
| Frames in, processed, dropped | Plain figures | Three counts read as figures |

## What is measured

| Figure | Source | State today |
|---|---|---|
| Time of one inference request | Worker timing around the inference call, returned in each reply | Exists in whole milliseconds, latest value only; the worker will return microseconds |
| Round trip and lock wait per request | Measured by the NVR around each request | Exists, latest value only |
| Detector load | Link occupancy: the sum of round-trip time over all cameras in an interval, in microseconds, divided by the interval and capped at 100 % | New: an accumulator that lives with the shared link, so a camera restart keeps it |
| Mean and slowest request per interval | Sum, count and maximum accumulated per camera as each request completes, read and reset by the sampler | New: needs an accumulator |
| Frames in, processed per camera | NVR one-second rates | Exists on the detection status route |
| Frames dropped per interval | Change in the cumulative dropped counter between samples; a counter that went back to zero (a camera switched off and on) counts from zero | Exists as a cumulative count |
| Model name | Measured and known inside the worker; the model name is the model file's stem without the format suffix | Logged only; the worker returns it in its health reply |
| CPU, memory of each container | cgroup `cpu.stat` microsecond delta over the interval; `memory.current` less `inactive_file` from `memory.stat` (the working set: reclaimable page cache is removed and the memory-backed staging volume stays, since it counts against the limit) | New reads |
| CPU limit | `cpu.max`; when it reads `max`, the online core count from `/proc/stat` | New reads |
| Worker CPU | `/proc/self/stat`, read by the worker and returned in its health reply | New read |
| Heap in use, heap freed held | The NVR process's own C allocator figures, `mallinfo2`: bytes handed out (`uordblks` plus `hblkhd`) and bytes freed into the allocator and kept from the system (`fordblks`), every arena included | New read |
| GPU load | `gpu_busy_percent` from the card's own driver files under `/sys/class/drm/card*/device`, read once a second; the sample reports the mean of the interval's readings that parsed | New reads |
| GPU memory | `mem_info_vram_used` and `mem_info_vram_total` from the same files; the sample reports the interval's last reading, in MiB rounded down | New reads |

One request is one region sent to the worker, and a frame sends zero or several, so
the page speaks of requests and uses detector load for the verdict. Reading
`/proc/<pid>` of another container needs a shared process namespace the pod does not
set, so each container reads its own figures. In the two-container layout the worker
returns its own CPU and memory readings and its model name in its health reply, and
the NVR reads its own; when the NVR starts the worker as a child, the NVR container's
figures include the worker and the page shows one row. Reads are plain file reads
inside each process, once per sample. The two heap figures tell how much of the
process's memory the program is using and how much is freed memory the allocator is
holding back, so a growing figure on a healthy system says the allocator is keeping
memory rather than the program needing it.

The same figures also leave the pod on the detection service's status socket as a
Prometheus text feed; "The detection service publishes metrics to local collectors" in
`api-contracts.md` names each metric and states its units and rules.

## Wire change

The health reply today carries an id and nothing else, and the rows reply carries
`worker_ms` as whole milliseconds. This work moves the detection protocol to the next
version: the rows reply carries the request time in microseconds (the detection status
route keeps publishing milliseconds by converting), and the health reply carries the
worker's CPU and memory readings and its model name. The NVR gains a health
request that the sampler sends through the shared link's lock, so it queues behind
inference; its own time is excluded from detector load. The worker serves one connection at
a time, and sending health over that link removes the need for a second socket. The same
change corrects the socket section of `detection.md` to a single serving socket.

## What is kept

One sampler task in the NVR wakes every 10 seconds, takes the accumulated request
figures, reads the host figures, and pushes one sample into an in-memory ring. The
ring holds 180 samples of 10 seconds, which is 30 minutes.

A sample holds, as 4-byte numbers: detector load, the sum and count of request times, the
slowest request, the card's load and video memory, the host figures of each container (CPU
and memory), and per camera its
share of worker time and its frames in, processed and dropped. The ring takes 180 x
(28 + 8 a container + 16 a camera) bytes: about 31 KB for eight cameras and two
containers, and about 2.9 KB more for each camera. Memory is stored in MiB, shares to
0.1 %, and times in whole microseconds. A sample with no load reading leaves a gap in
the line. A restart empties the ring; the page then shows what has been collected
since. The verdict and its dropped-frames rule read the ring.

## Contract

`GET /corvette/api/v1/performance` takes no query parameters; an unknown query parameter
answers `400` `bad_request` naming it, like the other query routes. It answers the
current reading and the ring in one reply: `now` (the verdict, the model name and the
latest sample), `series` (the ring's samples oldest first, as one array per field, with
the interval in seconds: 10), and `sources` (for each host source, whether the machine
provides it). A missing figure is omitted and named in `sources`. The camera list
follows the same visibility rule as the detection status route: each caller sees the
cameras their role allows, and a switched-off camera appears with its name and state
only, in its usual place. The reply holds figures and names. The page polls every 10
seconds while visible, and the whole-reply form keeps the route stateless. The route is
specified in `docs/design/api-contracts.md`, in "The detection service reports performance
figures".

## Decided here

- The verdict is detector load, with the thresholds above and a dropped-frames override.
- A 10-second ring over 30 minutes, in memory and empty after a restart. No disk table.
- A longer range can be added later as a `range=` parameter without breaking readers.
- One data hue; status colours on the verdict.
- Detector load is the half-hour line; request time is a figure of typical and
  slowest (human decision, 2026-12-13).
- Each container reports its own figures; the worker sends its figures over the
  existing socket.
- The card is shown whole, from its own driver files: load is the mean of the
  one-second `gpu_busy_percent` readings of the interval, video memory is the
  interval's last reading, and when the host has several cards the one with the
  largest total answers (human decision, 2026-12-12).

## For the human gate

The human answered on 2026-12-09: show the current reading with a time chart, start
empty after a restart, no disk table. On 2026-12-12 the human approved the trim back to
exactly that decision: the 24-hour tier, the range switch and the GPU breakdown were
later additions and are removed.
