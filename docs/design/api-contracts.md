# API and media contracts

These contracts define the server behavior Corvette's UI and retained nginx
components may depend on. Frigate incompatibilities and implementation work are
tracked in the relevant GitHub issue; this document records the intended
Corvette behavior.

## Media availability is explicit

A review record can outlive its thumbnail, snapshot, or recording, and every
asset can have a different retention policy. Corvette reports thumbnail,
snapshot, and playable-clip availability as independent current capabilities.
An available clip includes its playback URL. A review's snapshot capability is
the review's stored picture of "A review's picture is a boxed detection
frame", and its availability is issued as `media.snapshot` by "Reviews list
through `/corvette/api/v1/events`".

Clients do not synthesize media URLs from review identifiers or timestamps,
infer video availability from the presence of a review, or discover
availability by assigning a URL and interpreting a failed media load.

Frigate demonstrates why this is necessary: a deployment can retain and play a
review's recording by camera and timestamp while rejecting the same review at
`/api/review/{id}/clip.mp4`. Newer Frigate source adds that route, making its
presence version-dependent as well as retention-dependent.

## Activity is one explicit resource

Review decisions and sampled motion are different source records. Frigate's
`/api/review` classifies alerts and detections, while
`/api/review/activity/motion` samples significant motion from recording
metadata. Corvette exposes a unified activity model while preserving whether an
entry is a review decision or a sampled motion interval.

A motion timestamp identifies the start of a sampling bucket, not an exact
retained frame. Media for motion activity is addressed as a range because a
point timestamp can fall in a recording gap even when its bucket contains
playable footage. The server issues the link for such a range through the
range-link route, `GET /corvette/api/v1/clip-link`.

## Ranges use half-open overlap

Every activity query uses half-open `[after, before)` bounds. A review belongs to
the range when it overlaps it: it starts before `before`, and it is ongoing, ends
after `after`, or starts at or after `after`. The last clause keeps a zero-length
review that sits exactly on a boundary in the later range. A review that crosses a
boundary appears in both adjacent ranges with the same `id`, and clients
deduplicate by `id`. A motion bucket belongs to the range that contains its start
(see "Motion aggregation stays server-side"), so each bucket lies in exactly one of
two adjacent ranges. Adjacent ranges therefore cover the timeline without dropping
a record at a boundary.

This deliberately differs from Frigate's two activity endpoints:

- `/api/review` uses overlap: `start_time < before` and an absent `end_time` or
  `end_time > after`.
- `/api/review/activity/motion` uses strict containment:
  `start_time > after` and `end_time < before`.

Strict containment drops a recording row that straddles midnight from both
adjacent day queries. Corvette does not preserve that behavior.

Default ranges are resolved for each request. Frigate's
`/api/{camera}/recordings` declares timestamp expressions as Python default
arguments, freezing them when the module is imported. Corvette either computes
a default at request time or rejects an unbounded query.

## Motion aggregation stays server-side

Frigate loads matching recording rows into pandas, resamples them into buckets,
and normalizes each hour. Corvette replaces that per-request dataframe with an
ordered database query and a bounded-memory reduction. SQL filters and orders
the authoritative rows; Rust selects the greatest motion count and collects the
participating camera set for each bucket, streaming the ordered rows and holding one
open bucket at a time.

Buckets are 30 s wide and start at multiples of 30 s since the epoch. A recording
row with a positive motion count belongs to the one bucket that contains its
`start_time`. A bucket is returned when its start lies in `[after, before)`, and its
level and cameras come from all of its rows, including rows that start at or after
`before` in a bucket the range only partly covers. The query therefore selects rows
whose `start_time` lies in `[ceil30(after), ceil30(before))`, where `ceil30` rounds
up to a multiple of 30. A bucket has the same value however the timeline is split.

The level is the raw motion count, not normalized. Frigate rescales each hour of buckets
(120 at its default 30 s scale) to 0..100 on its own, so its values are not comparable
across runs or across adjacent queries. Clients scale the raw count for display over the
span they draw.

The API returns compact activity buckets rather than raw recording telemetry.
Sending storage-shaped rows would increase transfer size, repeat aggregation in
every open browser, and expose an implementation detail instead of the activity
contract clients need.

## nginx-vod mapping remains available

nginx uses `vod_mode mapped` with `vod_upstream_location /api`. It asks the API
for a JSON mapping from a playback request to files on disk, then reads those
files itself. Any service taking ownership of `/api` must continue answering the
mapping request until the playback architecture changes.

The playlist route contract "A recorded range plays through one playlist
route" is served by an nginx-vod location of its own, and the mapping request
that location makes must reach the same lookup, so the lookup keeps answering
for as long as the playlist route exists.

**Current backing**: nginx hands that mapping request to the backing's
existing lookup route through an internal location that sits outside the
`/corvette/api/v1/media/` prefix.

## Media paths remain stable during migration

nginx serves `clips/`, `recordings/`, and `exports/` with
`root /media/frigate`. Corvette's writer preserves that layout until the nginx
configuration and writer migrate together.

go2rtc reads `/dev/shm/go2rtc.yaml`, not Frigate's `config.yml`. The Rust NVR
renders that file directly from its configuration.

`/tmp/cache/birdseye` is required only if Corvette deliberately keeps birdseye.
It is not part of the recording contract.

## Thumbnails under `/clips/` carry no usable content type

`location /clips/` declares its own `types { video/mp4 mp4; image/jpeg jpg; }`
block. An nginx `types` block inside a location *replaces* the inherited MIME map
rather than extending it, so any extension absent from those two entries falls to
`default_type`. Review thumbnails are `.webp`, so they are served as
`application/octet-stream`.

This is invisible today because `<img>` sniffs the bytes and ignores the declared
type. It breaks the moment a client needs the real type — `fetch` plus
`createImageBitmap`, a `<picture>` element keyed on `type`, or a Content-Security
Policy that discriminates by media type.

Corvette's contract: media responses state their actual type. A location that
narrows the MIME map must enumerate every extension it serves, or extend the map
instead of replacing it. When Corvette owns this route, `.webp` is served as
`image/webp`.

Note that Corvette's local development proxy diverges here in a second, unrelated
way: its `types` block declares no image entries at all. Neither environment is a
guide to the other for content types.

## `/recordings/` is a different resource from `/recordings`

The deployed nginx has, verified: "`location /recordings/` (:164) serves
`/media/frigate/recordings` as a JSON autoindex. A trailing slash on the Leptos
`recordings` route hits the filesystem, not the SPA. Verified: `/recordings` →
200 `text/html`, `/recordings/` → 200 `application/json`." The two URLs are
not variants of the same resource; one is the SPA shell and the other is a
directory listing.

Corvette's UI must never emit the trailing-slash form on its own route links.
This is one instance of a general contract, not a special case: "Same
collision class for `/exports/`, `/clips/`, `/stream/`, `/vod/`, `/cache/`,
`/ws`, `/live/*`, `/api/*`, `/assets/`, `/fonts/`, `/locales/`. These names
are reserved and must never become client-side routes."

The UI test in `crates/corvette-ui/src/lib.rs` enforces this contract from two
hand-maintained mirrors. `RESERVED_NGINX_PREFIXES` mirrors the current
backing's own nginx locations; its reference copy is the vendored file
`tests/nginx-parity/vendor/nginx.conf`, a byte-for-byte upstream copy that is
never edited (per its `PROVENANCE`). Each entry keeps the trailing slash nginx
matches it with — all carry one except `/ws` and `/auth`, which nginx matches
without. `CLIENT_ROUTES` mirrors the `<Route>` declarations the two `App` cfg
branches share; a test has no way to introspect those declarations. A new
client route goes into `CLIENT_ROUTES`, and a new backing-location prefix goes
into `RESERVED_NGINX_PREFIXES`; the reserved list gains no `/corvette/` entry,
because Corvette's own API lives under `/corvette/api/v1/` and no client
route claims it.

The `recordings` exception stays declared until a deliberate client-route
rename resolves the collision. The test fails when a declared collision stops
matching the record, so the exception cannot go stale silently.

Every on-screen navigation href comes from `shell::NAVIGATION`, which a
source-text grep for `href="..."` literals cannot see; the test inspects that
array instead. A self-route href there ends without a trailing slash because
one would send a click to nginx's resource for that prefix instead of the SPA;
`"/"` and hash-fragment links are exempt — neither is a narrower path a
trailing slash could misroute.

## The deployed go2rtc surface is one HTML file, not a `/go2rtc/` prefix

There is no `/go2rtc/` location in the deployed nginx config. The only go2rtc
player nginx proxies is a single, self-contained file: `/live/webrtc/webrtc.html`.
`/live/webrtc/video-rtc.js` is not proxied — it falls through to the SPA
fallback rather than returning a go2rtc asset, so there is no drop-in player
bundle to load.

Corvette's live view therefore depends on that one HTML file plus the two
websocket routes proxied directly to go2rtc: `/live/mse/api/ws` and
`/live/webrtc/api/ws`. A client route or link that assumes any other
`/go2rtc/*` or `/live/webrtc/*` asset exists will not resolve against this
deployment.

## RTSP camera sessions require a real keep-alive margin, not a thin one

Two independently deployed Reolink cameras' RTSP servers (LIVE555-based, same
firmware version) each grant a Session with a declared timeout on `SETUP`
(`Session: <id>;timeout=65`). Confirmed directly against both live cameras:
with no further RTSP activity on that session, the RTP stream goes silent at
roughly the declared timeout — frames simply stop arriving, with no TCP close
and no RTSP error to signal it. Confirmed directly, both cameras: sending
`GET_PARAMETER` on that session every 20 seconds (roughly a third of the
declared timeout) keeps the stream flowing indefinitely with zero gaps. This
is not a one-off quirk of a single unit.

The currently-deployed go2rtc (`v1.9.10`, `pkg/rtsp/conn.go`) does send its
own keep-alive (`OPTIONS` on the session), but on a `declared_timeout - 5`
second schedule — only a 5-second margin against this camera's 65-second
deadline. A missed keep-alive triggers go2rtc's reconnect path
(`internal/streams/producer.go`), whose backoff schedule (1s, then 5s, then
10s, then 1-minute tiers) can take on the order of two minutes to land a
working reconnect — consistent with, but not independently reproduced
end-to-end as the cause of, the multi-minute Reolink stalls observed in this
deployment. The camera's silent-timeout behavior and go2rtc's keep-alive/
reconnect code are each confirmed separately from live testing and source;
the two have not been observed failing together in one reproduction.

Corvette's contract: any RTSP client Corvette owns reads each camera's own
declared Session `timeout=` from its `SETUP` response and schedules
keep-alives at a real safety margin against it, not a fixed small offset — a
per-camera value, since different camera firmware may declare different
timeouts and tolerate different margins.

Implemented: `crates/corvette-rtsp-client`'s session layer computes this
schedule per camera from the declared timeout (`keep_alive_interval` in
`src/session/keepalive.rs`), capped so the interval is never closer than half
the declared value — a real margin against every tested case, not the
`declared_timeout - 5` offset go2rtc uses above.

## An RTSP camera's own RTP stream can race its handshake responses

Confirmed directly against one of the same Reolink cameras above: it can
begin pushing RTP frames on the interleaved binary channel before, or
interleaved with, `PLAY`'s own `200 OK` arriving on the same TCP socket — the
handshake response and the camera's first frame race each other on one byte
stream. Every real-camera connection attempt failed immediately until this
was accounted for. Nothing in the RTSP or RTP specifications bars a server
from doing this, and the mock camera this project built to develop against
never exercised it: its own interleaving fixture only ever delayed a
keep-alive's text reply between RTP frames already flowing well after `PLAY`,
never a data frame racing a request/response exchange itself.

Corvette's contract: any RTSP client Corvette owns treats a `$`-prefixed
binary frame arriving while it awaits a response to any request — `DESCRIBE`,
`SETUP`, `PLAY`, a keep-alive, or `TEARDOWN` — as ordinary camera data, never
as an error. `crates/corvette-rtsp-client` buffers such a frame
(`Connection::send_and_receive` in `src/session/mod.rs`) and hands it back,
in arrival order, the first time a caller reads a packet
(`PlayingSession::next_packet`) — no frame a camera sends is ever discarded
just because it arrived early.

## RTSP camera frames carry Annex-B video, not a container format

`crates/corvette-rtsp-client`'s RTP depacketizer (`src/depacketize`)
reassembles H.264/H.265 into Annex-B: every emitted NAL unit is prefixed with
the start code `00 00 00 01`, with parameter sets carried in-band from the
SDP's `sprop-parameter-sets` (H.264) or `sprop-vps`/`sprop-sps`/`sprop-pps`
(H.265) rather than out-of-band. This costs only a fixed 4-byte prefix write
per NAL, not a conversion — an RTP H.264/H.265 payload is already
NAL-unit-oriented, so nothing about the source data has to change shape. The
crate's AAC depacketizer (`src/depacketize`'s `aac` module) extracts each
access unit at the length its RTP payload's own AU-header declares and emits
it unmodified, with no ADTS header added, since RTP's AAC payload format
(RFC 3640, `mpeg4-generic`) already is that raw access-unit shape.

Today the crate publishes video only. Its SDP resolution
(`session::sdp::resolve_video_track`) locates only the SDP's `m=video`
section, so no audio track is ever resolved against a live camera session
and no `AacDepacketizer` is constructed from one — even though the AAC
depacketizer itself exists and is unit-tested against synthetic RTP
payloads. A camera's audio, if it has any, is not read today.

Corvette's contract: every frame `crates/corvette-rtsp-client` publishes is
either Annex-B-framed H.264/H.265 or a raw, non-ADTS AAC access unit — never
MPEG-TS, fMP4, or any other container — so a downstream consumer can consume
each frame directly, with no demuxing step in between. The
contract governs the shape of any frame this crate publishes; it does not by
itself mean audio is currently published, since no audio track is resolved
yet.

## A camera's own RTP stream occasionally drops or reorders a fragment

Confirmed directly against one of the same Reolink cameras above, over a
150-second run: roughly every 10-20 seconds, the H.264 depacketizer received
an FU-A continuation packet with no start fragment in progress — a real,
occasional dropped or reordered RTP packet from the camera's own stream, not
a parsing bug (`DepacketizeError::FragmentWithoutStart`,
`crates/corvette-rtsp-client/src/depacketize/h264.rs`). A second, different
real camera (a Dahua-style unit) ran the same 150-second window with zero
such errors, confirming this is camera- and network-dependent, not universal.

Corvette's contract: a single packet that fails to depacketize does not end
the camera's session. `crates/corvette-rtsp-client`'s per-camera task
(`depacketize_packet` in `src/client/task.rs`) logs the error and drops that
one packet, then keeps reading — as long as the underlying connection
(`PlayingSession::next_packet`) keeps delivering data, an isolated malformed
fragment is not treated as a reason to tear down the session and force a full
DESCRIBE/SETUP/PLAY reconnect.

## The fMP4-over-WebSocket transport carries no per-viewer timestamp epoch

`crates/corvette-media-bridge`'s fMP4 repackager (issue #12 G2, `fmp4::Fragmenter`) builds one
`moof`/`mdat` fragment per access unit and broadcasts the identical bytes to every WebSocket
viewer of a given camera. Each fragment's `tfdt` (`baseMediaDecodeTime`) is relative to when that
camera's own repackaging task first observed a frame — one shared per-camera epoch, not a
per-connection one — because the fragment bytes themselves are precomputed once and fanned out
unchanged to however many viewers are currently connected; giving each viewer its own zeroed
epoch would mean rewriting each fragment's `tfdt` per connection, which this item's own broadcast
design does not do.

A viewer that connects long after a camera's repackaging task started therefore receives a first
fragment whose `tfdt` is a large, arbitrary offset from zero, not from that viewer's own
connection time. A real MSE `SourceBuffer` in the default `"segments"` append mode positions
buffered data at its own declared timestamps, so a viewer relying on that default would see a
buffered range starting at that same large offset — never covering `currentTime` 0 — and never
reach `HAVE_CURRENT_DATA` (confirmed directly: this item's own headless-browser check,
`crates/corvette-media-bridge/tests/browser/g2_fmp4_ws.spec.cjs`, reproduced exactly this symptom
before switching modes).

Corvette's contract: a consumer of this transport (the browser check named above is its only
consumer today) sets `sourceBuffer.mode = "sequence"` before appending
anything, so the browser plays appended segments back-to-back on its own timeline starting at 0
and ignores each segment's own absolute `tfdt` — using only each sample's declared duration to
advance. This is a client-side integration requirement this transport's own wire format assumes;
it is not negotiated or advertised anywhere in the protocol itself, so any future consumer of this
same WebSocket endpoint needs to know to set it.

## The RTSP-restream server implements five methods, one transport, no authentication

`crates/rtsp-restream` (issue #12 D-6/D-7) is a standalone, from-scratch RTSP server built to
replace go2rtc's own restream role for Frigate's `detect`/`record` ffmpeg, without adopting a
third-party server or any AGPL-licensed code. Confirmed directly from its own source
(`src/session.rs`, `src/sdp.rs`): its `OPTIONS` response advertises exactly `OPTIONS`,
`DESCRIBE`, `SETUP`, `PLAY`, `TEARDOWN` (`IMPLEMENTED_METHODS`) — go2rtc's own deployed RTSP
server (`v1.9.10`) implements exactly this set despite advertising `PAUSE`/`ANNOUNCE`/`RECORD` in
its own `OPTIONS` response, which it does not actually implement, and Frigate's own ffmpeg preset
never requests any of those three either. `SETUP` accepts only
`RTP/AVP/TCP;unicast;interleaved=<n>-<n+1>` and rejects any UDP transport request with `461
Unsupported Transport` (`requests_tcp_interleaved_transport`) — go2rtc's own server rejects UDP
the same way. No request carries or is checked against any credential; nothing this crate has
needed to interoperate with today sends one.

Corvette's contract: a client dials a camera by name at `rtsp://<host>:<port>/<camera>`, receives
that camera's SDP from `DESCRIBE` (H.264/H.265 video today; see "No camera's audio track is
published on any live-view transport yet" below), and must request `RTP/AVP/TCP` in `SETUP` — no
other transport or method is honored. A future external consumer of this same restream port
beyond Frigate's own ffmpeg needs exactly this surface and nothing more: five methods,
TCP-interleaved only, no authentication. `RESEARCH-frigate-ingest-boundary.md` F-7 records that
go2rtc's own restream documentation names Home Assistant as a precedent for this kind of consumer,
and that this deployment's `frigate` Service already exposes the port outside the pod today —
though DP-3 in the same document leaves open whether anything currently dials it.

## The restream feed resolves each camera's parameter sets once, from its own frames

`crates/corvette-media-bridge`'s restream provider adapts `corvette-rtsp-client`'s frame
stream to the RTSP-restream server's frame and stream-provider shapes, dispatching by
stream name across every configured camera's own adapter. The parameter-set scan is the
one piece of plumbing this pairing needs: the restream server needs a camera's parameter
sets up front to answer `DESCRIBE`, and the `Client` type this module uses exposes only
the frame stream; the SDP-resolved track description that also carries them is a separate
public type in the client crate's `session` module, which this module does not use, so
the parameter sets are scanned out of the frame stream itself. The scan
itself lives in the bridge's `parameter_sets` module, shared with the fMP4 muxer.

The provider's own policy on top of that scan is to resolve once: the first complete set
for a codec (SPS/PPS, or VPS/SPS/PPS for H.265) resolves the camera's `StreamInfo`, and
it is never updated again even if the underlying bytes later change; until a camera has
resolved, `DESCRIBE` reports it as no such stream. An AAC track never resolves here even
after the upstream audio gap is fixed: an AAC stream's configuration is an
`AudioSpecificConfig`, not an in-band parameter-set NAL, so the audio branch is a
permanent no-op -- written generically over the frame's own codec so the upstream fix
needs no change in this module.

The camera set is fixed at startup: every configured camera is registered before any feed
task spawns, and the registry is never mutated afterwards, so only each camera's own
state needs synchronization. A duplicate registration is a caller bug, not a runtime
condition to recover from. The internal channel carrying adapted frames from a camera's
feed task to the restream server is buffered at 64 frames, matching the documented
default capacity of `corvette_rtsp_client::CameraConfig`.

The restream server hands frames to viewers through a synchronous receiver, so the
bridge's receiver drives its async channel with `block_on` -- sound because the server
calls it from a blocking play-task context. A subscriber that lags behind skips forward:
the server's per-connection play task has no resync concept, so a lag is treated like a
bad packetize rather than a stream end. When the feed task ends, the receiver reports no
further frames, matching `FrameReceiver::recv`'s contract; a send with no current PLAY
session is ignored, the same no-listeners convention `corvette-rtsp-client`'s own
per-camera task uses. Each feed task runs under the bridge's supervisor until its
camera's client is dropped -- which happens only during process shutdown, so the
supervisor's restart loop spinning on a closed channel from then on is acceptable.

## The bridge's integration tests feed a synthetic camera alongside a real RTSP dial

The `corvette-media-bridge` integration tests (`tests/g2_integration.rs`,
`tests/g3_integration.rs`) each drive one live packager from two cameras: a
mock RTSP camera server (`corvette_rtsp_client::mock_camera`) dialed through
a real `corvette-rtsp-client`, and a synthetic camera whose feed publishes
onto the same broadcast-channel shape a real camera client's subscription
exposes, so the packagers consume it exactly as they consume a dialed camera.

The mock camera fabricates RTP payloads with no real SPS/PPS: it was built
for the depacketizer's NAL/FU-A framing, not for a decodable stream, so that
camera's initialization segment never resolves. The leg earns its place for
the real-RTSP path it exercises -- handshake, reconnect and task wiring --
and for the graceful degradation of its frame-error handling: a keyframe
without a matching SPS degrades without a panic. The synthetic camera
supplies a real, valid H.264 SPS/PPS/IDR triple, so the served outputs
resolve end to end.

Stopping a camera's supervised tasks only requests cancellation; the tests
pause after the stop until the runtime has released the aborted tasks' state
before asserting that the other camera's outputs continue.

## The HLS packager is tested over real HTTP and through a real external parser

`tests/g3_integration.rs` fetches the packager's playlist and segments over real HTTP;
`tests/g3_ffprobe.rs` hands the same bytes to `ffprobe`, a real, independently authored
CMAF/HLS parser, so acceptance rests on a parser this repository does not author. The
packager path needs no external binary, so both tests run under `cargo test`.

Both tests issue raw `TcpStream` GET requests and read each response to its end: the
workspace has no HTTP client crate, and the packager answers every response with
`Connection: close`, so the end of input is the end of it.

Both feed one synthetic camera through the broadcast-channel shape described in "The
bridge's integration tests feed a synthetic camera alongside a real RTSP dial". The HTTP
test pairs it with a mock RTSP camera dialed by a real client; the
mock camera's frames carry no real parameter sets, so its initialization segment never
resolves, yet its playlist is still served: a registered camera's playlist always exists,
so before resolution it reads as a valid empty live document (200, no map line, no
segments) rather than an error -- browser-based validation established the empty document
as the choice that avoids a player-visible race. Stopping that camera's client and task
leaves the synthetic camera's served output unchanged; the test checks that directly.

The `ffprobe` test feeds its SPS/PPS/IDR triple byte-for-byte from
`examples/g2_browser_fixture.rs`, whose own doc records its provenance: a real encoder's
single-frame baseline output. The shorter fixture the other bridge tests share is valid
enough for container-level parsing but carries no encoded macroblock data; `ffprobe`
attempts to decode a frame while probing stream parameters and rejected it ("non-existing
PPS referenced", "sps_id out of range").

The fetched playlist and segments are written as real files in one directory because
`ffprobe`'s HLS demuxer resolves relative segment URIs against the directory holding the
`.m3u8`. The served playlist is live and carries no `#EXT-X-ENDLIST`; the tag is appended
to the on-disk copy alone, because the demuxer treats its absence as a stream still being
appended to and would wait for a playlist reload a static copy never provides -- what the
server serves is unchanged. The run is bounded at 30 seconds so a hung parse fails loudly
instead of blocking the suite.

`ffprobe` reaches the test through the `flake.nix` devShell (`pkgs.ffmpeg`); when missing,
the test fails with a message naming `nix develop`. The stream assertion checks two
independent substrings of its csv output rather than one joined line, so it does not
depend on that output's field order.

## One camera name identifies its stream across every live-view transport

`crates/corvette-media-bridge` names a configured camera's `CameraSpec::name` field as that
camera's identity on every transport it serves, so a single string is enough for a client to find
one camera across all of them:

- **RTSP-restream** (`restream_provider::MultiCameraProvider::register`): the stream name in
  `DESCRIBE`/`SETUP`'s request URI (`rtsp://<host>:8554/<name>`).
- **fMP4-over-WebSocket** (`ws_repackager`): one WebSocket connection per viewer, at path
  `/<name>` on the repackager's own listener.
- **HLS/LL-HLS** (`hls`): `GET /<name>/playlist.m3u8`, `GET /<name>/init.mp4`, `GET
  /<name>/segment-<sequence>.m4s` on the packager's own listener.

None of these three listeners hard-codes its own bind address or port — each takes one as a
constructor parameter — so the actual deployed ports are a provisioning concern, not a fact
fixed by this crate.

## The media bridge's serve future never returns, and a listener panic reaches its caller

`crates/corvette-media-bridge` hosts three whole-process listeners, and all three of their `serve` methods return `-> !` (`rtsp_restream::RtspServer`, `ws_repackager::Fmp4WsServer`, `hls::HlsServer`), so the listener future `start` hands its caller never returns on success. A listener panic reaches that caller as an unwinding panic: the RTSP listener is awaited directly, while the fMP4-WebSocket and HLS listeners' join arms `resume_unwind` whatever their spawned tasks return, since a `-> !` task can only ever end by panic; the other spawned listener task keeps running until that unwind ends the process.

## A Kubernetes Service resolves a named target port across the pod's containers

A Kubernetes Service's named `targetPort` resolves against the pod's aggregate named container
ports across every container in the pod, not only the container the name was originally
declared on (Kubernetes' own `k8s.io/endpointslice` `FindPort`, read directly). This is what
lets the `rtsp`-named `containerPort: 8554` be served by the `corvette-media-bridge` container
while the `frigate` Service's own `rtsp` port entry keeps its name unchanged.

## `/live/hls/` and `/live/mse/ws/` are the two Rust-native live-view routes; five go2rtc routes are retired

`frigate-vulkan`'s nginx proxies two live-view routes to `corvette-media-bridge`, and no longer
proxies five others anywhere:

- **`/live/hls/`** (issue #12 N1, resolving the grid-tile-fallback question left open by the prior
  draft) proxies to G3's HLS/LL-HLS packager. Confirmed serving the expected content types end to
  end (`.agents/issue-12/evidence/N1-mutation.log`): `/live/hls/<camera>/playlist.m3u8` →
  `application/vnd.apple.mpegurl`; `/live/hls/<camera>/init.mp4` and
  `/live/hls/<camera>/segment-<n>.m4s` → `video/mp4`. A donor-config drift guard and
  `scripts/route_parity.sh` both fail if this location is ever silently removed, since its absence
  falls through to the SPA shell at the same `200` status the real route also returns — a
  status-only check would not catch that.
- **`/live/mse/ws/<camera>`** (issue #12 N2, resolving the grid-tile-source question left open by
  the prior draft) proxies to G2's fMP4-over-WebSocket repackager, replacing go2rtc's own
  `/live/mse/api/ws`.

Five locations that used to proxy to go2rtc are retired unconditionally, since go2rtc is fully
removed from the deployed image rather than kept for any remaining role
(`.agents/issue-12/evidence/N2-mutation.log`): `/live/mse/api/ws` (replaced by
`/live/mse/ws/<camera>` above), `/live/webrtc/api/ws`, `/live/webrtc/webrtc.html`,
`/api/go2rtc/api`, and `/api/go2rtc/webrtc` — the last four retired outright, including the
embedded WebRTC player itself. Confirmed: the three `/live/*` routes among these
five fall through to the SPA shell once removed; the two `/api/go2rtc/*` routes fall through to
Frigate's own broader `/api/` location instead, since no more specific location matches them
anymore. `/live/jsmpeg/` proxies to Frigate's own `jsmpeg` upstream, confirmed not go2rtc, and is
unaffected by any of this.

Both native routes serve a camera while the bridge's source for that camera runs.
The contract for the build that follows: a camera in privacy mode has no live
view — no live window is served for it while its switch is off — "The enabled
switch is a privacy mode" states the switch.

## The HLS packager serves a sliding-window CMAF playlist

The HLS packager (`crates/corvette-media-bridge`, `hls`) cuts each camera's fragmented-MP4
stream into CMAF media segments of a 2-second target duration. The duration trades live-view
latency against request volume: shorter segments keep a viewer closer to live, and each
segment boundary costs the viewer one more segment request, so the chosen target keeps
segment-request overhead to about one request every two seconds per viewer. The 2-second
target sits inside the 1 to 6 second range real HLS deployments commonly use; Apple's HLS
authoring guidance recommends around 6 seconds for broad compatibility, while a LAN-local
expanded-view fallback favors the low end of that range for lower glass-to-glass latency.

A segment is cut only on a keyframe, so every segment after the first is independently
decodable from its own first sample. The very first segment of a camera begins with whatever
access unit the fragmenter emits first; a real camera conventionally emits its parameter sets
immediately followed by an IDR, so that first segment is expected, not guaranteed, to start
at a keyframe.

Each playlist is a sliding window of the 6 most recent segments (12 seconds at the chosen
target duration): a live playlist is not an ever-growing manifest, so the window bounds the
packager's per-camera memory while covering the few-segment buffer a live player keeps.
The contract for the build that follows: no live window is served for a camera in
privacy mode while its switch is off, as "The enabled switch is a privacy mode"
states.

The packager's own listener serves these per-camera paths behind the `/live/hls/` prefix that
the nginx proxy strips, so the packager itself never sees that prefix; the paths are listed
under "One camera name identifies its stream across every live-view transport".

The playlist is standard segmented HLS: no partial segments, no preload hints, no blocking
playlist reload. Every response carries `Connection: close`, so each playlist or segment
poll costs a fresh TCP handshake — one request per connection keeps the packager minimal,
and a player's periodic polling simply opens the next connection.

A camera's served state — the resolved initialization segment, the live segment window and
the next sequence number — is a plain mutex-guarded snapshot rather than the
`watch`/`broadcast` pair `ws_repackager` uses: an HTTP client pulls a snapshot on its own
schedule instead of being pushed updates over a held-open connection, so there is no
"no receivers yet" race to solve, and every write simply replaces the snapshot.

Every accepted connection carries a five-second bound covering reading its request and
preparing its answer; a buffered response is written inside that same bound, and a streamed
body continues under the per-write bound its route states. The camera-enabled POST route
carries a twenty-five-second whole-connection bound, because its relay to the detection
service totals twenty seconds for a camera join; the other detection relays total four
seconds. Every other route keeps the five-second bound. Without it, a peer that opens a
connection and never finishes sending
would leave the read loop parked forever, leaking one task and one file descriptor per
connection — a live deployment showed roughly seventy such stuck connections after less
than an hour. Five seconds is a generous bound because nginx is this listener's only real
client, one LAN-local hop away, and every request resolves in microseconds once its bytes
arrive: a few in-memory lookups and no I/O.

Every response carries `Access-Control-Allow-Origin: *` unconditionally. The listener serves
no per-viewer state and no credentialed request, so an unrestricted origin costs nothing and
lets a browser-hosted player on another origin fetch the playlist and segments; behind the
nginx proxy every real request is same-origin, so the header is inert in a real deployment.

The listener bounds what one connection may make it read. A request header block is capped
at 8192 bytes so that one misbehaving connection cannot grow the read buffer without bound.
The header-line cap is 64: nginx forwards every header the browser sent plus its own, so a
real request carries two to three times the headers a bare client sends; the earlier limit
of 16 was too low for real browser traffic, and 64 leaves headroom.

## The fMP4 muxer packages camera video into browser-feedable fragments

`crates/corvette-media-bridge`'s `fmp4` module is the muxer shared by the fMP4-over-WebSocket transport
and the HLS packager: one initialization segment per camera (`ftyp`/`moov`, rebuilt whenever the camera's
own parameter sets genuinely change, so a viewer that connects after a resolution change receives the
current segment and a camera's periodic in-stream re-announcement of unchanged sets changes nothing)
plus one `moof`/`mdat` fragment per access unit.

Samples are written in AVCC (length-prefixed, four-byte) framing, matching the `avcC`/`hvcC` boxes' own
`lengthSizeMinusOne = 3` declaration, not the wire's Annex-B framing. The camera's frame stream carries
one NAL per frame, so an H.264 coded slice (non-IDR 1, IDR 5) is a complete video access unit; for
H.265 the coded slice segment types 0-31 are VCL and the IRAP keyframe range is 16-23 (RFC 7798 /
ITU-T H.265 Table 7-1). Parameter-set NALs feed the initialization segment instead, and the remaining
non-VCL NALs a real stream may carry (SEI, AUD, filler) hold no sample data a decoder needs and are
dropped -- the shared contract is one fragment per access unit, not full NAL-unit fidelity.

The very first sample of a fragment stream carries a default duration -- 30 fps at the 90 kHz video
clock -- because no interval has been measured before a second access unit arrives; the second fragment
replaces it with the real measured interval, and a browser's `SourceBuffer` accepts that approximate
first-sample duration, so no viewer rejects a first fragment over it.

Each fragment carries the `moof`/`mdat` bytes plus two facts that plain bytes do not expose without
re-parsing: whether it holds a keyframe (sync) sample, and its own sample duration in the same RTP
tick units as the frame timestamps. The HLS packager uses both facts to cut a segment on a keyframe,
once a segment has grown long enough, without re-parsing the `moof` it was just handed.

`trun`'s `data_offset` is relative to the first byte of the containing `moof` box (the
`default-base-is-moof` flag), so `moof`'s own final size must be known before the field can be patched
in: the builder builds `moof` once to learn that size, sets `data_offset` to it plus `mdat`'s eight-byte
header, and patches the field at its fixed byte offset -- the boxes and headers preceding it sum to 84
bytes (moof header 8, `mfhd` 16, `traf` header 8, `tfhd` 16, `tfdt` 20, `trun` header 8, `trun`
flags 4, sample count 4).

The initialization segment declares a fixed placeholder width and height (1920x1080): they affect
rendering geometry only -- a real `SourceBuffer` accepts the segment regardless -- while the true
dimensions would mean parsing the SPS's exp-Golomb-coded fields for a property no consumer asserts on.
Sample entries share the 78-byte `VisualSampleEntry` header of ISO/IEC 14496-12 section 12.1.3.

The `ftyp` brands advertise what the writer emits: `iso5` as the major brand signals
`default-base-is-moof` support; its compatible-brand list names `iso5`, `iso6`, `isom` and `mp41`,
with `isom` and `mp41` listed as widely, conservatively supported brands.

The `avcC` record copies `AVCProfileIndication`, `profile_compatibility` and `AVCLevelIndication`
starting at index 1 of the stored SPS bytes: the stored SPS includes its own one-byte NAL header
(RFC 6184 section 1.3) and those three fields begin immediately after it.

The `hvcC` record (ISO/IEC 14496-15 section 8.3.3.1) takes real values only for the
`profile_tier_level` fields that sit at fixed bit offsets in the SPS -- general profile, compatibility
flags, constraint indicators and level, the first 12 bytes of `profile_tier_level` per ITU-T H.265
section 7.3.3, reachable without exp-Golomb decoding -- and gives every other field a conservative
common default; an SPS too short to hold these fields yields all-zero bytes, defensive only, never
expected from a real camera. That yields a structurally valid record; browser-verified evidence covers
the H.264 path, and no fixture verifies `hvcC` against a real H.265 decoder.

## The camera-list contract carries Frigate's own detect resolution, unscaled

`corvette_api::Camera` (`crates/corvette-api/src/lib.rs`) carries `width`/`height` fields sourced
from each camera's `detect.width`/`detect.height` in Frigate's own `/api/config` response, verbatim
and unscaled. Frigate v0.17.2 (the tag this deployment pins, `frigate-vulkan/docker/Dockerfile.py313:18`)
models these as `Optional[int]` on `DetectConfig` (`frigate/config/camera/detect.py`) — either can be
absent from raw user configuration — but `frigate/config/config.py:530-552` resolves any unset value
from the camera's own stream before the config is ever served, so a running deployment's
`config_obj.model_dump(...)` (`frigate/api/app.py:115-116`) always serializes concrete integers for an
enabled camera. Confirmed directly against the real deployed Frigate (namespace `icams`, tirnanog
cluster): `/api/config` returns `detect.width`/`detect.height` as populated integers for both enabled
cameras (`front`, `back`: 704x576), and this same response parses cleanly through
`corvette_api::FrigateConfig`/`Camera`.

Corvette's contract: `Camera.width`/`height` are Frigate's own `detect.width`/`detect.height`
verbatim — no client-side derivation, scaling, or defaulting when the upstream value is present. A
consumer needing a camera's aspect ratio computes it from these two fields directly rather than
inferring it from stream probing, a hard-coded default, or any other source.

## Corvette's own API lives under `/corvette/api/v1/`

Corvette's routes live under `/corvette/api/v1/`. Frigate keeps serving everything under
its own `/api/` unchanged, and the two route trees are separate. Camera names appear as
segments inside Frigate's `/api/` routes, so a Corvette segment placed there could collide
with a camera; a separate top-level prefix cannot. One nginx block,
`location ^~ /corvette/api/`, covers every current and future Corvette route, so adding a
route needs no nginx change. The `^~` modifier ranks it ahead of Frigate's unanchored
`/api/` image regex, so `/corvette/api/v1/x.jpg` reaches Corvette and gets its `404` body
(confirmed against the deployed pod).

nginx sends every request to the prefix through an identity check before forwarding it —
a subrequest to Frigate's `/auth` today — and sets `Remote-User` and `Remote-Role` from
that response, so a browser cannot supply them. On the authenticated port (8971) the
check requires a login; on Frigate's internal port (5000) it grants every caller the
`admin` role, so that port must stay inside the cluster. Two exact-match locations —
`location = /corvette/api/v1/auth/login` and `location = /corvette/api/v1/auth/setup` —
answer without that check, so login and first-run setup can serve before anyone is
logged in; they are the one exception to "adding a route needs no nginx change" and each
allows `POST` with the same small body limit every other write shares. nginx forwards
`GET` and `HEAD` and answers any other method with `403`. The service's parser accepts
`GET` on every path, accepts `PUT` and `POST` on the two relayed write routes — the
detection-config routes (`/corvette/api/v1/detection/config` and its `validate` and
`schema` paths) and the camera enable route (`/corvette/api/v1/cameras/{name}/enabled`)
— and lets any method through on an auth path; anything else receives the parser's
`400`, `HEAD` included. The router then answers for the auth paths: in the cookie modes
a recognised auth path given a method it does not accept answers `405`
`method_not_allowed`, and in `headers` mode the auth routes stay inert and answer as
any unknown path would. A non-`GET` whose target carries a query string answers that
parser `400` on every auth path, user and role names included, because a target
carrying `?` matches no auth route. The
service has no TCP listener: it binds a Unix socket file in a volume shared only with the
`frigate` container, where nginx runs, which is what keeps the identity headers
unspoofable from outside that container.

Identity is required before routing. The service takes its identity from forwarded
headers, from a signed session token, or from both under a precedence, per the identity
mode (see "Login, session and user management under `/corvette/api/v1/auth/`" below),
and a request that reaches routing with none of the identity its mode accepts gets
`401` whatever the path. Login, logout and first-run setup answer ahead of this
requirement, which is why they serve callers who hold no identity. In the cookie modes
a wrong method on a recognised auth path answers `405` ahead of identity too: which
auth routes exist is public contract, and identity only decides what they do.

The service bounds the size of a request header block, so one connection cannot grow its
buffer without bound, and bounds the whole life of a connection, so a peer that stalls
cannot leak a task and a file descriptor. It stops on SIGTERM, the container stop signal,
or on Ctrl-C at a terminal. The configuration fetch is bounded in time, so a stalled
upstream cannot hold a request open, and in size, so an oversized response is a broken
upstream and not a configuration worth parsing.

Every response the service sends — success and error alike — is JSON with
`Content-Type: application/json`, with these exceptions: the still route's `200` is the
camera's picture, `Content-Type: image/jpeg`; the range still route, the review
picture route and the picture route answer their `200` with
`Content-Type: image/jpeg`; the playlist route's
playlists carry `application/vnd.apple.mpegurl` and its init and segment files carry
`video/mp4`; the errors the configuration routes answer are
`application/problem+json`, the RFC 9457 problem details the configuration routes
define; the scrub chunk route's `200` carries the stored pictures,
`Content-Type: application/octet-stream`; the download route's `200` is the recorded
footage with `Content-Type: application/mp4`. Every route named here except the
configuration routes answers its errors as JSON like every other route's. Every
response carries `Cache-Control: no-store` and
closes the connection. Responses nginx generates itself — `401` from a failed identity check, `403`
for a refused method, `502` when the service is unreachable — carry nginx's own HTML
body instead. The other service errors share one shape, `{"code": ..., "message": ...}`,
where `code` is a stable machine value to branch on and `message` describes the failure:

- `bad_request` (`400`): the request could not be parsed; `message` names the reason,
  including a malformed camera segment or `height` on the still route.
- `unauthorized` (`401`): a caller with no accepted identity — no non-empty
  `Remote-User` where the mode reads forwarded identity, and no valid session token
  where the mode reads the token.
- `not_found` (`404`): a path under the prefix that names no route, the range-link route
  answering for a camera that does not exist, that the caller's role may not see, or that
  has no recorded footage overlapping the requested range, or the still route or the
  picture route answering for a camera that does not exist or that the caller's role
  may not see.
- `config_unavailable` (`503`): the activity, range-link, scrub chunk, picture, still,
  status, objects or detection status route has no usable Frigate configuration.
- `database_unavailable` (`503`): the range-link route could not read the
  recording store it opens. The underlying error is logged, not returned.
- `recording_unavailable` (`503`): the recordings route, the events routes, the activity
  route, the scrub chunk route or the picture route could not read
  Corvette's recording index or the strip store, because the index file is absent,
  unreadable or corrupt, or a minute file cannot be read; pictures that
  are simply not stored answer `no_preview`, not this code. No answer or log line carries
  the underlying error or names the index path. A read-only mount of the index cannot be
  served between recorder runs, after the recorder closes it cleanly, until the recorder
  reopens it; that case answers this code. The status route answers the same failure
  inside its `recording` field instead.
- `range_unsatisfiable` (`416`): the playlist route could not satisfy the request's
  `Range` header on a segment; the answer names the total length and nothing else.
- `no_picture` (`404`): the still route, the scrub chunk route, the picture route or the
  range-still route found a camera the caller may see that is switched off.
- `no_preview` (`404`): the scrub chunk route found no stored picture in the requested
  span, or the picture route found none within two seconds of the asked instant.
- `picture_unavailable` (`503`): the still route could not get a usable picture from the
  backing; the reason is logged, not returned.
- `frame_unavailable` (`503`): the range-still route could not decode a frame, because the
  decode failed or its decoder program is absent; the reason is logged, not returned.
- `detection_unavailable` (`503`): the objects, detection status or configuration routes
  could not get a usable answer from the detection service; the reason is logged, not
  returned.
- `unhealthy` (`503`): the health route found failing parts; `message` names each one.

The auth routes answer these further codes in the same shared shape:

- `forbidden` (`403`): an auth write the caller's role may not make, or a caller that
  is not a stored user.
- `unsupported_media_type` (`415`): a state-changing auth route without
  `Content-Type: application/json`.
- `payload_too_large` (`413`): an auth body over the request-body limit.
- `gone` (`410`): first-run setup once a user exists.
- `conflict` (`409`): a created user name that already exists.
- `method_not_allowed` (`405`): a recognised auth path given a method it does not
  accept, in the cookie modes.
- `too_many_requests` (`429`): a login, setup or own-password attempt past the failure
  limit; carries `Retry-After: 60`.
- `internal_error` (`500`): the credential store could not be read or written.

The detection configuration routes answer these further codes, in their problem-details
bodies:

- `forbidden` (`403`): a `PUT` from a role that may not write.
- `stale_revision` (`412`): `If-Match` does not match the current revision.
- `revision_required` (`428`): a `PUT` arrived without `If-Match`.
- `invalid_config` (`422`): the submitted value failed validation.
- `{key}_not_allowed` (`422`): the submitted body carries a file-only key — `access`,
  `media`, `display`, `order`, or a camera `source` table — and the code names the key;
  those settings arrive only by editing the file, and the refusal never echoes a value.
- `apply_incomplete` (`500`): the file write failed and nothing changed.

`GET /corvette/api/v1/health` answers `200` `{"database":"ok","config":"ok"}` when both
probes pass, and `503` `unhealthy` naming each failing part otherwise. The database probe
opens Corvette's event index strictly read-only — the health route never writes it and
never creates a file — and consists of one short read proving the `events` table is
queryable; an empty table is healthy, and an index that cannot be opened or queried is
not.

`GET /corvette/api/v1/cameras` answers `200` `{"cameras":[...]}`, one entry per camera the
caller's role may see, cameras that are off included, in dashboard order: the camera
file's `order` for each camera, camera name for equal values. Each entry carries `name`,
`display_name`, `order`, `detect_width`, `detect_height` and `enabled` (`true` when the
camera is switched on, `false` when it is switched off by choice); `display_name` is the
camera file's `display`, the name shown for the camera; for a consumer, an entry that
lacks `enabled` reads as `true`.
The list is filtered by role, so a role limited to one camera receives only that camera's
entry; Frigate's `/api/config` returns every camera to every user, which is the reason
the route exists. The role rule: a role absent from the configured `auth.roles` —
including the empty role of a request that carries no `Remote-Role` — sees no cameras,
and a configuration with no `auth.roles` at all grants nothing; a role with an empty
camera list sees every camera that exists; otherwise the role sees exactly the listed
cameras that exist — off cameras kept — and a listed name that no camera has is dropped.
That rule reads the configuration file's `auth.roles`, which is what forwarded identity
carries; a session-token caller's role and camera grants come from the store, as the
auth section states.
`enabled` is the camera's runtime privacy switch: the list carries the detection
service's status answer, a camera the status does not name keeps the camera file's
value, and an unreadable status shows every camera off — "The enabled switch is a
privacy mode" states the switch and the fallback rule.

`GET /corvette/api/v1/activity?after=&before=&cameras=&include=` answers the reviews and
motion of a time range for the cameras the caller's role may see:

- `after` and `before` are required Unix seconds, decimal fractions allowed, finite and not
  negative, with `after < before` and a range of at most 31 days (2678400 s).
- `cameras` is an optional comma-separated list of camera names. Absent, it means every
  camera the role may see, the set the cameras route lists, off included: a camera that
  is off now returns the reviews and motion recorded for it while it was on. Present,
  it narrows that set. A name that is unknown or not allowed for the role is dropped
  without an error, so the route reveals nothing about cameras the caller cannot see.
  Stored rows are selected by camera name, so the rows of a camera that is off are
  returned like any other camera's.
- `include` is an optional comma-separated subset of `reviews,motion`; absent means both,
  and an omitted kind is returned as an empty array.
- Names and values are percent-decoded (`+` stays `+`). An unknown, repeated, or
  value-less parameter, an empty segment (`&&` or a trailing `&`), a malformed escape or one
  that decodes to invalid UTF-8, or a value outside these rules answers `400` `bad_request`
  with a message naming the reason. An empty `cameras` value names no camera and answers
  empty arrays.

Decision of record (DP-3, `.agents/issue-12/DESIGN-main-page.md`, human-approved
2026-10-17), quoted verbatim: "yes, keep those events visible".

The query is checked before the configuration is fetched, so a malformed request answers
`400` even while the configuration is unavailable. When the role's cameras leave
nothing to read, the route answers `200` with empty arrays without opening the index.
Otherwise it reads the requested kinds in one short read-only transaction and derives the
media links from the recording pieces that same read finds.

The response is
`{"after", "before", "motion_bucket_seconds": 30, "reviews": [...], "motion": [...]}`:

- `after` and `before` echo the request.
- Each review is the form the events list route gives: `id` (a number), `camera`,
  `severity`, `start`, `end` (`null` while the review is ongoing), the sorted list
  `labels`, and `media` carrying `clip` and `snapshot`. Its severities are `alert` and
  `detection`, the severities the index holds. It has no `thumbnail`, and no `objects`,
  `zones`, `detections`, `sub_labels` or `audio` list: the review's picture is issued
  as `media.snapshot`, Corvette keeps no per-review summary lists, and a consumer must
  treat `thumbnail` as absent, not as a deletion event. Reviews are ordered by `start`,
  then `id`. Per-user
  review status is not returned; the response carries no per-user state.
- Each motion entry is `{"start", "level", "cameras"}`, one per 30 s bucket with motion,
  ordered by `start`, with `cameras` sorted; buckets without motion are omitted.

Media links follow "Media availability is explicit", so a review's `media` carries its
`clip` and its `snapshot`, the links the events list route gives for the same review.
Each link is
`{"url": ...}` when the media is available now and `null` otherwise:

- `clip` is present when the review has ended and recorded footage of its camera overlaps
  `[start, end)`. A review with no end has `clip` when its start is before the moment of
  the request and recorded footage of its camera overlaps `[start, moment of the
  request)`, and the link's range ends at the moment of the request, which differs from
  request to request. The URL is the address of "A recorded range plays through one
  playlist route",
  `/corvette/api/v1/media/{camera}/start/{start}/end/{end}/master.m3u8`, with the camera
  percent-encoded and the review's start and end padded as that section states (the moment
  of the request in place of the end for a review with no end). The answers that route gives
  for a range it cannot serve are those of that
  section. Overlap and padding are computed from the index's pieces.

The route reads Corvette's own recording index, through the same reads as
`/corvette/api/v1/events`, and nothing else. Camera selection, ordering and window
overlap follow the rules above.

The motion source is Corvette's own detection state: a second counts when the
detection motion stage triggered in it, whether or not the camera uses motion to pick
detection regions, and the index holds one tick per camera per second. Buckets use the same 30 s arithmetic and bounds as above; a bucket's `level` is
the largest number of motion seconds any one camera holds in that bucket, and `cameras`
lists each camera with a motion second in the bucket, sorted. Ticks exist only where
Corvette's detection ran, so an interval with no recorded tick carried no measured
motion.

An unreadable index answers `503` `recording_unavailable`, the events routes' code.

Login is now Corvette's own, defined by the routes below; when Corvette later owns its
own camera configuration, these response shapes stay the same; only their sources
change.

## Login, session and user management under `/corvette/api/v1/auth/`

Identity for every route under the prefix follows the identity mode, one of `headers`,
`headers+cookie` and `cookie`, defaulting to `headers`. The mode arrives in
`CORVETTE_AUTH_IDENTITY` and an unknown value stops startup; the cookie modes also need
`CORVETTE_AUTH_DIR` naming the store folder and refuse to start without it. `headers`
trusts the forwarded `Remote-User` alone and opens no credential store at all: every
`auth` route is
then inert, a `GET` to one gets the `401` of an unidentified request or, with forwarded
identity, today's unknown-path `404`, and any other method gets the parser's `400`
method answer, exactly as before these routes existed. `headers+cookie` takes a valid
forwarded identity first and a session token otherwise. `cookie` ignores forwarded
identity and takes the session token only. Everything below describes the cookie modes.

The session credential is a signed token naming the user, their `session_generation`,
issue and last-refresh times, expiry, and a digest of their stored password string. It
is accepted in the `corvette_session` cookie and in `Authorization: Bearer`. Any
non-empty `Bearer` value is used and the cookie is then not consulted — the scheme name
matches aside from letter case — so a Bearer that does not verify answers `401` even
when a valid cookie is also present. Inside one `Cookie` header, the first non-empty
`corvette_session` pair is the token and an empty pair is skipped; with several `Cookie`
header lines the first is the one read. The same check runs on every route, so any route
the caller's role may use also answers to a Bearer request.

A session cookie carries `Path=/; HttpOnly; SameSite=Lax` with a `Max-Age` of the idle
window, and adds `Secure` exactly when the first `X-Forwarded-Proto` header line reads
`https` after trimming spaces, letter case aside; a value listing several entries does
not read as `https`, and later lines are ignored. The idle lifetime is 365 days with no
absolute cap, and the token is re-issued — new times, new `Set-Cookie` — on the first
request more than one day after issue or last refresh. A response carries at most one
`corvette_session` cookie: when the handler issues the cookie itself — login, setup, an
own-password change, an own "log out everywhere" — the age-based refresh is not added.
The token is signed with the store folder's key; `CORVETTE_AUTH_PREVIOUS_SESSION_KEY`,
when set, adds one earlier key that tokens are also verified against, which is the key
rotation path. Revocation runs through the
generation and the digest: a password change, a "log out everywhere", or an edited hash
moves the stored `session_generation` or password digest, and every older token is
refused from that request on. An own-password change and an own "log out everywhere"
re-issue the cookie in the response, so the acting device stays signed in while the
generation move ends that user's other sessions.

Every state-changing route — login, logout, setup and every user and role write
(including the bodiless `DELETE` and the bodiless logout `POST`), and every relayed
state-changing write in the cookie modes (the camera enable `POST` and the
detection-config `PUT`) — requires `Content-Type: application/json` and answers `415`
`unsupported_media_type` without it.
On login, logout and setup that check runs for anyone; on a user or role write identity
resolution — a store read for a token caller — runs first, so an anonymous write answers
the generic `401` and the `415` sits ahead of the role check and of any store write
or relay. A `Content-Type` may carry parameters such as `; charset=utf-8`. No
cross-site form can carry that type, so a form cannot act as these routes. A recognized
path with a method
it does not accept answers `405` `method_not_allowed` in the cookie modes. Errors use
the shared `{"code", "message"}` shape defined for the prefix.

`POST /corvette/api/v1/auth/login` answers to anyone. The body needs `username` and
`password` strings; a wrong content type is `415`, a body over the limit `413`
`payload_too_large`, malformed JSON or a missing string `400`. An unknown user and a
wrong password answer one identical generic `401` `unauthorized` — an unknown name still
burns a full hash, so the answers do not separate by timing. A user imported from the
current backing is verified at that backing's `pbkdf2_sha256` cost until their first
successful login rehashes to Corvette's own scheme, so their timing can differ from an
unknown name's. Success is `200` `{"user","role"}` with the session cookie set.

Login, first-run setup and own-password changes share one attempt limiter: five attempts
per client per 60-second window, and the sixth and later attempt in a window answers `429`
`too_many_requests` with `Retry-After: 60`. An attempt is counted when it arrives and
refunded when it succeeds, within the window it was counted in, so attempts still in
flight count and a burst of simultaneous attempts is refused from the sixth, before it
takes the password-hashing permit. A setup `POST` answering `410`, and any `500` after
admission, stay counted. The limiter is consulted after the body is parsed, so it applies
to well-formed attempts: a malformed login or own-password body answers its own
`400`, `413` or `415` whatever the bucket holds (an own-password change whose new
password is below the minimum is counted and answers `400`, or `429` when the bucket is
full), and a setup submission with a missing
field or a name or password failing the shape rules answers `400` and is counted. The
client is the entry of the `X-Forwarded-For` list at the proxy depth counted from the
right (depth 1 is the rightmost entry), with all `X-Forwarded-For` header lines read as
one comma-separated list in arrival order; a missing or unparsable entry lands in a single
shared bucket. That depth is the operator setting `CORVETTE_AUTH_PROXY_DEPTH`, an integer
from 1 to 16, default 1; any other value stops startup. Below the real proxy chain it
counts the front's own address and every client behind it shares one bucket, above it a
client can forge entries that dodge its own bucket or drain another client's. The table
holds at most 10,000 clients; past that the entry with the earliest window is dropped. A
stored Argon2id hash asking for more than 64 MiB, 10 passes or 4 lanes is unusable: that
user's login answers the generic `401`.

`GET /corvette/api/v1/auth/session` answers who-am-I for any accepted identity: `200`
`{"user","role"}`; a caller without one gets the generic `401`. `POST
/corvette/api/v1/auth/logout` answers ahead of identity, so anyone holding a cookie —
or none — gets `204 No Content` with `Set-Cookie: corvette_session=; Path=/; Max-Age=0;
HttpOnly; SameSite=Lax`, plus `Secure` under the same rule as any session cookie; it
deletes no server state, because revocation runs through the generation counter.

First-run setup is `GET` and `POST /corvette/api/v1/auth/setup`, public in both
directions. `GET` answers `200` `{"first_run": true}` while the store holds no user and
`410` `gone` from the first user on. A well-formed `POST` with `{"username","password"}`
creates that first admin — role `admin` — and signs them straight in with `201`
`{"user","role"}` and the session cookie; once a user exists a well-formed `POST`
answers `410`, and a racing second poster is that loser. A `POST` with a missing field
or a name or password failing the shape rules answers `400` and counts a limiter failure
whether or not a user exists. Names are one to 30 ASCII characters, alphanumeric first,
then alphanumeric or one of `. _ -`, and passwords have a 12-character minimum.

The user routes live under `/corvette/api/v1/auth/users`. `GET` lists users as
`200` `[{"user","role"}]`, hashes aside, for admins only. Every route needs identity
first, so an anonymous caller gets the generic `401`. Every write except an own-password
change and an own `DELETE .../sessions` requires the stored `admin` role and answers
`403` `forbidden` otherwise; a caller with no row in the store gets `403` on these
writes too. `POST` creates a user from `{"username","password","role"}`: unknown role
`400`, short password `400`, name outside the character set `400`, an existing name
`409` `conflict`, success `201` `{"user","role"}`.
`PUT /corvette/api/v1/auth/users/{name}` with `{"role"}` edits another user's role —
`200` on success — while a user editing their own role is `403`, a missing `role` or
one outside the fixed and configured roles is `400`, demoting the last admin is
`403`, and an unknown name is `404` `not_found`. `DELETE` the same path removes a
user with `204`, refusing `403` for the last admin and `404` for an unknown name; an
admin may delete their own account while another admin remains, and deleting a user
ends that user's sessions, whose tokens stop verifying.
`PUT .../{name}/password` changes a password: for one's own name it needs
`current_password` as well as `password`, and a wrong current password is `403`
(counted as a limiter failure), while for any other name it is the admin reset with
`{"password"}` alone and an unknown or out-of-set name is `404`; both answer `200`
`{"user","role"}`, and because the change moves the generation it signs that user out
everywhere else. `DELETE .../{name}/sessions` is "log out everywhere": own or admin, it
raises that user's `session_generation` and answers `204`, re-issuing the acting
device's own cookie; an unknown or out-of-set name is `404`. Every `DELETE` carries no
body: a nonzero `Content-Length` on one is the parser's `400`. A duplicated
`Content-Type` line is `400`, and a body over 262144 bytes is `413` after the `415`
check. A store read or write failure answers `500` `internal_error`.

> The operator commands run inside the container against the store folder.
> `corvette-api-server reset-password <user>` reads one line from standard input,
> refuses it while empty or under the 12-character minimum, replaces that user's
> stored hash and raises their `session_generation`, ending that user's token
> sessions exactly as an admin password reset does; it creates no user and an
> unknown name is refused with the store untouched. `corvette-api-server
> list-users` prints one `<name> <role>` per user. Both exit `0` on success and
> print plain non-zero reasons on stderr naming the usage, the store path or the
> unknown user; neither prints a password or a hash. First-run setup is unaffected
> because the store is never emptied.

`PUT /corvette/api/v1/auth/roles/{role}` is admin's edit of a role's camera list from
`{"cameras": ["name", ...]}`, answered back as `200` `{"role","cameras"}`; the edit
applies to the next request and leaves sessions running. `admin` and `viewer` are fixed
at every camera and editing either is `403`; a role name outside the conservative
character set is `404`, and a well-formed unknown name creates the role. A missing or
non-list `cameras` value is `400`; an empty list grants every camera.
Which role and camera grants apply follows the identity mode: a session-token caller's
role and grants are the store's — `admin` and `viewer` fixed at every camera, a role
absent from the stored `auth.roles` seeing no camera — while a `headers`-mode caller and
a forwarded identity in `headers+cookie` keep the configuration file's `auth.roles` and
the forwarded `Remote-Role`, so this edit does not reach a forwarded-identity caller and
`GET /auth/session` echoes that caller's forwarded role. The response shapes of the
filtered reads and the write routes' `403`-by-role answers elsewhere under the prefix
are the same in every mode; only their sources follow the mode.

The front's identity exception is part of this contract. The two paths that must answer
before anyone is logged in get the exact-match locations named in
"Corvette's own API lives under `/corvette/api/v1/`", proxied to the same Unix socket
with `POST` allowed and a bounded body, and every client-reachable front location
without the identity check blanks `Remote-User` and `Remote-Role` so a browser cannot supply them. Every
client-reachable front location also forwards `X-Forwarded-For` — appended, so the rightmost entry names
the caller the front saw — and `X-Forwarded-Proto`. Without the first, the limiter's
per-client key collapses to one shared bucket and five failed logins from anyone lock
out every login for the rest of the window, and without the second the cookie's
`Secure` is never set. Until that
cutover front block exists, the deployed `location ^~ /corvette/api/` still answers
methods other than `GET` and `HEAD` with `403`, so logout and the user and role writes
cannot reach the service through the front.

The cutover also moves the UI's other two authenticated front routes, `/live/hls/`
(live view) and `^~ /corvette/api/v1/media/` (recorded playback, answered by the
front's own vod module), onto Corvette's own session check. A fourth change refits the vod mapping
lookup `location ^~ /corvette-vod-lookup/` as an internal proxy straight to Frigate's
`/vod/`, carrying a fixed `Remote-User corvette` and `Remote-Role admin`: no login
check runs on a mapping subrequest — the lookup worked only while Frigate's login
filled those headers for the main request — and the fixed role hides no camera
because playback already proves the user, not the camera, at the front. Frigate's
own `/api/vod/` stays behind Frigate's login, and the lookup stays internal,
answering `404` to a client. The two session-checked locations answer identity
through an
`auth_request` subrequest served by `location = /corvette-session`, an internal
location reachable only from `auth_request` and never from a client, which proxies
`GET /corvette/api/v1/auth/session` to the same Unix socket and carries only
`Cookie` — the credential that route reads — and `X-Forwarded-Proto`. A `2xx` admits
the media request, always before any playlist or segment bytes travel; the session
route's `401` and `403` reach the browser unchanged, and every other status — or an
unreachable socket — reaches it as `500`. A cookie the session route reissues stays
inside the subrequest: the page keeps its cookie current through its own calls under
`/corvette/api/v1/`, which receive the reissue directly, and the cookie's one-year
`Max-Age` makes the skipped reissue on media requests inconsequential. The live
location blanks `Remote-User` and `Remote-Role`; the client's `Cookie` and
`Authorization` still reach the packager unchanged, which reads neither. Frigate's routes (`/api/*`, `/vod/`, `/clips/`, `/stream/`,
`/recordings/`, `/exports/`, `/ws`, `/live/jsmpeg/`) keep Frigate's login, and so
does `/live/mse/ws/` — Corvette's own fMP4-over-WebSocket repackager route, unused
by the UI, which keeps Frigate's login until retired. The service's own socket
routes enforce the caller's role camera grants when they answer — camera
still, clip link, scrub chunk, picture and the playlist, download and range-still
handlers each refuse a
camera outside the caller's grants (`playlist.rs:191`, `download.rs:42`,
`range_still.rs:262`, `scrub.rs`, `pictures.rs` in
`crates/corvette-nvr/src/api_server/`; `api_server.rs:1036,1161,1230` in `crates/corvette-nvr/src/`). Through the front that coverage is narrower: the
vod location answers recorded playback itself — its mapping lookup and file reads
never reach the service — and the session check on `/live/hls/` and on the vod
location proves the user, not the camera: the session route answers user and role,
so a signed-in Corvette user reaches every camera's live and recorded playback.
Per-camera enforcement on these two paths — carried in the vod lookup or moved onto
the socket — is recorded as a follow-up awaiting scheduling.

Current-backing note: the import that seeds the store reads Frigate's `user` table —
`username`, `role`, `password_hash` — read-only, at every service start that finds the
store holding no users while Frigate's database file exists, so an import that adds
nothing simply repeats; imported users keep their passwords, Frigate's
`pbkdf2_sha256` strings being parsed and upgraded to Corvette's own hash at each user's
first successful login. At cutover
the front's `auth_request` subrequest, `Remote-User` construction and `Set-Cookie`
replay for this prefix go away: the prefix becomes a plain proxy to the socket, and the
identity answers come from the routes above; the same front change moves
`/live/hls/` and the vod media location onto the session check above and gives the
vod lookup its own fixed identity.

## The page's request helpers report failures as text and treat two absences as empty results

Every request through the page's request helpers reports failure as a `String`
naming the path and what went wrong, for display to the reader. Exactly two
absences are reported as an empty result rather than as an error, and only
these two: a camera that has not been chosen yet, and a scrub span that holds
no picture, which the scrub chunk route answers `404 no_preview` for. Every
other unsuccessful status is an error.

## A recorded range plays through one playlist route

Corvette serves a recorded camera range to a browser as one playlist route,
so every browser can play a clip, scrub it, and start the picture before the
whole clip has loaded.

The address is
`GET /corvette/api/v1/media/<camera>/start/<start>/end/<end>/master.m3u8`.
`<camera>` is a percent-encoded path segment; `<start>` and `<end>` are Unix
seconds, decimals allowed. Clients do not build this address: they take it
from a link the server issued, either a review's `media.clip` or the range-link
route's answer, as "Media availability is explicit" requires.

Every clip link carries four seconds of lead-in before its start, with the
start clamped at zero, and its end is four seconds after a stored end but
never later than the moment of the request. A review still in progress
therefore ends at the moment of the request. A clip is offered only when the
range without the padding has a recording overlapping it, so the padding
never creates a link on its own. The figure matches the review padding of
the current backing's own interface, where it is a client-side constant
(`REVIEW_PADDING`, `web/src/types/review.ts:71` at v0.17.2).

The playlist's variant, index, init and segment URIs are relative and
resolve under the route's own directory (`…/start/<start>/end/<end>/`), so
one nginx location covers the whole directory.

The playlist's media type is `application/vnd.apple.mpegurl`. Segments are
byte-range capable: a request with a `Range` header on a segment answers
`206` with `Content-Range`.

The route accepts `GET` only. A request that carries no signed-in identity
is refused by the identity check with its `401` or `403`; a method other
than `GET` is refused with `403`.

A range with no recording retained, and an inverted range (`start > end`),
each answer `404` with code `not_found`, in the JSON error shape
`{"code": ..., "message": ...}` this file defines for service errors
above, where the code is the stable value. This `404` is the one answer
nginx itself generates in this JSON shape. An empty range (`start == end`)
is served like any other range: it answers `200` with a playlist when a
recording holds that instant, and answers like a range with no recording
(the `404` above) when none does. A range longer than 31 days
(2678400 s), the bound the activity route places on its own window, answers
the same `404`, and so does a range whose index rows number more than
25000; that answer arrives before any stored piece file is read.

A clip starts at or before the requested second. **Current backing**: the
backing pulls the start back to the previous keyframe of the first
recording, or to the start of that recording when no keyframe can be read.

A clip carries the audio its recording holds; audio presence follows the
camera's recording settings and the contract promises nothing more.

Every recording row that overlaps the requested range is served.
**Current backing**: the backing skips a recording whose resulting duration
is under 100 ms, or 600 s or more, where the resulting duration is the
recording's duration trimmed to the requested range and pulled back to the
previous keyframe; a range for which every recording is skipped answers
like a range with no recording. Whether the deployed recordings ever reach
600 s is unverified.

The contract for the build that follows: a camera in privacy mode records nothing
while off, so the off period is a coverage gap — a range that overlaps only the off
period holds no recording and answers the `404` above, while footage recorded
before the switch plays unchanged — "The enabled switch is a privacy mode" states
the switch.

## The playlist route answers four files under the range's directory

The playlist address names a directory. Four playlist files resolve under it
with relative URIs and no leading slash: `master.m3u8`, `index.m3u8`,
`init-<run>.mp4` and `seg-<n>.m4s`; `download.mp4` resolves in the same
directory and is specified by "A recorded range downloads as one stitched
MP4". `<run>` numbers a run of stored pieces
that share one set of stream parameters, and `<n>` numbers a piece of the
requested range; both count from 0 and are written as plain decimal
integers. A `<run>` or `<n>` in any other spelling, and any range with no
overlapping piece, answer `404` `not_found`; a file name that is not one of
these five is no route at all. In the build that follows a camera in privacy mode
contributes no pieces, so its off period is one such absence answered the same way
— see "The enabled switch is a privacy mode".

The playlists carry media type `application/vnd.apple.mpegurl`; init and
segment files carry `video/mp4`. Every answer under the directory carries
`Cache-Control: no-store`, because retention can delete pieces at any
moment.

Pieces are ordered by their start and numbered `seg-0`, `seg-1`, … over the
half-open range, so one request answers the same names for as long as the
index holds the same pieces. A piece begins a discontinuity when it starts
more than one second after the previous piece ends, or when its stream
parameters differ from the previous piece's; the parameters are read from
the piece's own stored init prefix.

`master.m3u8` names the single variant `index.m3u8` and carries an
`#EXT-X-STREAM-INF` line whose `BANDWIDTH` is the range's stored byte total
multiplied by eight and divided by its stored duration total, zero when the
stored duration total is zero. `index.m3u8` is the media playlist:
`#EXTM3U`, `#EXT-X-VERSION:7`, `#EXT-X-PLAYLIST-TYPE:VOD`,
`#EXT-X-INDEPENDENT-SEGMENTS`, and an `#EXT-X-TARGETDURATION` set to the
ceiling of the longest `#EXTINF` it carries; `#EXT-X-ENDLIST` ends it, and
no other tags appear. Each piece contributes one `#EXTINF:<seconds>,` line
carrying its stored duration to three decimals, followed by its
`seg-<n>.m4s` line.

The first segment of the playlist, and the first segment of every
discontinuity, is preceded by an `#EXT-X-MAP:URI="init-<run>.mp4"` line
naming that run's init prefix and by an `#EXT-X-PROGRAM-DATE-TIME` in UTC
ISO-8601 with milliseconds carrying the wall-clock start of that piece. A
discontinuity carries one `#EXT-X-DISCONTINUITY` line before that map line.

After each discontinuity the media timeline restarts at zero: a piece's
fragments are shifted onto a time base that begins at its sequence's start,
so stored pieces stay standalone files while one playlist carries one
continuous local time through every run and gap. The stored duration of a
piece truncates its media ticks to a whole millisecond, so two consecutive
pieces placed end to end by their rounded durations overlap by less than a
millisecond at their junction; that overlap keeps every served decode time
monotonic.

`seg-<n>.m4s` answers the piece's fragments with their decode times shifted
by the piece's place on the timeline; the init prefix is not part of the
answer, the playlist points to it separately. A `Range` request naming one
single byte range answers `206` with `Content-Range`; a single range that
starts at or past the end of the answer answers `416` with code
`range_unsatisfiable`; a multi-range request answers `200` with the whole
body; a single range whose first position lies past the last position it
asks for, a `bytes=-0` suffix, and a malformed or overflowing range
specification likewise answer `200` with the whole body; a zero-length
answer has no satisfiable suffix range and answers `416`; without `Range`
the answer is `200` with `Accept-Ranges: bytes`.
**Current backing**: the backing's vod routes answer these same four roles
from files it builds per request.

A piece row whose file is absent or unreadable, or whose stored path is not
exactly `recordings/<camera>/<date>/<hour>/<name>.mp4` naming the row's own
camera, answers `503` `recording_unavailable` for that request and logs one
fixed-word line naming the camera and the piece's `seq`; the answer and the
log line carry no path and no system error text. Stored bytes that cannot be
read as a piece answer `503` `recording_unavailable` with a different
fixed-word log line, and an init prefix claiming more than one mebibyte of
file answers the same way without being read whole. A piece file longer
than 64 MiB is refused the same way before it is read.

Because the recorder is the only writer of the `recordings/` tree — the
strip writer and the review picture writer keep their own trees under the
storage root — the path
check treats the tree as the recorder writes it, and a symbolic link placed
under the root is followed like any other piece file. Segment numbers are
positions in the current plan: when retention deletes a piece between a
playlist request and a later segment request, the numbers after it shift
onto the following pieces; a clip is requested promptly after its playlist,
and a short plan keeps that window small.

## A recorded range answers one still picture

`GET /corvette/api/v1/media/<camera>/start/<start>/end/<end>/still.jpg`, with the
optional query `height`, answers one JPEG frame taken from the recorded footage.
`<camera>` is a percent-encoded path segment and `<start>`, `<end>` are Unix
seconds, decimals allowed, not negative, equal allowed; `height` is a whole
number of pixels from 1 to 720, default 270.

The frame is the midpoint `(start + end) / 2` of the range: the middle of a
motion range is a better representative than its first frame; a review's own
picture is the stored frame of "A review's picture is a boxed detection
frame". The
piece covering that instant comes from Corvette's recording index by the same
overlap read `media.clip` makes, and its stored path must be exactly
`recordings/<camera>/<date>/<hour>/<name>.mp4` under the storage root, the
playlist route's rule. A decoder reads the piece by path, input-seeks to the
instant minus the piece start, decodes forward, one frame, and scales it to the
requested height with even width at fixed JPEG quality; there is no crop and no
quality parameter.

The answer is `200 image/jpeg` with `Cache-Control: no-store` — retention
deletes pieces — and closes the connection; a `Range` header is ignored. The
route runs at most two decoders at once and keeps a bounded in-process cache of
64 frames keyed by camera, millisecond and height; waiting requests queue
inside the same five-second connection deadline as every other route.

A camera whose privacy switch is off answers `404 no_picture` for every
well-formed range — an inverted or over-long range answers `not_found` first:
the range still is the camera's picture, and the camera supplies none while it is
in privacy mode ("The enabled switch is a privacy mode", and it states the fallback
on a failed status read). Malformed parameters answer `400 bad_request` before any
configuration or index read. An inverted range, a range longer than 31 days, and a
range whose midpoint no stored piece covers answer `404 not_found`; a camera that does not
exist or that the caller's role may not see answers `404 not_found` "No such
camera.". An unreadable index, a piece file missing or unreadable, and a stored
path outside the layout answer `503 recording_unavailable` with the playlist
route's fixed-word log. A failed decode answers `503 frame_unavailable`, whose
reason is logged and never returned. The route decodes only where the decoder
program exists — the `corvette` image installs `ffmpeg` — and elsewhere answers
`frame_unavailable`.

## A recorded range downloads as one stitched MP4

A person sometimes wants a recording as a single file rather than a stream:
`GET /corvette/api/v1/media/<camera>/start/<start>/end/<end>/download.mp4`.
The address takes the same `<camera>` percent-encoding, the same Unix-second
`<start>` and `<end>`, and the same bounds as the playlist route: an inverted
range, a range longer than 31 days, and a range whose index rows number more
than 25000 each answer `404` `not_found` before any stored piece is read, a
camera the caller's role may not see, a range with no retained recording, and
a camera name carrying bytes outside `A-Za-z0-9_-` answer the same `404`
`not_found` before the name reaches a header or a log line, and an unreadable
index answers `503` `recording_unavailable`.
**Current backing**: this replaces the backing's `clip.mp4` and export
download routes.

The answer is `200` with media type `application/mp4`, `Cache-Control:
no-store`, and `Content-Disposition: attachment; filename="<camera>-<start>-<end>.mp4"`
carrying the validated camera name and the requested Unix seconds floored to
whole seconds. The body is the init prefix of the first piece of the run,
then every piece's rebased fragments in time order — one MP4 on one continuous
time base, assembled by the same serve-time rebase the playlist route uses.

The file covers one run of identical stream parameters, and gaps inside that
run collapse: a run holding a pause in the recording answers as one
continuous clip with no time-base jump, its duration the sum of the pieces it
holds. When the range reaches a stream-parameter change, the answer holds the
first run and carries `X-Corvette-Next-Start: <value>`, where `<value>` is
Unix seconds with three decimals, the greater of the next run's first piece
start and the last piece's end inside this answer. The client asks the next
part at the same address with `start=<value>` and the original `end`; that
answer holds the next run, starts its own time base, and carries the header
again only when a further run follows. Every piece of the range arrives in
exactly one of the parts. A range holding a single run answers without the
header. In the build that follows a privacy off period inside a run is one such
collapsed gap, and a range wholly inside the off period answers the `404`
`not_found` above — "The enabled switch is a privacy mode" states the switch.

The body streams as chunked bytes with no `Content-Length` and no `Accept-Ranges`;
the server sends each piece as it reads it. A `Range` header on a download is
ignored: the answer is always `200` with the whole file. Byte ranges belong to
the playlist route's segments.

The five-second request deadline, shared by every route but the camera-enabled toggle,
bounds reading the request and
preparing the answer up to its first body byte; a download that has begun is
never expired by that deadline. Each body write — the head, every chunk, the
terminating chunk — must complete within 15 seconds of starting, and every
completed write resets that bound; a download has no total time limit, so a
slow reader receives the whole file at its own pace. Buffered answers keep the
deadline over their whole write.

The failures the playlist routes state for pieces apply before the first body
byte: a piece file that is absent or unreadable, stored bytes that do not
parse, a stored path outside the layout the recorder writes, or a piece file
longer than 64 MiB answer `503` `recording_unavailable` with the fixed-word
log line naming the camera and the piece's `seq`. Once the headers are sent,
a piece that turns unreadable or malformed cannot change the status: the
server closes the stream without the terminating zero-length chunk, so the
client sees a failed download rather than a complete file cut short, and logs
the same fixed-word line naming the camera and the piece's `seq`. A body write
that has not completed within its 15 seconds — a client that stopped reading —
ends the stream the same way, and the server logs one fixed-word line
`recording-download-stalled` naming the camera alone.

## The server issues a link for any recorded range

A client sometimes holds a time range with no review behind it: the range of a motion entry
in the activity answer, or a range a person selects on the timeline. This `clip-link` route
answers the link that plays a camera's recorded footage for such a range, and the client
never builds the playlist address itself.

`GET /corvette/api/v1/clip-link?camera=&start=&end=` answers
`{"url": "<address>", "still": "<address>"}`:

- `camera` is required and names one camera.
- `start` and `end` are required Unix seconds, decimal fractions allowed, finite and not
  negative, with `start < end` and a range of at most 31 days (2678400 s), the bounds of
  the activity route's `after` and `before`.
- Names and values are percent-decoded (`+` stays `+`). A missing required parameter, an
  unknown (a `height` query among them), repeated or value-less parameter, an empty
  segment (`&&` or a trailing `&`), a
  malformed escape or one that decodes to invalid UTF-8, or a value outside these rules
  answers `400` `bad_request` with a message naming the reason.

The query is checked before the configuration is fetched, so a malformed request answers
`400` even while the configuration is unavailable.

The answer is `200` with both keys when the caller's role may see the camera and stored
footage of the camera overlaps `[start, end)` under "Ranges use half-open overlap". That
footage is the recording index's `pieces` rows — the same read the playlist route answers
from — so a link is issued only for footage the playlist route serves.

`url` is the address "A recorded range plays through one playlist route" defines, with the
camera percent-encoded and the requested range padded as that section states, and it has the
same shape as the `url` of a review's `media.clip`.

`still` is an address "One strip picture answers at an instant" defines, naming the
window picture found by a strip store read alone: the middle record — the median by
position, the earlier of the two middle records when their count is even — among the
pictures the store holds from `start` through the earlier of `end` and 120 seconds
after `start`, both instants included, so a range longer than 120 seconds takes its
picture from its first 120 seconds; the read reaches one second before `start` only
where a motion row touches the range. Its key is
always present: it is `null` when that reach holds no picture, and
an unreadable store reads as an empty one so the link still plays. A `null`
`still` beside a `url` says the range plays and has no frame to open it with.

A camera that does not exist, a camera the caller's role may not see, and a camera with no
recorded footage overlapping the range each answer `404` `not_found` with the same `code`
and `message`, so the route reveals nothing about cameras the caller cannot see. The route
answers `503` `config_unavailable` under the condition the cameras route states for it: no
usable configuration copy can be served. It answers `503` `database_unavailable` when the
recording index cannot be read; the underlying error is logged, not returned.

A link states availability at the moment of the request. Retention can remove footage
afterwards, and the playlist route's own answers for a range it cannot serve then apply to
the link.

**Current backing**: the footage answer comes from Corvette's own recording index, not from
the backing's recordings table. That table kept a row after its file was deleted outside the
recorder and could issue a link to nothing; an index row describes a piece the recorder wrote
under the storage root.

The route accepts `GET` only, with the identity rules "Corvette's own API lives under
`/corvette/api/v1/`" states for every route.

## Saved videos are copies that outlive the retention windows

A person sometimes wants one video kept for good: an incident to show an insurer, a moment
worth keeping. A saved video is a stitched MP4 copy the server wrote once, at save time,
held outside the three class windows until a person deletes it. Saved bytes live under
`saved/` at the storage root — `<storage.block.path>/saved/<id>/part-<n>.mp4` — with the
catalog at `saved/catalog.sqlite`, and the API server owns and writes both. A saved video
holds no recording-index row, and the expiry and pressure passes read the recording index
alone, so neither can delete, move or trim a saved copy, under any retention setting,
including a camera's zero windows and `storage.retention_enforce`. `saved/` and
`saved/catalog.sqlite` stand with the camera TOML and secrets, `index.sqlite` itself, the
newest hour of footage and objects already uploaded to S3 as what nothing deletes
automatically. After a restart the ready catalog rows and the numbered directories under
`saved/` agree one-to-one: a startup sweep removes rows that never reached ready together
with their directories, and numeric directories that hold no row.

`POST /corvette/api/v1/saved` answers the saved entry. The body is
`{"camera": "<name>", "start": <unix>, "end": <unix>}` with optional `"title"` (at most 120
characters), optional `"note"` (free text, at most 500 characters) and optional `"event"` (a
review id, a decimal integer). Bounds are the clip-link route's: finite, not negative,
`start < end`, at most 31 days, decimals allowed; `camera` follows the same percent-decoding
rule. One saved video covers at most 14400 seconds, 4 hours: a longer range answers `400`
`bad_request` naming the bound, checked with the other body bounds before any file is
written. A malformed body, a title or note over its bound, or a body key other than
`camera`, `start`, `end`, `title`, `note` or `event` answers `400` `bad_request` with a
message naming the reason, checked before any file is written. A camera the caller's role may
not see, and a range whose camera holds no piece overlapping it, each answer `404`
`not_found` with the same message, so the route reveals nothing about cameras the caller
cannot see — the clip-link rule. An unreadable recording index answers `503`
`recording_unavailable`.

The copy is assembled at save time by the same serve-time stitch and rebase "A recorded range
downloads as one stitched MP4" defines, written part by part in time order, and the answer is
`201` with the entry `{"id","camera","start","end","duration","bytes","parts","event",
"title","note","saved_by","saved_at"}`: `duration` is the saved file's own duration in
seconds with milliseconds, `bytes` the total over the parts, `parts` the number of files,
`event` the review id from the body or null, `note` the body's note or the empty string,
`saved_by` the caller's user name, `saved_at` the save instant. The whole save completes
before the answer: a `201` means every byte is on disk.

Saving is idempotent by range: the pair `(camera, start floored to a millisecond, end
floored to a millisecond)` names at most one entry; a second save answers `200` with the
existing entry, creates no second copy and updates nothing — `title`, `note` and `event` from
a duplicate body are ignored. Saving a range that overlaps a saved range but differs in any
bound creates a separate copy; two copies of overlapping footage each hold their own bytes.

Before any file is written, the bytes already under `saved/` plus the bytes the copy would
add are compared with the share `saved.max_disk_percent` of the volume: a save that would
take `saved/` to or past that share answers `409` `saved_full` with the plain-words message
"the saved list is using its share of the disk; an admin needs to delete some"; no file and
no row are created, and nothing is deleted anywhere to make room. A save either fits inside
the share and the free space, or is refused. An idempotent duplicate of an existing entry
answers `200` with the existing entry even at the limit, and a `PUT` of a title or note is
never refused. A filesystem refusal during the copy answers `507` `no_space` with the message
"The filesystem refused to write the saved copy."; the partial files are removed before the
answer and one fixed-word line is logged. Recording continues untouched either way.

`GET /corvette/api/v1/saved` answers `{"videos": [entry, ...], "usage": {...}}` — the same
entry shape — newest `saved_at` first, carrying only entries whose camera the caller's role
may see. A role that may see no cameras answers `200` with an empty list. `usage` is
`{"saved_bytes": <n>, "volume_bytes": <n>, "max_percent": <n>, "warn_percent": <n>}`:
`saved_bytes` the total bytes under `saved/`, `volume_bytes` the block volume's total bytes
as `statvfs` reports them, and the two configured percentages; the Recordings page builds
its cost line and its warning line from these figures.

`GET /corvette/api/v1/saved/<id>/video.mp4` answers the first part inline, `200` `video/mp4`
with `Accept-Ranges: bytes` and `Cache-Control: no-store`; a single byte-range request answers
`206` with `Content-Range`, the playlist route's range rules. A further part is
`GET /corvette/api/v1/saved/<id>/part-<n>.mp4` for `n` from 2 through the entry's `parts`,
answered identically. `GET /corvette/api/v1/saved/<id>/download.mp4` answers the first part
as an attachment with the stitched route's filename rule, and
`GET /corvette/api/v1/saved/<id>/part-<n>.download.mp4` answers a later part the same way.
The body is the stored file's bytes read straight through; the file is whole at save time, so
these routes rebase nothing.

`PUT /corvette/api/v1/saved/<id>` with body `{"title": "<text>"}`, `{"note": "<text>"}` or
both replaces the named fields and answers the updated entry; a body key other than `title`
or `note`, a title or note over its bound, and a body that is not a JSON object each answer
`400` `bad_request`. `DELETE /corvette/api/v1/saved/<id>`
removes the entry's files and its catalog row and answers `204` with no body; a file that
cannot be removed — an IO or permission failure — answers `500` `apply_incomplete`, the
contract's code for a write that did not land, and keeps the entry, so a person never loses
the row and the bytes separately. An unknown `<id>` and an entry on a camera the role may not
see answer the same `404` `not_found`, revealing nothing; `<id>` is a decimal integer and any
query parameter answers `400` `bad_request`, following the review-detail route.

Every route takes the identity rules "Corvette's own API lives under `/corvette/api/v1/`"
states. `POST` and `PUT` on these routes accept any signed-in role — saving, titling and
noting are open to every user — the stated exception to the admin-write rule; `DELETE`
requires `admin`, the general write rule's role, and a refusal answers `403` `forbidden`.
A title and a note are plain text and never appear in a log line.

**Current backing**: Frigate's export feature plays this role for the current backing today:
`frigate/api/export.py` at the deployed revision `3d4dd3a` answers `GET /exports` with a
camera-filtered `Export` table (read there with
`git -C ~/github/frigate show 3d4dd3a:frigate/api/export.py`). Corvette's routes above stand
on their own.

## Recorded coverage answers as merged ranges

A timeline and a player need to know where footage exists before addressing it.
This route answers the recorded coverage of a requested range — for one camera
or a set of cameras — as merged continuous ranges, read from Corvette's
recording index (`index.sqlite`, the
media bridge's file, opened strictly read-only through `CORVETTE_API_INDEX_PATH`,
default `/media/corvette/index.sqlite`).

`GET /corvette/api/v1/recordings?camera=&start=&end=` or
`GET /corvette/api/v1/recordings?cameras=&start=&end=` answers
`{"ranges":[{"camera","start","end"}, ...]}`:

- `camera` names one camera. `cameras` names several as a comma-separated
  list and is the alternative to `camera`; giving both answers `400`
  `bad_request`. Omitting both covers every camera the caller's role may see.
  A name in `cameras` that does not exist or that the role may not see drops
  from the answer silently, with no hint that it exists, so the list form
  reveals nothing about cameras the caller cannot see; `camera` keeps the
  `404` this section states below.
- `start` and `end` are required Unix seconds, decimal fractions allowed, finite
  and not negative, with `start < end` and a range of at most 31 days (2678400 s),
  the bounds of the activity route's `after` and `before`.
- Names and values are percent-decoded (`+` stays `+`). A missing required
  parameter, an unknown, repeated or value-less parameter, an empty segment (`&&`
  or a trailing `&`), a malformed escape or one that decodes to invalid UTF-8, or
  a value outside these rules answers `400` `bad_request` with a message naming
  the reason.

The query is checked before the configuration is fetched, so a malformed request
answers `400` even while the configuration is unavailable.

A stored piece belongs to the range when it overlaps it: it starts before `end`
and ends after `start`, the half-open rule of "Ranges use half-open overlap". The
answer carries Unix seconds with millisecond precision, because the index stores
milliseconds, and every returned range is clipped to the requested bounds.
Ranges of each camera appear together, the cameras in the role's dashboard
order, and each camera's ranges are ordered by `start`. Pieces that touch at
their ends or overlap merge into one range — adjacent pieces are continuous
coverage — and a gap of any positive length separates ranges; merging never
joins pieces of different cameras. Each entry names the camera of its own
range; an empty array answers when no camera is left to read or no piece
overlaps the range.

With `camera`, a camera that does not exist or a camera the caller's role may
not see answers
`404` `not_found` exactly as the range-link route answers for such a camera, so
the route reveals nothing about cameras the caller cannot see. The route answers
`503` `config_unavailable` under the condition the cameras route states for it,
and `503` `recording_unavailable` when the recording index is absent, unreadable
or corrupt; no answer or log line carries the underlying error or names the
index path. Request bounds are read on a one-millisecond grid, so a bound is
rounded to the nearest millisecond before the half-open comparison.

**Current backing**: recorded coverage today answers from the backing's
recordings summary routes; this contract replaces them.

The route accepts `GET` only, with the identity rules "Corvette's own API lives
under `/corvette/api/v1/`" states for every route.

## The previews list and clip routes are retired

The list route `GET /corvette/api/v1/previews?camera=&start=&end=` and the
clip route `GET /corvette/api/v1/previews/<camera>/<name>.mp4` are retired.
Their only data was the backing's `previews` table and preview files, which
have no Corvette backing; on the swapped deployment the list read answered
`503`. Both paths now answer exactly what any unknown route answers — `404`
`not_found` to a signed-in caller — and a caller with no usable identity is
turned away by the shared `401` rule every route states.

"Scrub pictures answer as one chunk per span" is the scrub answer that stands
after this retirement: the recordings page draws its pre-play frame and the
still on a no-recording tile from that store.

## Scrub pictures answer as one chunk per span

`GET /corvette/api/v1/scrub/<camera>/<start>/<end>` answers the strip
pictures Corvette keeps for a camera between `start` and `end`, Unix seconds with
`start <= end` and a span of at most 300 s, as one `200`
`application/octet-stream` body: a header listing each picture's offset in
milliseconds from `start` and its length in bytes, then the JPEG pictures in time
order. The strip writer in the NVR process makes the pictures from frames
detection has already decoded, at most one per camera per second while a motion
second or a confirmed tracked object is active — activity within the last five
seconds — and one every ten seconds otherwise, each a JPEG shrunk toward 320 pixels wide by
the nearest whole-pixel ratio, so a source whose width is a multiple of 320 lands exactly on
320. The
per-camera frame ring keeps every frame as the newest, and motion frames and
frames holding confirmed objects mark the camera's activity seconds; a beat
whose freshest frame is older than two seconds is skipped, so a camera's source
gap is a picture gap too. Because the writer reads detection's frames, footage
the recording gate did not keep still has pictures. Pressure removal or a source
gap leaves a span with no pictures, so a span may hold pictures and no playable
footage, or neither. The timeline labels a held-picture gap "no picture from
this span"; where the gap overlaps no motion row on a day the store holds
pictures, the label is "footage was not kept (no motion)". A camera whose
privacy switch is off answers `404 no_picture`
for every well-formed span of that camera: strip pictures are the camera's pictures, and the
camera supplies none while it is in privacy mode ("The enabled switch is a privacy
mode", and it states the fallback on a failed status read). The answer carries
`Cache-Control: no-store`, because picture
retention, pressure deletion, logout and grant changes must take effect
immediately. A malformed segment or a span over 300 s answers `400`
`bad_request`; a camera that does not exist or that the caller's role may not see
answers `404` `not_found` "No such camera."; a span with no picture answers `404`
`no_preview`; minute files that cannot be read answer `503`
`recording_unavailable`, and so does a span whose overlapped minute files together
exceed 64 MiB — their total size is measured before any is read, so the route never
reads more than that. No usable configuration copy answers `503`
`config_unavailable` under the condition the cameras route documents. A record
that does not parse ends its minute file's read at that record, and the rest of
the span is served.
Identical in-flight requests — same camera, `start` and `end` — are coalesced
server-side: a duplicate waits for the in-flight answer instead of building a second
one.

The header is exact: the four bytes `SCRH`, version `1` as a 4-byte big-endian
integer, the picture count as a 4-byte big-endian integer, then per picture its
offset in milliseconds from `start` as an 8-byte big-endian integer and its length
in bytes as a 4-byte big-endian integer; the JPEG pictures follow the header
concatenated in the header's order. The store is one append-only file per camera
minute under `<media root>/strip/<camera>/<YYYY-MM-DD>/<HH>/<MM>.strip`, holding
records of wall-clock milliseconds, a byte length and JPEG bytes appended in
time order; each record's own length is the step, and a reader hops record to
record across the minute files a span overlaps (up to six, since a span is at
most 300 s), and answers every record whose instant falls in the span.
The route accepts `GET` only and ignores a query string, with the identity rules
"Corvette's own API lives under `/corvette/api/v1/`" states for every route.

## One strip picture answers at an instant

`GET /corvette/api/v1/pictures/<camera>/<epoch-ms>` answers one stored strip
picture as its JPEG bytes: the nearest stored picture within two seconds of
`<epoch-ms>`, Unix milliseconds, the earlier picture winning when two sit the
same distance from the asked instant. `<camera>` is a percent-encoded path
segment (`+` stays `+`) and `<epoch-ms>` is a whole number written with ASCII
digits; one minute file answers a request — two when the two-second window
crosses a minute edge — and each record's own length is the step.

The answer is `200` with `Content-Type: image/jpeg`, `Cache-Control: no-store`
— retention and privacy change what is stored — and closes the connection; a
`Range` header is ignored. A malformed camera escape and an `<epoch-ms>` that is
not a whole number of milliseconds answer `400` `bad_request` with a message
naming the reason, before any store read. A camera that does not exist, a camera
name carrying bytes outside `A-Za-z0-9_-`, and a camera the caller's role may not
see each answer `404` `not_found` "No such camera.". A camera whose privacy
switch is off answers `404` `no_picture`: strip pictures are the camera's
pictures, and the camera supplies none while it is in privacy mode ("The enabled
switch is a privacy mode", and it states the fallback on a failed status read).
No stored picture within the two-second window answers `404` `no_preview`; an
unreadable store answers `503` `recording_unavailable`, whose reason is logged
and never returned. No usable configuration copy answers `503`
`config_unavailable` under the condition the cameras route documents. The route
accepts `GET` only and ignores a query string, with the identity rules
"Corvette's own API lives under `/corvette/api/v1/`" states for every route.

## Reviews list through `/corvette/api/v1/events`

Two routes together answer Corvette's own review timeline: the list answers
which reviews happened in a window, and the detail answers one review with the
events inside it. Frigate's `/api/events` set is the current backing these
routes replace; the response shapes stand on their own.

An event is one camera track that moved. Its first-motion time is the first
frame whose box centre lies more than 0.04 of the frame away from the track's
first centre; a track that never moved opens no event. A review is a camera's
time range holding one or more overlapping events; it ends after a per-severity
inactivity cutoff, 40 s for `alert` and 30 s for `detection`, and its severity
is `alert` when any event it holds carries one of the camera's alert labels,
`detection` otherwise. A review may upgrade to `alert` and never downgrades.

`GET /corvette/api/v1/events?after=&before=&cameras=&severity=` answers
`{"reviews":[{"id","camera","severity","start","end","labels","media.clip","media.snapshot"}, ...]}`:

- `after` and `before` are required Unix seconds under the activity route's
  rules: decimal fractions allowed, finite and not negative, `after < before`,
  and at most 31 days apart.
- `cameras` is an optional comma-separated list of camera names, narrowed and
  dropped exactly as the activity route narrows its camera set: a name that is
  unknown or not allowed for the role is dropped without an error, and an empty
  `cameras` value names no camera and answers an empty list.
- `severity` is an optional comma-separated subset of `alert,detection`; absent
  means both, and any other value answers `400` `bad_request`. Parameter
  validation follows the activity route: an unknown, repeated or value-less
  parameter, an empty segment (`&&` or a trailing `&`), a malformed escape or
  one that decodes to invalid UTF-8 answers `400` with a message naming the
  reason, checked before the configuration is fetched.
- `id` identifies a review in Corvette's index and is stable for one review.
  `start` and `end` are Unix seconds with millisecond precision, `end` null
  while the review is still open.
- `labels` is the sorted, deduplicated set of the labels of the review's member
  events — exactly the events "A review answers with its events" lists for that
  review — so a list row can name the review without a per-review detail
  request. A review with no member events answers an empty array.
- Reviews are ordered by `start`, then `id`, the order the activity route
  gives its reviews, so one client reading both answers sees one order.

A review belongs to the window when it overlaps it, exactly as "Ranges use
half-open overlap" states: it starts before `before`, and it is ongoing, ends
after `after`, or starts at or after `after`. A review crossing a window edge
appears once in that window; two adjacent windows list an exactly-touching pair
with one review each, and a review crossing the shared boundary keeps its `id`
in both so clients deduplicate by `id`.

`media.clip` follows "Media availability is explicit": it is present as
`{"url": ...}` when recorded footage of the review's camera overlaps the
review's half-open `[start, end)` — an open review uses the moment of the
request in place of its end, and the link's range ends there — and `null`
otherwise. The answer is computed from the recording index at query time, never
from a stored flag, so footage deleted after the review was recorded shows no
clip. The URL is the playlist address "A recorded range plays through one
playlist route" defines, with the four-second padding that section states.

`media.snapshot` follows "Media availability is explicit" the same way, and
like `media.clip` its availability is answered at query time, never from a
stored flag. `media.snapshot` is present as `{"url": ...}` exactly when the
review's stored picture exists — written at the review's open, replaced by
a better-scoring later frame while the review is open, not yet expired —
and the URL is the address "A review's picture is a boxed detection frame"
defines, the picture the web UI event cards show — every review has one, whichever
severity it holds. A review whose picture
file is missing or expired answers `media.snapshot` `null`, every other
field of the review intact.

The camera set follows the role rule "Corvette's own API lives under
`/corvette/api/v1/`" states for the cameras route; a role that may see no
cameras answers `200` with an empty list without reading the index. An
unreadable index answers `503` `recording_unavailable` on the one condition the
recordings route states: the file is absent, unreadable or corrupt. The index
is opened read-only and never written.

## A review answers with its events

`GET /corvette/api/v1/events/<id>` answers the review's own fields — `id`,
`camera`, `severity`, `start`, `end`, `labels`, `media` as the list route
states them — plus `"events": [{"label","box","zones","first_motion"}, ...]`,
the events on the review's camera whose active span overlaps the review's
half-open window, ordered by their start then their id:

- `label` is the detection class of the track.
- `box` is the track's latest bounding box in detect-frame coordinates.
- `zones` lists the zones the track entered.
- `first_motion` is the event's first-motion time, null when it was never set.

Both spans are half-open, and an event is a member when its active span
overlaps the review's window: `event.start < review_end` and
`event_end > review_start`. An event's end is its stored end, or its
last-motion time while it is open; if that end equals its start — one frame —
the span counts as `[start, start + 1 ms)`, so a single-frame event inside the
window still belongs. A review's end is its stored end, or its last-activity
time while it is open, so an open review's window runs to its last activity.
An event ending exactly at the review's start does not overlap and is absent;
an event active across two adjacent reviews answers under both. Membership is
computed from the times at query time, never from a stored link between an
event and a review, so neither answer can go stale as a review extends.

`<id>` is a decimal integer and the route takes no query parameters; any
parameter answers `400` `bad_request`. An unknown `id` answers `404` `not_found`
with the message `No such review.`; a review on a camera the caller's role may
not see answers the same, so the route reveals nothing about cameras the caller
cannot see. An unreadable index answers `503` `recording_unavailable` like the
list route.

## Reviews open, extend and close on camera activity

The grouping rules decide when a review opens, what keeps it open, and when
it closes:

- One review per camera is open at a time. A track opens a review only after
  its centre has travelled more than 0.04 of the frame away from the track's
  first centre — the first-motion rule the events list route states — so a
  track that never moved opens nothing.
- A review is an `alert` when any member event's label sits in the camera's
  `review.alert_labels`, and a `detection` otherwise; `review.detection_labels`,
  when present, gates which labels create event rows at all.
- A `detection` review that gains an alert-labelled event upgrades to `alert`
  once; a review never downgrades.
- A review closes at its last activity plus the severity's inactivity cutoff:
  today 40 s for `alert` and 30 s for `detection`, and `review.alert_seconds`
  and `review.detection_seconds` — integers 1-3600, defaults 40 and 30 — are
  the contract for those cutoffs in the in-progress build.
- An object that has not moved stops holding a review open, the contract
  for the in-progress build: while an object's centre travels no more than
  the first-motion threshold since its last counted position, and once
  that has lasted `review.stationary_seconds` (integer 1-3600, default 60),
  it stops counting as activity. This review measure of unmoved travel is
  its own; the tracker's stationary state counts motionless frames, as "A
  tracked object is stationary when its motionless count reaches the
  threshold" states.
- The sweep that applies the closes runs every 15 s, so a close lands at most
  15 s after last activity plus the cutoff.
- In the build that follows the accepted off of a camera's privacy switch runs
  that camera's close then: the open review closes at last activity plus the
  cutoff, the same rule executed at the off instead of waiting for the sweep —
  "The enabled switch is a privacy mode" states the switch.

Every `review.*` key is a row of the camera-file key table in "Gated recording
holds undecided footage in memory", which carries the `review.alert_labels`,
`review.detection_labels`, `review.alert_seconds`, `review.detection_seconds`
and `review.stationary_seconds` rows.

## A review's picture is a boxed detection frame

One picture belongs to a review, whichever severity the review holds: the
detector frame whose motion opened the review, with each tracked object's
box and its label drawn on it, written when the review opens. While the
review is open, a later frame replaces the stored picture when that frame's
scored detection carries a strictly higher detector confidence than the
stored picture's own scored detection. The scored detection is the
highest-confidence object whose label sits in `review.alert_labels` once
the review is an `alert`, and the highest-confidence object of any label
before that; a review raised from `detection` to `alert` therefore replaces
its picture with a frame showing an alert-labelled object. The NVR process's
review publisher writes the file and makes the picture's MQTT publishes,
one producer keeping that order, and every replace lands atomically, so
each reader sees one whole file or the other. The picture lives on the
storage root beside the recordings and strip trees —
`reviews/<camera>/<date>/<hour>/<review id>.jpg`, named by the review id —
and expires with its review row, at the camera's `record.detection_retention_days`
or `record.alert_retention_days` window by the review's severity: pruning
runs only while `storage.retention_enforce` is `true`, only a closed
review expires, and `0` means never. This section is the contract for the
build that follows.

`GET /corvette/api/v1/events/<id>/picture.jpg` answers the stored picture
bytes for one review. It sits in the `events` route family beside
`GET /corvette/api/v1/events` and `GET /corvette/api/v1/events/<id>`, under
the same identity rule and the same role and camera-grant rule as those two,
and belongs to that family.

- `<id>` is the review id, a decimal integer, and the route takes no query
  parameters; any parameter answers `400` `bad_request`, as on the review
  detail route.
- The answer is `200` with `Content-Type: image/jpeg`, `Cache-Control:
  no-store` — a picture is replaced while its review is open and expires
  with retention — and closes the connection; a `Range` header is ignored.
- An unknown `<id>`, and a review on a camera the caller's role may not see,
  answer `404` `not_found` "No such review." exactly as the review detail
  route does, so the route reveals nothing about cameras the caller cannot
  see. A review whose stored picture is missing or expired answers `404`
  `not_found` "The review has no picture.".
- Expiry removes a review's picture in the same pass that removes its row,
  only when `storage.retention_enforce` is true and the review's class window
  (`record.detection_retention_days` or `record.alert_retention_days`) is above 0.
  When the unlink fails the row is still removed, the failure is logged once
  with the review id, and the file stays on disk: no later pass names it again.
- A request with no accepted identity gets `401` `unauthorized` under the
  identity rule "Corvette's own API lives under `/corvette/api/v1/`" states
  for every route. An unreadable index, or a stored picture that exists but cannot be read, answers `503`
  `recording_unavailable`, the events routes' code.

## The server serves a camera's current picture

A client shows a camera's picture — a tile, a preview — without building a backing
address: the server captures the picture itself and the route checks the role.

`GET /corvette/api/v1/cameras/<name>/still.jpg?height=N` answers the camera's current
picture, with `<name>` the camera's name percent-encoded (`+` stays `+`):

- `height` is optional and defaults to 270; it is a whole number from 1 to 576, written
  with ASCII digits only.

The camera segment and the query are checked before the configuration is fetched: a
malformed `height`, a repeated, unknown or value-less parameter, an empty query segment
(`&&` or a trailing `&`) or a malformed name escape answers `400` `bad_request` with a
message naming the reason, so such a request answers `400` while the configuration is
unavailable.

The answer is `200` with `Content-Type: image/jpeg`, `Cache-Control: no-store` and
`Connection: close`; the body is the camera's current picture `height` pixels tall, its
width following the camera's aspect ratio.

A camera that does not exist and a camera the caller's role may not see each answer `404`
`not_found` with the same `code` and `message` ("No such camera."), so the route reveals
nothing about cameras the caller cannot see. A camera that is switched off answers `404`
`no_picture` ("The camera is off and has no picture.") and the server runs no capture;
the off here is the runtime privacy switch, applied when the detection status read
reaches the route. When that read fails or no detection socket exists, "The enabled
switch is a privacy mode" states the fallback that decides, the boot value: the
camera file's value today, the state file's entry first once that file exists, and
every camera off after a fail-closed start.
No usable configuration copy answers `503` `config_unavailable` under the
condition the cameras route states for it. A camera whose live window holds no finished
segment yet, and a capture that fails or runs past its bound, each answer `503`
`picture_unavailable` ("The camera's picture could not be fetched."); the decoder's own
detail is never returned, and the reason is logged.

A usable picture is the JPEG of the server's own capture: the body begins with the three
JPEG marker bytes `FF D8 FF`, stays under the decoder's 16 MiB read bound, and is produced
by a capture whose decoder is killed if it runs past its internal 10-second bound; an HTTP
caller waits at most its own 5-second connection timeout. The server draws nothing on the
captured picture.

**Current backing**: none for the picture — the capture is Corvette's own. The picture is
the newest finished segment of the media bridge's in-memory HLS window, which the bridge
cuts at keyframes, so that segment's first frame is a keyframe; a short-lived local ffmpeg
run decodes it to one JPEG scaled to the requested height, and a capture younger than 5 s
answers every caller for the same camera and height without a new decode. The answer
carries no frame time, so a client cannot tell from this route how old a picture is; the
window runs a couple of seconds behind wall clock at best.

The route accepts `GET` only, with the identity rules "Corvette's own API lives under
`/corvette/api/v1/`" states for every route.

## The server reports each camera's state

The main page shows which cameras are live, which are off by choice, which have no
picture and which are stale. The route classifies every camera server-side and answers
the four states as one Corvette contract.

`GET /corvette/api/v1/cameras/status` answers the state of the caller's cameras. The
route takes no parameters and ignores the query string.

The answer is `200` `{"cameras":[{"name","state","since","recording","fps"}, ...]}`: one entry per camera
the caller's role may see, cameras that are switched off included, in the order the
cameras route lists them; a role that sees no camera gets `{"cameras":[]}`. `state` is
one of four values:

- `live`: the camera is switched on and frames are arriving.
- `stale`: the camera is switched on, the measured rate shows frames arriving, and a
  run of the server's own failed picture fetches for it, with no delivered picture
  between them, began over 60 seconds ago and has its latest failure at most 60 seconds
  ago. A delivered picture ends `stale`.
- `off_by_choice`: the camera's privacy switch is off; a neutral state, not a fault.
  The route classifies from the runtime switch — "The enabled switch is a privacy
  mode" states the switch.
- `no_picture`: the camera is switched on and no frames are arriving, which includes a
  camera the detection service does not list.

`since` is a JSON number of Unix seconds at which this service first observed the camera
in its current state. A camera turning `stale` or returning to `live` gets a new `since`.
The service keeps these times in process memory, so a restart resets every `since` to
the first observation after the restart.

`recording` is `true` when Corvette's recording index holds a piece of that camera that
ends within three piece lengths of the moment of the request, the piece length being the
value the index records for the camera. It answers `false` for every camera when the index
cannot be read, and the service logs one line when the index first becomes unreadable and
one line when it becomes readable again; the rest of the answer stands either way. An
intentionally switched-off recorder and a broken recorder both read `false`, since the
field reads the index alone.

`fps` is the camera's input frame rate as a JSON number, the measurement Corvette's own
detection service made over its last complete one-second window; the server reads it
from the service's local status socket. `null` means no measurement
reached the route — no usable status answer, or a camera the service does not list or
lists without a rate, a switched-off camera included — and is distinct from `0.0`, which
is a measured stop. A camera in privacy mode is classified from the runtime switch and
ignores the field.

No usable configuration copy answers `503` `config_unavailable` under the condition the
cameras route states for it, and the server makes no status read in that case. Otherwise
the server reads the detection service's status once per request. The
route answers `200` even when that read fails: every camera's `fps` is then `null`, an
enabled camera reads `no_picture`, a switched-off camera is classified from the
camera file's value — "The enabled switch is a privacy mode" states the fallback rule,
the boot value once the runtime state file exists — and the reason is logged; the service's own status and body never
appear in any answer. A usable status read is a `200` on the detection service's local
socket within the bounds and size limit the detection routes state, carrying a body that
is a JSON object whose `cameras` member is an array of objects that each name a camera
and carry a numeric `fps_in` on every entry that lists a rate.

**Measurement**: the rate is Corvette's own, the same `fps_in` the detection status route
reports: the camera runner measures arriving frames over a one-second window and every
status entry it publishes carries the whole tenths. A camera whose pipeline is off lists
no rate and reads `null`; the route classifies an off camera from the runtime
switch. The figure refreshes with each completed
window, so a stop shows up about a second after frames cease. The evidence for `stale`
is the outcome of the still route's own picture captures, recorded in process memory, so
a camera nobody fetches a picture for is never `stale` and a restart forgets the
records.

The route accepts `GET` only, with the identity rules "Corvette's own API lives under
`/corvette/api/v1/`" states for every route.

## No camera's audio track is published on any live-view transport yet

The "RTSP camera frames carry Annex-B video, not a container format" contract above already
records the root cause: `corvette-rtsp-client`'s SDP resolution locates only a camera's `m=video`
section, so no audio `Frame` is ever produced. That gap propagates through every consumer built on
top of it, each confirmed directly rather than assumed:

- The media bridge's fMP4-over-WebSocket repackager (G2) and the HLS/LL-HLS packager (G3) both
  inherit the same video-only scope from the same upstream cause.

Corvette's contract: every live-view transport this document describes — RTSP-restream, the
fMP4/WebSocket transport, and HLS/LL-HLS — carries a configured camera's video unconditionally, and
its audio only once `corvette-rtsp-client` resolves an SDP audio section, a separate, unscoped
future item. No component in this list needs to change shape when that fix lands: each already
dispatches on a frame's own codec generically.

## The review-segment contract carries Frigate's own camera attribution

Frigate v0.17.2's `/api/review` handler selects `ReviewSegment.camera` alongside every other
returned column (`frigate/api/review.py:120`), so every row in the response already names the
camera it belongs to. `corvette_api::ReviewSegment` (`crates/corvette-api/src/lib.rs`) did not
declare a `camera` field, so `serde` silently dropped the column on deserialization.

Corvette's contract: `ReviewSegment.camera` is Frigate's own `camera` column verbatim, carried the
same way `ReviewEvent.camera` already is, so a future consumer needing
per-camera review attribution has the data without a wire-format change.

## Overlapping detections are suppressed on corner coordinates read as position and size

Frigate `v0.17.2`'s `__post_process_nms_yolo` (`frigate/util/model.py`, lines 187 to 226) turns
each candidate from centre-and-size into corners `(x1, y1, x2, y2)` (lines 200 to 206) and hands
that array to `cv2.dnn.NMSBoxes` (line 209). OpenCV's rectangles carry a position and a size
(`Rect_` fields `x`, `y`, `width`, `height`), so the suppression compares the rectangles
`[x1, x1 + x2] x [y1, y1 + y2]`. The width and height of a compared rectangle are the far
corner's coordinates, so a box far from the top left corner of the frame is compared as a much
larger rectangle than it is, and which detections survive depends on where in the frame they lie.

Two 40 by 40 boxes centred at `(100, 100)` and `(130, 100)` overlap by about 14% (`400 / 2800`)
as drawn, while the reading compares `(80, 80, 120, 120)` against `(110, 80, 150, 120)` and
measures exactly 50% (`10800 / 21600`), above the 0.4 suppression threshold, so Frigate returns
one row for the pair.

Corvette's contract: `corvette_yolo::decode` builds the suppression rectangles from the corner
coordinates `(x1, y1, x2, y2)` read as position and size, so Corvette and the current backing
return the same rows for the same model output; the test
`decode_feeds_the_suppression_corner_coordinates_as_frigate_does` and the fixture case
`quirk_nms_suppression` hold the behaviour. Suppressing on the real boxes returns different
rows, so Corvette makes that change only as its own separate, measured step after Frigate's
detector is retired, and a human decides when.

## The detection service answers the current tracked objects of one camera

`GET /corvette/api/v1/cameras/{camera}/objects` answers one camera's tracked objects as they
stand when the request is read: one JSON entry per live tracked object, in tracker order. The
object fields are the same values the replay record file writes per frame, so one parser reads
both.

The answer is `200` `{"objects":[...]}`, each object carrying:

- `id`: the tracker's per-object id printed as a decimal string (`ObjectView::id`, a `u64` at
  `crates/corvette-nvr/src/track/object_tracker.rs:74`). Clients treat it as opaque.
- `label`: the label the detector reported.
- `score`: the median of the object's recent score history: `Scores` computes it on update
  (`crates/corvette-nvr/src/track/score.rs`: `median` at line 11, stored at line 44, read by
  `computed` at line 58). The history holds the last ten scores. A frame on which the
  tracker holds the object but no detection matched it adds 0.0, so the median decays while
  an object goes unseen; Frigate v0.17.2 does the same (`frigate/track/tracked_object.py`
  `update`, which appends 0.0 when the object's frame time differs from the current frame's).
  The tracker's own view reports only the latest raw score, so the detection service keeps
  the history itself.
- `confirmed`: the sticky flag in the same `Scores` (`score.rs:49`, read by `confirmed` at
  line 68): it turns true the first time the median reaches the threshold and stays true for
  the object's life.
- `box`: `[x1, y1, x2, y2]` in 0-to-1 coordinates from the top left, so a client needs no
  detect size to place the box on a differently sized picture.
- `first_seen` and `last_seen`: Unix seconds as JSON numbers, the frames the object was first
  and most recently seen.
- `zones_now` and `zones_entered`: arrays of zone names. `zones_entered` only grows during the
  object's life; `zones_now` is this frame's set, as the zone contract below defines both.
- `state`: `stationary` when the object's motionless count after the frame
  (`ObjectView::motionless`, `crates/corvette-nvr/src/track/object_tracker.rs:86`) is at or above
  the camera's stationary threshold, otherwise `moving`, as the stationary contract below
  defines.

A camera that does not exist and a camera the caller's role may not see each answer `404`
`not_found` with the same `code` and `message`, as the still route does.

No usable configuration copy answers `503` `config_unavailable` under the condition the
cameras route states for it. When the API server cannot get a usable answer from the
detection service's local socket, the route answers `503` `detection_unavailable` ("The
detection service could not be reached."); the detection service's own answer never appears
in any response, and the reason is logged.

Detection off for a known camera answers `200` with `{"objects":[]}`; the detection status
route names the reason. The route accepts `GET` only, with the identity rules "Corvette's own API lives under
`/corvette/api/v1/`" states for every route.

## The detection service reports its own state

`GET /corvette/api/v1/detection/status` answers what the detection pipeline is doing for each
camera the caller's role may see, so a client can tell a quiet scene from a dead pipeline.
Per camera the entry carries:

- `state`: one of `running` (frames arriving and inferred), `waiting_for_frames` (detection
  on with no frames arriving), `inference_unavailable` (frames arriving while the worker
  cannot infer), `off` (detection switched off for the camera) or `failed` (the camera's
  pipeline met a fatal error and the service is restarting that camera's pipeline; the
  entry shows `failed` through the back-off wait and returns to `running` when a fresh
  pipeline runs).
- `fps_in` and `fps_processed`: the frames per second arriving and the frames per second
  processed;
- `frames_dropped`: frames a newer one replaced before the pipeline took them;
- `runner_restarts`: the service's count of restarts of this camera's pipeline, kept in
  the service across those restarts;
- `inferences_run` and `frames_without_region`: the region tensors the pipeline handed to
  inference, one request each (a frame whose inference fails counts all its tensors), and the
  frames that built no region to infer on, both counted since
  the camera's pipeline last started, so a quiet scene (frames arriving, no region, no
  inference) reads differently from a stalled worker (inferences sent, failures rising);
- `worker_state` and `worker_restarts`: the worker's state and its restart count;
- `worker_ms` and `roundtrip_ms`: the worker's own inference time beside the request's
  round-trip time, both in milliseconds, so slow inference and slow transport read
  differently; `lock_wait_ms`: the time a request waited for the shared worker link,
  measured beside `roundtrip_ms` and excluded from it;
- `running_revision` (PENDING until the service builds it): the revision the running
  configuration loaded at start; a client compares it with the read route's `ETag` to see
  whether a saved change still waits on a restart.

The numbers `fps_in`, `fps_processed`, `frames_dropped`, `runner_restarts`,
`inferences_run`, `frames_without_region`, `worker_restarts`, `worker_ms`, `roundtrip_ms` and `lock_wait_ms` are each subject to the
corpus replay run.

The detection service serves both routes on a local socket and the API server relays them,
so the API server stays the single public door (decided 2026-11-08). Both routes are
specified and not yet served; their fields are final only after the corpus replay run
amends them.

No usable configuration copy answers `503` `config_unavailable` under the condition the
cameras route states for it. When the API server cannot get a usable answer from the
detection service's local socket, the route answers `503` `detection_unavailable` ("The
detection service could not be reached."); the detection service's own answer never appears
in any response, and the reason is logged.

The route accepts `GET` only, with the identity rules "Corvette's own API lives under
`/corvette/api/v1/`" states for every route.

### The detection service logs each camera's lifecycle

The service writes one log line per camera state change, so `kubectl logs` shows when a
camera connected, stopped delivering frames or recovered without polling the status route.
Each line is a `detect` component line as `logging.md` defines: the camera name opens the
sentence and the event name follows it, so a source gap reads
`17:06:10 WARN  detect    front: source-gap no_frames_for_ms=15000`. A line holds the
camera name, fixed words and integers:

- `connected`: the first frame arrived (`first_frame`), or frames returned after a gap
  (`down_ms=<N>`);
- `source-gap`: frames stopped for `no_frames_for_ms=<frame timeout>`, logged once at the
  start of the gap;
- `inference-unavailable` and `inference-restored`: the worker stopped and resumed
  answering;
- `runner-failed` (`reason=pipeline-error`) and `runner-restart`
  (`restarts=<n> delay_ms=<ms> reason=build-failed|pipeline-error`): the camera's pipeline
  failed and the service restarts it after the back-off delay.

Alongside the state changes the service logs one line per confirmed object:
`object-confirmed` (`id=<n> label=<word> score_pct=<0-100> zones=<count>`) on the frame
where an object first reaches confirmation, and `object-ended` (`id=<n> label=<word>
seconds=<lifetime>`) when an object that had confirmed retires. These lines carry the
tracker's numeric id and the label in written form — letters, digits, `_` and `-`, or the
word `other` — so they add only fixed words and integers to a line.

No line carries a stream address, a user name, a password or the text of an error; the
camera's decoder error text never reaches the log. A camera pipeline restart builds a fresh
runner, so the first frame after a restart logs `connected` with `first_frame` and no
downtime figure; `runner-failed` and `runner-restart` precede it.

Finding: the line writer does not escape the camera name, so a name holding a quote or a
newline could forge a log line. The detection configuration check now rejects a camera
name outside ASCII letters, digits, `_` and `-` (rule text `name may hold only letters,
digits, _ and -`, which never echoes the name). The media bridge's own configuration and
the request path it logs as a unit are not covered by this rule; that is a separate
contract decision.

## The detection service reports performance figures

`GET /corvette/api/v1/performance` answers the metrics page's figures: worker load, request
times and host use over the last half hour, in one reply. The sampler takes one sample every
10 seconds and keeps the last 180 in memory, so a restart answers an empty ring and the ring
refills from there; the figures are Corvette's own measurements and the route has no Frigate
backing (the deployed Frigate has `/api/stats`, a latest snapshot, `/api/stats/history`, its
stored history, and `/api/metrics`, a Prometheus feed; the design reuses none of them).

The reply has three parts:

- `now`: `model` is the worker's model name from its health reply, absent until known;
  `now.device` names the device the detector runs on (for example the GPU's own name, or
  `CPU`), and is absent while `now.model` is; `sample` is the newest ring sample and is
  absent while the ring is empty. Its
  `worker_load_tenths` is tenths of a percent of the interval the worker spent inside
  requests (1000 is full); `request_mean_us` and `request_max_us` are whole microseconds
  and are absent when no request ran in the interval; `frames_dropped` counts frames a
  newer one replaced before the pipeline took them. `heap_in_use_mib` is the memory the
  NVR process's C allocator has handed out and `heap_free_mib` the memory freed into it
  and kept from the system, each in MiB rounded down; each key is present only with its
  figure. `gpu` carries the whole card's
  figures: `load_percent` is the mean, in whole percent, of the card-busy readings taken
  once a second inside the interval, `memory_mib` is the video memory in use at the
  interval's last reading and `memory_limit_mib` the card's total; each key is present
  only with its figure and the object is absent when none is. The card's figures cover
  every process using it, ffmpeg included, and come from the card's own driver files
  (`gpu_busy_percent`, `mem_info_vram_used` and `mem_info_vram_total` under
  `/sys/class/drm/card*/device`); a host without them reports them absent, and of several
  cards the one with the largest total answers. `containers` lists `nvr` (the NVR
  process's own figures) and `worker` (the worker reports these through its health reply),
  each with `cpu_usec` microseconds of CPU used in the interval and `memory_mib` working
  set, plus `cpu_limit_cores` in cores and `memory_limit_mib` when the container carries
  that limit; an unlimited limit is absent. `cameras` lists each camera live in the interval
  with `load_tenths`, `frames_in_per_s`, `frames_done_per_s` and `frames_dropped`; a
  switched-off camera carries `name` and `state` `off` only.
- `series`: `interval_seconds` is the sample spacing and the arrays beside it hold one value
  per sample oldest first, all the same length, with `null` where a sample has no value. The
  card's figures are the `gpu_load_percent` and `gpu_memory_mib` arrays, and the allocator
  figures are the `heap_in_use_mib` and `heap_free_mib` arrays.
- `sources`: a named source (`nvr_cpu`, `nvr_memory`, `nvr_heap`, `worker_cpu`, `worker_memory`,
  `gpu_load`, `gpu_memory`) marked
  `false` says the host did not provide it and the figures it feeds are absent rather than
  zero; an absent key means available.

The route takes no query parameters; any parameter answers `400` `bad_request` naming it. The
camera list follows the caller's role as the detection status route states: entries in config
order, cameras the role may not see absent, and a camera of the role that the ring does not
carry appears with `name` and `state` `off` only. Everything outside `now.sample.cameras`
passes through untouched. The detection service serves the route on its local socket and the
API server relays it under the same conditions as detection status, including `503`
`config_unavailable` and `503` `detection_unavailable`; an empty ring answers `200` with
`now` holding no sample and empty `series` arrays, which the page reads as "collecting". The
route accepts `GET` only, with the identity rules "Corvette's own API lives under
`/corvette/api/v1/`" states for every route.

## The detection service publishes metrics to local collectors

`GET /corvette/api/v1/metrics` on the detection service's status socket answers `200` with
the newest performance sample in the Prometheus text exposition format
(`Content-Type: text/plain; version=0.0.4; charset=utf-8`, `Cache-Control: no-store`): per
metric a `# HELP` line, a `# TYPE <name> gauge` line and the sample lines, label values
quoted and escaped, one trailing newline. The figures are the newest ring sample of "The
detection service reports performance figures", so the two routes never disagree. The route
serves operators' tooling, a cluster Prometheus and pod measurement — readers with no
browser session.

The route lives on the status socket alone: these figures carry no identity check, the socket
lives in `/run/corvette-nvr`, the NVR container's private mount that no other container
mounts, and nginx forwards only the public API socket and loopback ports, so nothing outside
the NVR container can reach it and the figures stay inside the pod while the public API keeps
its login rule. A future public
exposure needs an access token. The route accepts `GET` only — another method answers `405`
as on the other status-socket routes — and a query string is refused as on those routes. An
empty ring answers `200` with the single comment line `# no sample yet`.

Figures leave in base units: bytes for memory, seconds for times, ratios in `0..1`, cores in
cores. A figure whose source is off or whose value is absent is omitted; an absent figure
never appears as `0`. Metrics, each prefixed `corvette_`:

| Metric | Type | Unit | Shape | Source | Present when | OpenTelemetry equivalent |
| --- | --- | --- | --- | --- | --- | --- |
| corvette_nvr_heap_in_use_bytes | gauge | bytes | instant reading at the tick | the NVR process's C allocator report (glibc `mallinfo2`), held in whole MiB | when the allocator reports figures | none; custom name `corvette.nvr.heap.in.use`, unit `By` |
| corvette_nvr_heap_free_held_bytes | gauge | bytes | instant reading at the tick | allocator memory freed back and held from the system, same report | when the allocator reports figures | none; custom name `corvette.nvr.heap.free.held`, unit `By` |
| corvette_nvr_memory_bytes | gauge | bytes | instant reading at the tick | `memory.current` minus `inactive_file` from the NVR container's cgroup v2 files, held in whole MiB | when both cgroup figures are readable | `container.memory.working_set` (UpDownCounter, `By`) |
| corvette_nvr_memory_limit_bytes | gauge | bytes | instant reading of a set figure | `memory.max` from the NVR container's cgroup | when `memory.max` holds a number | `k8s.container.memory.limit.current` (UpDownCounter, `By`) |
| corvette_nvr_cpu_limit_cores | gauge | cores | instant reading of a set figure | `cpu.max` quota divided by its period; when the quota is open, the online core count from `/proc/stat` | when `cpu.max` is readable with a quota, or open with a core count | `k8s.container.cpu.limit.current` (UpDownCounter, `{cpu}`) |
| corvette_nvr_cpu_cores | gauge | cores | mean over the 10 s interval | the interval's delta of `usage_usec` in the container's `cpu.stat`, divided by the interval | when `cpu.stat` answers at this tick and the last; the start reads the baseline, so the first tick carries a figure too | `container.cpu.usage` (Gauge, `{cpu}`) measures cores the same way; `container.cpu.time` (Counter, `s`) is the cumulative form, counting CPU seconds over the interval |
| corvette_worker_cpu_cores | gauge | cores | mean over the 10 s interval | the worker's own CPU time from `/proc/self/stat`, carried in its health reply, delta divided by the interval | when the worker answers the health request with a CPU figure; its first reply after start carries `0` | `process.cpu.time` (Counter, `s`) counts cumulative CPU seconds; `process.cpu.utilization` (Gauge, `1`) reports the same delta per available CPU |
| corvette_worker_memory_bytes | gauge | bytes | instant reading at the tick | the worker's health reply `mem_current`: `memory.current` minus `inactive_file` from the cgroup of the reporting process, held in whole MiB. The worker answers from the NVR container's cgroup, so today this metric carries the same container figure as `corvette_nvr_memory_bytes` | when the worker answers the health request with a memory figure | `process.memory.usage` (UpDownCounter, `By`); the figure measures the shared container's `container.memory.working_set` |
| corvette_worker_memory_limit_bytes | gauge | bytes | instant reading of a set figure | `memory.max` of the worker's cgroup, carried in its health reply, held in whole MiB | when the worker answers health and its `memory.max` holds a number | `k8s.container.memory.limit.current` (UpDownCounter, `By`) |
| corvette_gpu_load_ratio | gauge | ratio 0..1 | mean over the 10 s interval | the once-a-second reads of the amdgpu driver's `gpu_busy_percent` for the largest card, averaged over the interval | when the driver answered at least one read in the interval | `hw.gpu.utilization` (Gauge, `1`) split by an `hw.gpu.task` attribute; Corvette's figure covers the whole card |
| corvette_gpu_memory_bytes | gauge | bytes | instant reading, the interval's newest driver read | `mem_info_vram_used` of the largest card under `/sys/class/drm`, held in whole MiB | when the driver reported used video memory since the last sample | `hw.gpu.memory.usage` (UpDownCounter, `By`) |
| corvette_gpu_memory_total_bytes | gauge | bytes | instant reading, the interval's newest driver read | `mem_info_vram_total` of the largest card, held in whole MiB | when the driver reported total video memory since the last sample | `hw.gpu.memory.limit` (UpDownCounter, `By`) |
| corvette_detector_load_ratio | gauge | ratio 0..1 | total over the 10 s interval, as a share of it | the interval's summed inference request round-trip times across all cameras, divided by the interval and capped at `1` | always with a sample | none; custom name `corvette.detector.load`, unit `1` |
| corvette_inference_request_seconds | gauge | seconds | mean over the 10 s interval | the interval's summed worker times divided by its request count | when the interval carried at least one request | none; custom name `corvette.inference.request`, unit `s` |
| corvette_inference_request_max_seconds | gauge | seconds | max over the 10 s interval | the largest single worker time recorded in the interval | when the interval carried at least one request | none; custom name `corvette.inference.request.max`, unit `s` |
| corvette_frames_dropped | gauge | frames | total over the 10 s interval | the cameras' dropped-frame deltas summed across cameras | always with a sample, `0` when nothing dropped | none; custom name `corvette.frames.dropped`, unit `{frame}` |
| corvette_camera_load_ratio{camera} | gauge | ratio 0..1 | total over the 10 s interval, as a share of it | that camera's request round-trip sum divided by the interval | one line per live camera; no line while no camera is live | none; custom name `corvette.camera.load`, unit `1` |
| corvette_camera_requests_per_second{camera} | gauge | frames per second | instant reading | the camera runner's status watch: frames received per second | one line per live camera; no line while no camera is live | none; custom name `corvette.camera.requests`, unit `{frame}/s` |
| corvette_camera_frames_done_per_second{camera} | gauge | frames per second | instant reading | the camera runner's status watch: frames processed per second | one line per live camera; no line while no camera is live | none; custom name `corvette.camera.frames.done`, unit `{frame}/s` |
| corvette_camera_frames_dropped{camera} | gauge | frames | total over the 10 s interval | that camera's dropped counter delta since the last sample; a counter that restarted with its camera counts the new run from `0` | one line per live camera; no line while no camera is live | none; custom name `corvette.camera.frames.dropped`, unit `{frame}` |
| corvette_sample_age_seconds | gauge | seconds | instant reading at request time | the span from the ring's newest sample to the request | always once the ring holds a sample; the figure growing says the sampler stalled | none; custom name `corvette.sample.age`, unit `s` |

Every metric is a gauge in a base unit: the sampler publishes interval figures from a
10 s ring, and a mean, max or total over one interval reads as a gauge. `camera` is
the only label, and its value is the camera name from the configuration. A collector
that wants rates reads the interval figures as given. Memory figures travel through
the sampler's whole-MiB storage, so byte metrics land on multiples of 1 MiB. The
OpenTelemetry mapping renames each figure at the collector; the measurement itself is
unchanged, and the Shape and OpenTelemetry columns note where a standard instrument
counts cumulatively over what Corvette reports per interval.

A name maps by replacing each underscore with a dot and moving the unit suffix into
the unit metadata: `corvette_nvr_memory_bytes` becomes `corvette.nvr.memory` with
unit `By`. The custom names above follow the same rule.

Every standard name in the table is read from one of these pages:

- https://opentelemetry.io/docs/specs/semconv/system/container-metrics/ (`container.*`)
- https://opentelemetry.io/docs/specs/semconv/system/process-metrics/ (`process.*`)
- https://opentelemetry.io/docs/specs/semconv/system/k8s-metrics/ (`k8s.container.*`)
- https://opentelemetry.io/docs/specs/semconv/hardware/gpu/ (`hw.gpu.*`)

## The detection service streams an event feed

The detection service publishes each camera's track events on a line feed served at
`GET /corvette/api/v1/events` over the service's local ipc socket (`--ipc-socket`); the
response is chunk-framed and carries one newline-terminated line per event for as long as
the consumer stays connected. This path answers two contracts on two listeners: the API
listener's reviews list ("Reviews list through `/corvette/api/v1/events`") answers the
review timeline as JSON for the browser, while this route streams newline-framed lines to
local consumers on the ipc socket. The consumer is the recorder
in the same process or a sibling container; it selects the socket with
`CORVETTE_EVENTS_SOCKET`. Built.

`crates/corvette-detect-proto/src/track_events.rs` defines the line once: a version byte, a
kind byte, tab-separated fields, and last a per-camera line sequence number that counts
every line of that camera, of any kind. A reader ignores fields past the ones it decodes.
Every kind frames its line with the camera first and the sequence last, so a reader that
cannot decode a kind still records that line's sequence before skipping it, and the next
line of the camera reads as continuous: new kinds reach old readers as ignorable lines.

- `s` and `u` carry a track's start and update (camera, track id, label, bounds, zones,
  first-motion and last-seen times); `e` carries its end (camera, track id). At the queue's
  soft bound start and end lines are never dropped: under subscriber queue pressure the
  update lines, motion ticks and alive lines are the droppable kinds, so a sequence gap
  alone never loses an event's existence. A subscriber that queues 4096 lines without
  reading is closed outright, which loses its queued lines of every kind; the consumer
  redials and its sweep closes the reviews the loss left open.
- `m` is a motion tick: one camera's motion trigger for one whole second, never repeated
  for the same camera and second.
- `a` is the alive line, one per camera per second — the detection side's own health
  signal. It carries the state (`ok`, or `unavailable` when the camera has no source, no
  inference or no recently processed frame), the monotonic frame counters
  `produced_through` and `processed_through`, the frames processed within the reported
  second, and a skipped span bounding the frames the pipeline never processed in that
  second (`0` for none).

A consumer proves detection kept up with a time span from the alive lines: the span is
proved when the alive lines' reported `second` (times 1000) advance one unbroken coverage
interval past the span's end, with every alive line `ok`, no skipped span inside the
interval, no counter turning back, no sequence gap and no silence over 3 s between
advances; `processed_through` itself is a frame counter the reader only uses to refuse a
line that turns back. Gated recording drops footage only over proved spans and keeps
everything an outage leaves unproved — the exception is `record.when_detection_down =
"drop"`, which drops a staged piece once its grace ends with no proof; see "Gated recording
holds undecided footage in memory".

## Gated recording holds undecided footage in memory

`record.mode = "events"` (camera file, built) records the camera to a staging directory on
a memory-backed filesystem and moves a piece to the block volume only when detection has
proved the piece should be kept. The camera file keys are
`crates/corvette-media-bridge/src/record_config.rs`; the decision pass runs on the index
writer's tick in `crates/corvette-media-bridge/src/gate_pass.rs`.

| Key | Default | Meaning |
|---|---|---|
| `record.mode` | `"all"` | `"all"` writes every piece straight to the block volume; `"events"` stages pieces in memory and gates each one |
| `record.keep` | `"detections"` | which review rows keep footage: `"detections"` (alerts and detections) or `"alerts"` only |
| `record.keep_motion` | `false` | a camera's motion seconds also keep the piece |
| `record.pre_roll_seconds` | `5` | the lead-in in seconds, 0-60 |
| `record.when_detection_down` | `"keep"` | both values wait the same grace window; after it `"keep"` moves the unproved piece to disk and `"drop"` drops it |
| `record.gate_enforce` | `false` | `false` is a dry run: every piece moves to disk and nothing is dropped |
| `record.motion_retention_days` | `7` | days the camera keeps footage, rows and strip pictures of the motion class, integer 0-3650; `0` never expires; deleting needs `storage.retention_enforce`, and enforced pressure deletion can remove footage inside its window when the disk runs low |
| `record.detection_retention_days` | `30` | the same for the detection class, the reviews of severity `detection`: a closed review keeps its footage, row and picture until its end plus this window; an open review keeps all of them |
| `record.alert_retention_days` | `30` | the same for the alert class, the reviews of severity `alert` |
| `storage.retention_enforce` | `false` | while `true`, deletion runs: footage, index rows, review pictures and strip pictures age out on the class windows, and low-disk pressure deletion can remove the oldest footage early; while `false`, footage and rows record intent only: the dry run logs what it would delete and touches nothing; strip picture hours are neither deleted nor logged |
| `storage.staging.path` | — | required when any camera uses events mode; startup refuses unless the path is a tmpfs mount |
| `storage.staging.max_mb` | `640` | staging cap in MiB, 16-65536 |
| `storage.index.dir` | the media directory | the directory holding `index.sqlite` with its write-ahead log and the camera switch state file, so a fast local disk can carry the WAL commits while footage stays on the media mount; created at startup when missing, and startup refuses when the directory cannot be created |
| `saved.max_disk_percent` | `30` | the share of the block volume the saved list may use, integer 1 to 90; a save that would take `saved/` to or past that share answers `409` `saved_full`, and nothing deletes to make room |
| `saved.warn_disk_percent` | `20` | integer 1 to 90, startup refuses one at or above `saved.max_disk_percent`; at or above it the Recordings page shows its warning line and a Save press first shows a confirmation naming the filling share |
| `scrub.enabled` | `true` | the camera keeps strip pictures; the strip writer reads it at startup, so a change takes effect at the next restart, and a camera with it off writes no pictures |
| `review.alert_labels` | `["person","car"]` | the labels whose events make a review an `alert` |
| `review.detection_labels` | every label | when present, only these labels' events create rows |
| `review.alert_seconds` | `40` | the alert inactivity cutoff in seconds, integer 1-3600; the contract for the in-progress build |
| `review.detection_seconds` | `30` | the detection inactivity cutoff in seconds, integer 1-3600; the contract for the in-progress build |
| `review.stationary_seconds` | `60` | seconds after which an object unmoved past the travel threshold stops counting as review activity, integer 1-3600; the contract for the in-progress build |
| `objects.track` | `["person"]` | the class names the camera tracks, lower-case slugs without duplicates; an absent `objects` table tracks person; a change takes effect at the next restart |

`record.keep_motion` is recommended on per camera where the investigation scenario
applies, so a motion moment that never became an event is kept as playable video beside
its strip pictures; the cost is every windy or rainy second on that camera, each kept as
video.

Each staged piece is a finished MP4 named `<start_ms>-<seq>-<end_ms>.mp4` under a
per-camera directory. The match window is the piece's own span padded forward by the
lead-in, and a review row overlapping it (per `record.keep` and `record.keep_motion`) keeps
the piece. A piece becomes droppable only once detection has proved the full proof span —
the piece start minus the lead-in through the piece's settle time (the piece end plus the
lead-in plus a settle window) — and proofs travel in the same write queue as the rows, so
the processor's reported time and the index agree. While proof cannot come — a detection
outage — the piece waits through a grace window, after which `record.when_detection_down`
decides. The staging cap counts a camera's open capture file as well as finished pieces;
crossing it moves the oldest finished pieces to disk early, so recording never stalls for
staging space. The contract for the build that follows: the accepted off of a
camera's privacy switch does not touch that camera's staged pieces; they follow the
rules above — "The enabled switch is a privacy mode" states the switch.

The platform provides the memory filesystem (`emptyDir` with `medium: Memory` on
Kubernetes, a sized `tmpfs` on Compose and podman — see "Deployment targets" in
[Architecture](architecture.md)), and its size must exceed `storage.staging.max_mb`, which
in turn must sit under the container's memory limit: memory-backed pages are charged to
that limit. When a container restarts with pieces still staged, the startup sweep moves
them to disk and logs each. Program logs carry the gate's exceptional decisions, each
with a fixed `gate` word; a drop the gate enforces is counted in the pass report and
not logged one by one. `gate-cap-move` is an
early move under the cap, `gate-swap` a staging mount that lets the host page staged
memory to swap, `gate-staging-unreadable` a camera's staging listing that cannot be
read (at startup, and once when a failure streak starts) and `gate-staging-readable`
one that can be read again, `gate-move-failed`, `gate-drop-failed` and
`gate-query-failed` failed
moves, drops and match queries, and the startup sweep words: `gate-leftover` a leftover
moved to disk, `gate-leftover-present` a leftover whose row is already there,
`gate-leftover-unreadable` and `gate-leftover-failed` leftovers the sweep could not read or
could not move, and `gate-part-removed` and `gate-part-failed` the open `.mp4.part` capture
the sweep deletes and a failed such delete.

### Footage, rows and pictures age on three class windows

Each camera declares `record.motion_retention_days`, `record.detection_retention_days` and
`record.alert_retention_days`, and a `0` window never expires. A camera file carrying
`record.retention_days`, `record.event_retention_days` or `scrub.retention_days` is refused with a
message naming the three class keys, and one carrying `scrub.pictures_per_second` is refused
with a message that the picture rate follows detection activity and no key configures it.

Corvette recomputes on every expiry pass which classes touch each piece and each strip hour:

- A motion row touches the pieces that contain its second. A review row of severity `detection`
  or `alert` touches the pieces and hours it overlaps, and an open review reaches as far as its
  last activity.
- An open review of a class keeps what it touches. A closed review keeps it until its end plus
  its class window. Motion keeps a piece until the piece end plus the motion window.
- Footage no class keeps, whether no class touches it or only closed reviews past their window do,
  ages at its end plus the camera's smallest non-zero class window and never expires when all three
  are `0`; a released piece therefore goes within 120 s of its review's release.
- A piece or strip hour ages out once every class that touches it has stopped keeping it. A
  detection review raised to `alert` moves its footage, pictures and row to the alert window.
- Index rows age on their own class: a closed `detection` review at the detection window, an
  `alert` review at the alert window, a motion row at the motion window from its second, and an
  event row from its own end at the longer of the detection and alert windows, never when either is
  `0`. An open review or an open event never ages.
- Disk pressure uses the same rule. The free-space floor is the bytes recorded in the last hour, or a
  fixed allowance per recording camera before an hour exists, plus the last hour of strip pictures;
  the hard floor is a quarter of it. Below the floor pressure takes expired footage and strip hours,
  oldest end first, until free space reaches the floor; below the hard floor it takes the oldest
  remaining footage and strip hours, open reviews included, never inside a camera's newest hour.
  Class membership is read only once free space is below the floor.
- A strip hour follows the same rule over the hour's span. A class touches an hour only through a
  live piece row it touches in that hour, so an hour whose pieces pressure already took, or a gap,
  ages at the fallback window. A strip expiry pass that cannot read the recording index removes
  nothing.
- The expiry pass refuses a camera whose pass would remove more than 90 percent of its pieces, the
  strip expiry pass one that would remove more than 90 percent of its hours, and an expiry pass stops at
  its 5 s budget, leaving the row prune to the next pass.
- A camera that is not recording is not aged.

The Events page asks the `clip-link` route for each motion card. A `not_found` answer removes the
card and the page remembers the absence, except for a window that ended within the last 180 s
(the 60 s gate grace plus the 120 s piece bound), whose footage may still be staging: that card
stays and the page re-asks its link, at most once every 30 s for that window. A failed request
keeps the card, and the page re-asks it at most once every 30 s for that window. A motion card whose window overlaps a same-camera
review with a stored picture shows that review's boxed picture, that of the earliest such review
when several overlap; otherwise the card shows the link's `still`, and where the link carries
none it keeps its placeholder. The filter runs before the empty heading and the
compact count, so both match the cards shown.

## The detection configuration is read, validated and applied through the API

Three routes read, dry-run and change the saved detection configuration. The API server
relays all three to the detection service over its local socket, and the detection
service validates and writes the file; an applied configuration takes effect at the next
service restart; the file lives with the service that loads it, and Corvette's process is
its only writer (issue 32, decided 2026-11-19).

`GET /corvette/api/v1/detection/config` answers the saved configuration as JSON in the
loader's value form — the shape `Config::to_value` produces
(`crates/corvette-nvr/src/detect/config.rs:144`): top-level `worker_socket`, `labels`,
`deadline_ms` and a `cameras` array. The answer is the normalized value: defaults the
file omits appear filled in (`confirm_threshold` 0.7, `pad_pixels` 16, `config.rs:381,290`).
The response carries the configuration's revision in an `ETag` header and follows the
shared response rules "Corvette's own API lives under `/corvette/api/v1/`" states: JSON,
`Cache-Control: no-store`.

`POST /corvette/api/v1/detection/config/validate` takes the same value form as its body
and runs the loader's complete rule set against it — `Config::from_value`, every rule
behind one entry point (`config.rs:87-90`) — while changing nothing: no file write, no
pipeline touch. Success answers `200`
`{"valid":true,"restart_required":[<restart-required paths>]}` — every changed path in
the proposal — every change takes effect only after a restart — naming each added,
removed or changed camera as `cameras[<name>]` and each changed top-level field as its
key; the array is empty when the proposal changes none — and
failure answers `422` `invalid_config` with every violation listed together (the error
body below).

`PUT /corvette/api/v1/detection/config` replaces the configuration as a whole: the body
is the entire desired value form and the request carries, in `If-Match`, the revision it
was based on. Success answers `200`
`{"revision":"<new>","restart_required":[<changed paths>]}`: every change is
restart-required, and `restart_required` names every changed path, each added, removed
or changed camera as `cameras[<name>]`; the body's `revision` is the token for the next
`If-Match`. The apply `200` carries the new
revision in its body only and sends no `ETag` header: RFC 9110 §9.3.4 forbids a
validator in a successful `PUT` response unless the saved representation is identical
to the content received, and the saved form is normalized. Re-applying identical
content against
the current revision changes nothing and answers that same revision. A retry whose first
attempt already succeeded carries the pre-apply revision and answers `412` like any
stale write; the `412` body carries the current configuration value in its `config`
member and the current revision in its `revision` member, so a client compares `config`
— once its omitted defaulted fields are filled in — against the normalized form the
read route returns, recognizes its own completed write, and retries with `revision`
without a second request.

The revision is one strong token for the saved file: `sha256:<hex>` over the saved file
bytes, quoted in `ETag` and `If-Match` exactly as RFC 9110 defines for lost-update
prevention. A `PUT` whose `If-Match` does not match answers `412` with nothing written
and nothing applied; a `PUT` without `If-Match` answers `428`, because unconditional
writes are never applied — which is what RFC 6585 added 428 for. `If-Match` carries one
strong revision tag; `*` and a list of tags never match, so they answer `412`, and a weak
tag (`W/"…"`) never matches. The file is written through a temporary file in the same
directory, synced, then renamed over the original; the containing directory is not synced,
so a `200` survives a process crash but a power loss in the instant after it can restore
the previous file. The next read then shows the previous revision, and a client that
retries with its saved revision is answered by the same rules.

`GET /corvette/api/v1/detection/config/schema` answers the schema document, so editors
get completion and hover against the live deployment; one more `GET` under the existing
prefix needs no nginx change. The served copy must stay the tested copy: the loader does
not read the schema at runtime and a test checks agreement
(`crates/corvette-nvr/tests/config.rs:495-498`). The schema declares its dialect at
JSON Schema 2020-12 (`docs/design/detection-config.schema.json:2`) and gains a stable
`$id` equal to this serving URL, keeping `additionalProperties: false`, which is the
right closure while the schema is one plain object.

`POST /corvette/api/v1/cameras/<name>/enabled` is the camera's privacy switch: it sets
the camera's runtime `enabled` state, and "The enabled switch is a privacy mode" below
states what each state means for that camera.
The body is one JSON object whose single member is the boolean `enabled`, and
re-applying the state a camera already has answers the same `200`. The route carries
the same admin gate as the configuration write: a caller whose role is not `admin`
is answered `403` before anything is forwarded, and a caller without an identity
(in `headers` mode, without `Remote-User`) is answered `401`. The API server relays the request to the detection service over
that service's local socket, and the relayed request carries its own auditable
`Remote-User` naming who switched the camera; the service's answer passes through
unchanged: `200` `{"camera":"<name>","enabled":<bool>}`, `400` for a body that is
not one boolean `enabled`, `404` for an unknown camera, `405` for any method other
than `POST`, and `503` when a failed camera start, an unreachable socket, a refused
connection or an unset socket stops the switch from landing. Switching a camera back
on restarts it from the plan the process started with, so a switch never mixes with a
configuration change made while cameras run.

The camera list `GET /corvette/api/v1/cameras` reports each camera's effective
`enabled` state: the boot value with this route's runtime switch on top. The boot
value is the camera file's value today, and "The enabled switch is a privacy mode"
states the boot value once the runtime state file exists: that file's entry for a
camera that has one, else the camera file's value, and every camera off after a
fail-closed start. The API server reads the detection
service's status answer, and a
camera whose state is `off` there shows `enabled: false`.
The status is the flag's only carrier to the list: a camera the status does not
name keeps the boot value; without a detection socket the list shows the boot
values; the contract for the build that follows changes an unreadable status to
show the boot value, and "The enabled switch is a privacy mode" states the
fallback both ways.

### The enabled switch is a privacy mode

What exists today: the camera list and the status route read the runtime switch
from a fresh detection status read on every request; the camera-still, scrub, picture and
range-still routes read it through the two-second cached read and answer
`no_picture` for a switched-off camera, while the status route answers
`off_by_choice`; an off stops that camera's detection; MQTT publishes the
camera's `enabled/state`, clears the retained snapshot and still at OFF and at first
connect for a camera that starts off, and its still loop skips a switched-off
camera; the health line shows "Off by choice". Everything else in this subsection
is the contract for the build that follows.

The runtime `enabled` switch is the camera's full privacy mode. An accepted off
closes the camera entirely: detection stops, the camera records nothing, no strip
pictures are made, no live window is served, the still, scrub, picture and range still
routes answer `no_picture`, and the camera publishes no snapshot or still on
MQTT. The camera stays a camera: it keeps its name, its configuration entry and
its place in every list, and the status route answers the neutral `off_by_choice`
for it — the health line shows "Off by choice", a healthy reading.

Footage recorded before the switch stands exactly as it is: the playlist and
download routes keep serving it, and coverage while the camera is off is a gap
there like any other — uncovered instants answer the way this file already
answers an uncovered instant. Strip pictures and range stills are the camera's
pictures: while the switch is off the scrub, picture and range-still routes refuse
the camera with `no_picture`, and recorded footage answers again once the switch
is back on.

An accepted off settles what is in flight for that camera, except staged pieces.
Pieces staged before the off are not dropped at the off: with detection stopped no
proof arrives for them, so each waits out its grace window and
`record.when_detection_down` decides it, which can write the footage still staged at
the off, about the lead-in plus the settle window before it, to disk. The camera's open review closes at its last activity
plus its severity's cutoff — the same close rule, executed at the accepted off
instead of waiting for the next sweep. The camera's retained MQTT picture topics
are cleared with retained empty payloads at the off, so the broker holds no
picture of a camera in privacy mode: the snapshot topic and the still topic are both
cleared, whatever the stills settings, at the off and at connect for a camera that
starts off. A still capture that finishes after the off publishes nothing.

The switch persists across a restart. Each accepted toggle writes the runtime
state file first and applies to the camera after: the write goes through a
temporary file and a rename in the same directory, records every camera's current
switch state, and a failed write answers `503` and changes nothing, the same
answer as any switch that does not land. The
file lives in the data directory that holds the recording index and carries the
switched state per camera. At startup the file is read before cameras start, and
its entry overrides that camera's `enabled` value from the camera file; a missing
file or a missing entry leaves the camera file's value in place. A file that
exists but cannot be read or parsed fails closed: every camera starts off until
the operator toggles it on, and the failure is logged once; the first toggle's
write records every camera's current state, so a camera that fail-closed left off
is written off and stays off. Once the startup reading is settled the service logs one
`cameras` component line as `logging.md` defines, reading `on: <names>` and `off: <names>`
separated by three spaces, each side listing the cameras in camera file order and an empty
side reading `none`; a camera off
by the state file or by its camera file value appears there as off, never as a fault.
The camera file stays
the operator's intent throughout; a toggle writes the state file alone, so
removing the state file returns every camera to the camera file's values. An
entry whose camera no longer sits in the camera file is ignored at startup and
dropped at the next write. The state file's entry holds the camera's latest
toggle and outranks the camera file's `enabled` for as long as the entry exists;
a toggle updates the entry.

Every answer that reads a camera's on-or-off state — the status route, the camera
list, the still, scrub, picture and range still routes, the live transports and the MQTT
still loop — reads this one runtime switch. When the detection status read fails
or no detection socket exists, the routes that read the switch fall back to the
boot value, the value the camera started with. Today that is the camera file's
value, except the camera list, which shows every camera off on an unreadable
status; the contract for the build that follows makes the boot value the state
file's entry for the camera, else the camera file's value, and every camera off
after a fail-closed start.

## The configuration routes answer with these codes and one error body

- `200` — read succeeded; validate passed; the apply wrote the saved file; the applied
  configuration takes effect at the next restart of the detection service.
- `400` `bad_request` — the body is missing, not JSON, not a JSON object, or over the
  service's body-size bound, 256 KiB; the bound exists so a stalled or oversized writer
  cannot grow the service unboundedly, and is sized for a hand-authored detection
  configuration (tens of cameras).
- `401` `unauthorized` — no identity (in `headers` mode, no or empty `Remote-User`), exactly as every route today.
- `403` `forbidden` — the `PUT` configuration route and the caller's role may not write.
- `412` `stale_revision` — `If-Match` does not match the current revision; nothing was
  written and nothing was applied; the body carries the current configuration value in
  `config` and the current revision in `revision`.
- `422` `invalid_config` — the value failed validation; the error body below.
- `422` `{key}_not_allowed` — the body carries a file-only key: `access`, `media`, `mqtt`, `web`,
  `display`, `order`, or a camera's `source` table; the code names the key
  (`source_not_allowed` for `source`); answered before validation, nothing was written,
  and the body echoes no submitted value.
- `428` `revision_required` — `PUT` arrived without `If-Match`, answered after
  validation in the apply order below.
- `503` `detection_unavailable` — the detection service could not be reached over its
  local socket; the same condition and code the two detection routes already define
  ("The detection service could not be reached.").
- `500` `apply_incomplete` — the file write failed and nothing took effect: the saved
  file and the running configuration stand unchanged — a write failure changes
  nothing — and `500` `apply_incomplete` names the file that did not land.

Errors are RFC 9457 problem details, `application/problem+json`, carrying `type`,
`title`, `status`, `detail` and `instance`, plus two extension members: the stable
string in `code` (`invalid_config`, `stale_revision`, …) and, on validation failures,
`errors`. One validation failure answers, as an example:

`{"type":"<problem type>","title":"<problem title>","status":422,`
`"detail":"2 configuration errors","code":"invalid_config","errors":[`
`{"path":"cameras[1].fps","rule":"expected an integer, found a string","found":"a"},`
`{"path":"cameras[0].area.polygon","rule":"expected at least 3 points, found 2","found":2}]}`

`path` is the loader's own path style — dotted keys, bracketed indices, built by `dotted`
and `indexed` (`config.rs:514-530`) — so `cameras[1].fps` names the same place in the
file, the value form and the schema. `rule` is the loader's one-line message
(`unknown key`, `missing`, `duplicate camera name "front"`). `found` carries the value
found where a scalar one exists, and `allowed` carries a closed set or range where one
applies (fps bounds, threshold bounds, known key names). A file that does not parse to
TOML at all answers one entry with an empty `path` and the loader's syntax message,
which already names line and column (`toml line 4 column 9: ...`, `config.rs:166-175`).
Validation reports every violation found in the document, collected in one pass, so a
multi-typo fix takes one round trip; the loader returns on the first rule violation today
(`config.rs:87-89`), so accumulating them is a loader change. Field-locating diagnostics
serve both audiences a change can come from: a person fixes a form and a model fixes its
next attempt from the same field.

The pre-routing identity answer keeps the shared `{"code","message"}` shape: its body
must be identical for every path, so an unauthenticated caller learns nothing about
which routes exist (this file, "Corvette's own API lives under `/corvette/api/v1/`");
problem details appear only on responses a route reaches. The two existing detection
routes answer `{"code","message"}` today; moving them to problem details is a later
step of its own, and until then their `503` `detection_unavailable` keeps that body.

## An apply runs in one numbered order and takes effect at the next service restart

Every configuration change takes effect at the next service restart (human decision
2026-11-20); an apply touches no running pipeline.

Restart-required is the whole configuration: the three top-level fields and every field
of every camera entry — added, removed or changed — take effect at the next service
restart. The response shape is stable across changes to the set, and a restart stays
out of band: an operator or their platform performs it, never a route.

One apply runs this order. The API server performs step 1 and relays; the detection
service performs steps 3 to 7:

1. authenticate — the identity rule "Corvette's own API lives under
   `/corvette/api/v1/`" states (the stored role in the cookie modes); a role not allowed to write answers `403` here;
2. the API server relays the request to the detection service over its socket;
3. parse and validate the body with the same rule set the dry run uses;
4. take the service's single apply lock;
5. check the revision against the saved file; a missing `If-Match` answers `428` here;
6. diff the proposal against the saved value: the changed paths answer as `restart_required` and as the audit entry's summary;
7. write the file last.

Concurrent applies serialise on the lock at step 4: the second reaches step 5 only after
the first finishes and then sees the first's new revision, which closes the
check-versus-write race. An apply that refuses writes nothing and touches no running
pipeline; the new configuration takes effect only as a whole, at the next service
restart.

An apply never touches a running pipeline: each camera keeps its pipeline until the
service restarts, so no apply leaves a camera without detection. A camera's pipeline is built fresh at service
start; that pipeline start restarts the camera's tracking and object ids begin anew.
Adding, removing or changing a camera answers `restart_required` naming `cameras[<name>]`;
the frame-delivery registry is fixed at startup
(`crates/corvette-media-bridge/src/restream_provider.rs:39-40`) and is built by the media
bridge: `MultiCameraProvider::register` fixes the camera set at startup
(`crates/corvette-media-bridge/src/restream_provider.rs:37-47`), so a camera added to the
file is served frames only once the media bridge also restarts; a detection-service
restart alone leaves it outside the registry, the media bridge and the detection service
being separate processes (`docs/design/detection.md:139-148`,
`docs/design/architecture.md:131`); whether anything restarts the media bridge together
with the detection service is UNVERIFIED; the operator action that brings a camera change
into effect is a restart of the pod, which restarts every container together.

ASSUMPTION (to confirm): the saved file declares TOML 1.1.0 as its version. The write
edits the file in place with `toml_edit`, so comments, key order and spacing outside
the changed values survive; a comment attached to a value the change itself rewrites
is not promised, because assigning a value replaces that value's decoration. The
whole-camera rewrite keeps the comments around it, proven in
`crates/corvette-nvr/tests/config_file.rs` (`rewriting_a_camera_keeps_comments_elsewhere`).
The writer (`render`) emits exactly one
trailing newline and a defined key order, so a save whose content has not changed keeps
one revision; plain `toml_edit` output does not hold a missing trailing newline or
dotted-key order stable. The current `toml_edit` release reported upstream
(`0.25.19+spec-1.1.0`) is UNVERIFIED as current; the lock is settled: `Cargo.lock:3404`
pins `toml_edit 0.25.13+spec-1.1.0`, which already parses and writes to the 1.1.0 spec.

A file-write failure changes nothing: the saved file and the running configuration stand
unchanged, the answer is `500` `apply_incomplete` naming that the file did not land, and
the service logs it. Because the revision is the file's hash, the saved file and its
revision stand unchanged and the next apply at the current revision passes step 5. The
running configuration is what the service loaded at start; a successful apply makes the
saved file newer than it by design, and the next service restart loads that file — a
saved change is never dropped.

A successful apply records one structured audit entry in the service's log: who
(`Remote-User`), when, the previous and new revision, and a summary of the changed
paths — nothing secret, which the configuration format guarantees by construction. An
API audit-log precedent for mutating APIs backs this entry; that precedent's citation
404'd when the research read it — UNVERIFIED.

## Configuration reads carry no address or credential, and writes need the admin role

The identity rules "Corvette's own API lives under `/corvette/api/v1/`" states apply:
nginx runs an identity check (a subrequest to Frigate's `/auth` today) and sets
`Remote-User` and `Remote-Role` from its response, so a browser cannot supply them, and
the identity arrives on headers from nginx, unspoofable from outside the `frigate`
container because the service binds a Unix socket file in a volume shared only with
that container, where nginx runs. In the default `headers` mode that check is all the
authentication there is: a request reaching the service with a missing or empty
`Remote-User` gets `401` whatever the path, and the role filters which cameras read
routes show. In the cookie modes the service authenticates its own signed session token
as the auth section states, so identity no longer arrives only on headers.

A write demands more than a read: a `PUT` from a role that is not `admin` answers
`403` `forbidden` — the forwarded `Remote-Role` for a forwarded identity, the stored
role for a session-token caller. The `admin` string is the role value the current
backing's identity check writes into `Remote-Role`; Corvette's own role names are the
human's to set. One change remains in this contract's implementation: nginx's
`location ^~ /corvette/api/` block forwards `PUT` and `POST` (it answers `403` to other
methods today); the service's request parser already accepts them on these routes with
a bounded body. The proxy also strips any client-supplied `Remote-User` or `Remote-Role`
before setting them — a requirement of this contract; UNVERIFIED whether the deployed
nginx already does, settled by reading the `proxy_set_header` lines of the
`/corvette/api/` location in the deployed configuration.

The current backing shows why the write permission is explicit: its config-write
endpoint was once reachable without authentication (GHSL-2023-198) and its raw-config
read leaked secrets to low-privilege readers (CVE-2026-33469) — advisory- and
doc-sourced, UNVERIFIED against the deployed revision. It saves whole-file YAML on
every UI write with no revision guard between two writers (`PUT /api/config/set`; the
whole-file and no-guard details are UNVERIFIED against the deployed revision), and it
can restart broadly on a saved change while flagging restart-required fields in its
editor (docs-sourced; the one-camera-change-restarts-the-system pain is its issue
#16492 — UNVERIFIED against the deployed revision). Corvette's detection adopts the
restart-on-camera-change model by decision (2026-11-20), at the detection service's own
restart.

No response ever carries a stream address or a credential. The served configuration
view has no field that could hold one and none is ever added to it, in any API or MCP
result (issue 32): the stream's `host`, `path`, `username` and inline `password` live in
the camera file only, which no route serves, and no route, log line, error message or
contract response carries a password or a stream address. A camera entry names its
source by the camera name alone — the base of the restream provider's stream name
`<name>_sub` — and the read response, the validate body and every tool result share
that one shape.
The detection service dials the sub-stream `rtsp://<restream-address>/<name>_sub` with
the camera's `name`; the address comes from the service flag `--restream-address
HOST:PORT`. An enabled camera now carries its own `source`, so the restream address
applies only to a disabled camera's plan. Where stream addresses live — the delivery
layer's own configuration — is outside this contract.

## The MCP server administers the detection configuration

The MCP server is a separate process over the public API (issue 32); it authenticates
to `/corvette/api/v1/` like any other client, and that it holds no privileged path into
the detection service is a reading of the issue's words "over the public API", not a
recorded decision. It connects over stdio, launched as a local subprocess by the MCP
client, and reads a service-account credential from the environment; the
stdio-credentials guidance is quoted directly from the MCP authorization page (primary).
The audience this transport suits — one operator and one MCP client — is UNVERIFIED
(no record found). OAuth 2.1, RFC 8707 resource indicators and RFC 9728 are quoted
from the MCP authorization text, primary; the PKCE and `401` plus `WWW-Authenticate`
resource-metadata discovery that a later HTTP transport would use come from secondary
sources and stand as direction, not settled text. The spec revision relied on is the
current 2026-07-28.

It exposes the four intent-level tools issue 32 named; a fifth is not justified, because
the four close the read-validate-apply-check loop as far as the saved file reaches:
`read_detection_config` reads the saved configuration and its revision,
`validate_detection_config` validates the proposal, `apply_detection_config` writes the
file, then a further `read_detection_config` reads the configuration back to confirm the
saved revision; `read_detection_status` answers detection state only — the status
route's `running_revision` member tells a client whether the running configuration is
the saved one — and every applied change takes effect at the next service restart.
Endpoint-mirroring is the documented anti-pattern (relayed through secondary sources). Each tool's `inputSchema`
and `outputSchema` are JSON Schema documents derived from the route bodies above:

- `read_detection_config` — input `{}`; output `{config, revision}`: the read route's
  body plus the revision it carries. Annotated read-only.
- `validate_detection_config` — input `{config}`; output `{valid, restart_required}` on
  success, or the full `errors` list as a tool-execution error on failure. Annotated
  read-only.
- `apply_detection_config` — input `{config, revision}`; the server places the revision
  on `If-Match` and puts the configuration in the body, the route's whole value form;
  output is the apply response `{revision, restart_required}` as the `PUT` route defines
  it: `restart_required` names every changed path, and the change takes effect at the next
  service restart. The one tool that changes state. Annotated `destructiveHint` and
  `idempotentHint`, and the server requests a form-mode elicitation confirmation before
  each apply; elicitation is a client capability, so the request reaches a human when
  the client implements it. Annotations are hints and clients must treat them as
  untrusted, so enforcement stays in the API's own authentication and admin-role rule.
- `read_detection_status` — input `{}`; output is the detection status route's body, so
  the model can tell a quiet scene from a dead pipeline before proposing a change.
  Annotated read-only. Its route, `GET /corvette/api/v1/detection/status`, is specified
  and not yet served; the tool ships with it.

The server is read-only by default (issue 32): the advertised tool list omits
`apply_detection_config`, and the server's documentation names how writes are turned on.
A validation failure returns as a tool-execution error whose content is the `errors`
list — the spec assigns execution errors exactly that role: actionable feedback a model
can use to self-correct — while malformed requests stay protocol errors. Human
confirmation before `apply_detection_config` sits with the client, where the spec places
it; the server's elicitation request sits on top of that.

The server has no tool that yields stream addresses or credentials — the contract gives
it no shape that contains one — and tool results carry JSON values, never stream bytes
or pictures, and no tool returns a stream URI: stream addressing belongs to the
delivery contract. No normative prohibition on embedding streams was found in the spec
— that rule is marked UNVERIFIED — so "no stream in any tool result, ever" stands as
this contract's own rule.

Implementation status: the three configuration routes, the schema route and the MCP
server are specified and not yet served.

## A tracked object is stationary when its motionless count reaches the threshold

The tracker in `crates/corvette-nvr/src/track` follows five tracking rules; the first, second and
fourth part from Frigate `v0.17.2`. Each is held by the named test. The tracker's
stationary state counts motionless frames and is its own measure; the review
grouping rule counts unmoved centre travel instead, as "Reviews open, extend and
close on camera activity" states:

- **One stationary comparator.** Frigate compares in three places: the tracker decides
  with `motionless_count >= threshold` before counting the frame
  (`frigate/track/norfair_tracker.py:456-459`), the frame loop that builds the stationary
  set uses `>=` (`frigate/video.py:874-875`), and the object's own flag `is_stationary` uses
  a strict `>` (`frigate/track/tracked_object.py:432-434`). Corvette uses `>=` only:
  `motionless >= after` at `crates/corvette-nvr/src/track/stationary.rs:221` ports the
  tracker's comparison, and every later stationary decision applies the same `>=` to the
  count after the frame. The test `stationary_threshold_is_crossed_on_the_exact_frame`
  (`crates/corvette-nvr/tests/object_tracker.rs:1511`) holds the motionless count on each
  frame around the threshold.
- **The median of an even count averages.** Frigate's `median_of_boxes` returns the entry at
  index `int(len / 2)` of the area-sorted list (`frigate/util/object.py:355-358`), the
  upper-middle box when the count is even. Corvette's `median_box` averages the two middle
  boxes edge by edge for an even count (`crates/corvette-nvr/src/track/stationary.rs:110`, the
  even branch at lines 129-135). `tools/goldens/track_stationary.py` runs Frigate's own
  stationary code with `median_of_boxes` replaced by the ordinary median (header lines 5-16),
  and `fixture_matches_the_real_library` (`crates/corvette-nvr/tests/stationary.rs:947`)
  replays the golden fixture bit for bit.
- **The expiry cap is per label and expires only capped labels**, as in Frigate's
  `is_expired` (`frigate/track/norfair_tracker.py:427-443`). `max_frames` is an optional
  per-label cap with an optional default (`max_frames_default: Option<u64>` and
  `max_frames_overrides` at `crates/corvette-nvr/src/track/object_tracker.rs:27-28`, resolved by
  `max_frames_for` at line 461); an object retires once `motionless - after > max_frames`
  (`crates/corvette-nvr/src/track/stationary.rs:250-251`). The tests
  `moving_sibling_survives_the_cap_retirement` and `object_without_a_cap_never_retires`
  (`crates/corvette-nvr/tests/object_tracker.rs:1527`, `:1541`) hold both halves.
- **Retiring an object removes one track.** Frigate's `deregister`
  (`frigate/track/norfair_tracker.py:300-320`) rewrites the tracked-object list of the
  tracker that serves the label (the label's own tracker, or the shared default tracker for
  a label without one, `norfair_tracker.py:248-259`) when the label has a `max_frames`
  value, keeping only entries that are not the retiring one and carry a negative hit
  counter (line 317), so every other live track on that tracker disappears in the same
  call. Corvette's `Tracker::remove`
  (`crates/corvette-nvr/src/track/tracker.rs:118`) removes the track carrying the requested id and
  leaves every other track alone, same-label live tracks included:
  `removes_only_the_named_track` and `removal_keeps_other_live_tracks_of_the_same_label`
  (`crates/corvette-nvr/tests/remove.rs:60`, `:141`) hold it.
- **One id counter, shared**, as norfair 2.3's class-level counter is (`tracker.py:389`,
  `:427-430`; Frigate pins `norfair == 2.3.*`). The per-object id counter is a single
  `IdSource` (`crates/corvette-nvr/src/track/tracks.rs:35`) that the object loop hands to every
  per-label
  tracker and to the fallback tracker (`crates/corvette-nvr/src/track/object_tracker.rs:114`,
  used at lines 252 and 259), so ids stay unique and never repeat while one source lives.
  `ids_count_per_source` (`crates/corvette-nvr/tests/track.rs:310`) holds the per-source
  counting; `two_same_label_objects_registered_in_one_frame_get_different_ids`
  (`crates/corvette-nvr/tests/object_tracker.rs:1629`) holds fresh ids for new objects.

## A zone counts the consecutive frames an object's foot is inside

Frigate `v0.17.2` decides zone membership in the zone section of `TrackedObject.update`
(`frigate/track/tracked_object.py:183-298`). The tested point is the box's bottom centre —
centroid x and the box's lower edge (`tracked_object.py:185`) — and inside or on the edge
counts as inside (`cv2.pointPolygonTest(...) >= 0`, line 198). Each frame's score is the
stored presence plus one (line 195); an inside frame stores it while it is below the zone's
inertia (default 3, `frigate/config/camera/zone.py:29-33`; line 287), so the stored presence
stops at inertia minus one once the object enters, and the outside branch counts it down
only while the score is below inertia (lines 290-291). After the first entry the presence
never decays, so a re-entry after a long absence waits no frames.

Corvette's contract: `ZoneSet::observe` decides membership from the box's bottom centre
(`crates/corvette-nvr/src/track/zones.rs:42`); any frame outside the polygon resets the counter to
zero, and entry needs `inertia` consecutive inside frames (lines 55-58). `entered` only grows
— a zone name is added once and never removed (lines 60-61) — and `current` is rebuilt fresh
every frame (line 48). Loitering, per-zone object filters and speed zones sit outside this
contract, and the cameras' live zone configuration uses none of them. Polygons arrive as
relative 0-to-1 vertices and are converted to pixels with truncation
(`polygon_from_relative` at `zones.rs:77`, truncation at line 98).

The golden `tools/goldens/track_zones.py` runs Frigate's own zone section unchanged apart from
the single change, `self.zone_presence[name] = zone_score - 1` replaced by
`self.zone_presence[name] = 0` (lines 289-291; header lines 3-18), so a zone counts
consecutive inside frames and any outside frame resets. The tests
`fixture_rows_replay_frame_by_frame` and `hand_written_scenarios_replay`
(`crates/corvette-nvr/tests/zones.rs:412`, `:453`) replay
`crates/corvette-nvr/tests/fixtures/zones_cases.txt`, whose header records a floor of 360
on-edge cases, which holds the inside-or-on-the-edge rule.

## The replay record file is JSON lines, one frame per line

The detection service records, per camera segment, a file that the offline replay reads
back to reconstruct the tracked-object stream (decided 2026-11-17). Schema version 1.

Line 1 is a header object: `{"schema": 1, "camera": <name>, "segment": <segment file name>,
"frame_width": <int>, "frame_height": <int>, "detect_fps": <number>}`. Every later line is
one frame: `{"frame_time": <seconds as number>, "objects": [{"id": <string>, "label":
<string>, "score": <number>, "confirmed": <bool>, "box": [x1, y1, x2, y2] (0-to-1
coordinates), "first_seen": <seconds as number>, "last_seen": <seconds as number>,
"zones_now": [<string>], "zones_entered": [<string>], "state": "moving"|"stationary"}],
"ended": [<id string>]}`. `objects` lists the camera's tracked objects as of that frame
with exactly the object fields of the objects route, so one parser reads both; `ended` lists
the ids that retired on that frame. `box` divides each pixel edge by `frame_width` or
`frame_height` from the header.

Frame times derive from the segment name and the frame index, so two
runs over the same segment produce byte-identical files. Keys appear in the order shown,
numbers use the shortest decimal form that round-trips, lines end with a single `\n`, and the
file has no trailing blank line.

## MQTT and Home Assistant (issue 33)

The NVR process runs one MQTT service while the camera file's `[mqtt]` table sets
`enabled = true` (built, decided 2026-11-27). The service publishes each camera's runtime
state; a review publisher in the same process publishes review events and their snapshots
as review rows change, so Home Assistant shows native Discovery entities. With
`commands = true` the service applies inbound toggle commands back to the cameras.
Recording, live media and configuration are served through HTTP contracts under
`/corvette/api/v1/`.

### Configuration

The table is read once at startup with the rest of the camera file (`crates/corvette-nvr/src/detect/config.rs`).
Unknown keys are refused; a refusal names the key and shows a found value only when it is a
number or a boolean, never text.

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | with the table absent or false: no connection, no topics, nothing listening |
| `host` | — | broker address; required when enabled |
| `port` | `1883` | broker port, valid 1-65535 |
| `prefix` | `corvette` | root of every Corvette state, availability, stats and command topic |
| `client_id` | `corvette` | stable id, so broker ACLs can name it |
| `username` | none | optional |
| `password` / `secret_env` / `secret_file` | none | at most one of the three, the same three forms camera passwords use; a password form requires `username` |
| `commands` | `false` | inbound command subscription, separate from publishing |
| `discovery_prefix` | `homeassistant` | Home Assistant Discovery prefix |
| `stats_interval` | `60` | seconds between stats publishes |
| `event_qos` | `0` | QoS for event messages, 0 or 1; event messages follow `event_qos`; snapshots use QoS 0 |
| `max_snapshot_bytes` | `1048576` | largest snapshot in bytes the service publishes, valid 1024-16777216; the bound counts the whole encoded packet (framing, topic and picture) and holds the smaller of this and 1 MiB |
| `still_interval_seconds` | `10` | seconds between per-camera still publishes; `0` switches the loop off, other values are valid 2-300 |
| `[mqtt.tls]`: `ca_file`, `client_cert`, `client_key` | none | parsed by the file reader; the service start refuses any `[mqtt.tls]` table — the message names the table and no path — until the TLS client lands (`crates/corvette-nvr/src/mqtt_source.rs:27`) |

`commands = true` without a username runs and logs a loud startup warning: anyone reaching
the broker could switch cameras off.

### Web link

The camera file's `[web]` table, a top-level table beside `[mqtt]`, carries one key,
`public_url`: the absolute http or https
URL the deployment answers on, written as the site root — no path, no trailing slash —
the contract for the build that follows. An event message's `url` is that value followed
by `/events?event=<review id>`; when `[web] public_url` is absent, event messages
carry no `url` key. Event notifications delivered before this change carry the
`/recordings?event=` form, and those links open the saved list; the break is accepted, and
the owner points Home Assistant's own configured links at `/events` after the swap. A `public_url` that is not an absolute http or https URL with a host,
that carries a path, query or fragment, or that ends with a slash, is refused at startup
with a message naming the key.

### Topics

All published topics except the discovery configs sit under `prefix` (default `corvette`); "retained" means the broker
keeps the last value for late subscribers.

| Topic | Direction | Payload |
|---|---|---|
| `<prefix>/available` | out | retained `online` at QoS 1 after each connect; the last will is retained `offline` at QoS 1, so a graceful stop publishes it and a crash leaves the broker to deliver it |
| `<prefix>/<camera>/enabled/state` | out | retained `ON`/`OFF` at QoS 1, the runtime privacy switch; "The enabled switch is a privacy mode" states what OFF means for the camera |
| `<prefix>/<camera>/enabled/set` | in | `ON`/`OFF` at QoS 1, subscribed only when `commands` is on; a retained command PUBLISH is ignored and counted; any
payload other than ON/OFF, and a command past a full queue, is dropped and counted |
| `<prefix>/<camera>/occupancy` | out | retained `ON`/`OFF` at QoS 1, `ON` while the camera holds any tracked object |
| `<prefix>/<camera>/event` | out | not retained, published at the QoS `event_qos` selects: the review event JSON built by the NVR and published as received, carrying `event_type`, `type`, `id`, `camera`, `start`, `end`, `labels` and `zones`; the contract for the build that follows adds `url`, the review's web link, omitted when `[web] public_url` is not configured |
| `<prefix>/<camera>/snapshot` | out | retained raw JPEG at QoS 0 — a newer picture supersedes — the camera's latest accepted picture; the contract for the build that follows makes this picture the camera's latest review's stored picture, republished whenever a replace lands, downscaled when needed to fit the smaller of 1 MiB and `max_snapshot_bytes` with the whole packet — topic, header and payload — measured against that bound, and a picture that still exceeds the bound after downscaling is not published while the stored file stands; today a publish above `max_snapshot_bytes` is skipped and counted in `skipped_snapshots`, a payload that does not begin with the JPEG start-of-image bytes is skipped and counted in `invalid_snapshots`; the switch landing on OFF publishes a retained empty payload, which clears the broker's copy so a camera in privacy mode leaves no picture behind, and a camera that starts off gets that same clear at first connect so no stale picture outlives a restart |
| `<prefix>/<camera>/still` | out | retained raw JPEG (not base64) at QoS 0 — the camera's current picture exactly as captured, nothing drawn on it, produced by the still route's own in-process capture and published per camera every `still_interval_seconds` seconds. Captures are staggered across the interval and at most one runs per camera at a time; a camera switched off, a live window with no finished segment yet, and a failed or timed-out capture each publish nothing that cycle, leaving the retained picture standing — one line logs when a camera's failure streak starts and one when it ends. The contract for the build that follows: the switch landing on OFF publishes a retained empty payload on this topic too, clearing the broker's copy as on the snapshot topic, so a camera in privacy mode leaves no picture behind ("The enabled switch is a privacy mode"). Cost: one short ffmpeg decode per camera per interval at height 540, served from the still route's five-second capture cache when a picture that young already exists |
| `<prefix>/stats` | out | retained `{"published":N,"dropped":M,"skipped_snapshots":S,"invalid_snapshots":I,"dropped_events":E}` at QoS 0 every `stats_interval` seconds; `dropped_events` counts event publishes the client discarded because its publish queue was full |
| `<discovery_prefix>/status` (default `homeassistant/status`) | in | `online`/`offline` from Home Assistant, subscribed at QoS 0 whenever MQTT is on |

Every subscription names an exact topic; the service uses no wildcard subscriptions. On
`<discovery_prefix>/status` `online` it republishes the full birth set after a random 0-5 s
delay, coalesced to at most one republish per 30 s. Each connect and each birth republish
republishes the birth set: availability, the discovery configs, every camera's enabled state
and occupancy, and every camera's last accepted snapshot — a broker restarted without
persistence regains its retained pictures from the service's copy.

An accepted command lands on the detection toggle audited under the user name `mqtt`; when
the toggle fails, the service republishes that camera's current state so the broker carries
the truth over the command.

### Review events and snapshots

The review publisher builds each `<prefix>/<camera>/event` payload as the review index
commits:

| Field | Type | Meaning |
|---|---|---|
| `event_type` | string | the review's severity, `alert` or `detection` |
| `type` | string | `new`, `update` or `end` |
| `id` | number | the review's id |
| `camera` | string | the camera name |
| `start` | number | seconds since the epoch, the same conversion the events route states (`1.5` for 1500 ms) |
| `end` | number or `null` | seconds since the epoch once the review closes; `null` while it is open |
| `labels` | string array | the object labels overlapping the review window |
| `zones` | string array | the zone names overlapping the review window |
| `url` | string, omitted without `[web] public_url` | the absolute link to the review in the web UI: the `[web] public_url` value followed by `/events?event=<review id>`, an address that opens the review it names whatever the review's age or severity. Today the page matches the id against the reviews its recent list loaded — the last 24 hours, reviews with a clip, up to the shown cap; the contract for the in-progress build fetches a review by id when the list does not hold it |

A snapshot publish precedes the event that triggered it — a new review, or an update that
raises the severity to `alert` — so a consumer that reads the image when the event arrives
finds it in the retained slot already. Events belong to three transitions: a new review, a
raise to `alert`, and the end; an update that changes only labels or zones sends no event,
and a consumer reads the current labels and zones from the next event or the review route.
A picture that cannot be drawn or written still publishes the event and counts the failure;
the failure log line appears at most once per 30 s.

Under the review picture contract the published bytes are the review's stored
picture: the file is written first, then the snapshot publish, then the event it
belongs to, when there is one — a best-frame replace republishes the snapshot with no
event message — and one producer keeps that order. On a split the old review's `end` and
the new review's snapshot and `new` land back to back, so a consumer that reads the
snapshot entity on an `end` can find the newer review's picture there.

A review closes when last activity plus the cutoff passes, and the close lands on the
sweep tick, which runs every 15 s: the `end` message can follow the close instant by
up to 15 s, and its `end` field names that past instant.

An automation reading the `end` message may rely on `type`, `id`, `camera`, `labels`,
`zones`, `start` and `end`, and on `url` when `[web] public_url` is set. Home
Assistant sends the notification itself from that message through whichever notifier
it is configured with; Corvette publishes the MQTT topics above. A worked example:
an automation triggered on `<prefix>/<camera>/event`, conditioned on the payload's
`type` being `end`, that notifies with `{{ trigger.payload_json.url }}` beside
`{{ trigger.payload_json.camera }}` and `{{ trigger.payload_json.labels }}`, with
the picture on the camera's `image/<camera>/snapshot` entity — the camera's latest
picture, which a split can already have advanced to the newer review's.

### Discovery entities

Configs publish retained at
`<discovery_prefix>/<component>/<device>/<object_id>/config`, each with a `unique_id` and
a `device`, plus `availability_topic: <prefix>/available`. Per camera, whose `device`
identifier is the camera name and whose `unique_id` is `corvette:<camera>:<kind>`:

- `switch/<camera>/enabled` — name `Camera on`, the state and set topics above with
  `ON`/`OFF` payloads; with `commands` off the config omits `command_topic`, which leaves the
  switch read-only. The switch turns the camera off for detection and recording.
  Home Assistant scripts turn it off with `action: switch.turn_off` and
  `target: entity_id: switch.corvette_<camera>_enabled`.
- `binary_sensor/<camera>/occupancy` — `device_class: occupancy` over `<prefix>/<camera>/occupancy`.
- `event/<camera>/event` — `event_types: ["alert","detection"]` over `<prefix>/<camera>/event`.
- `image/<camera>/snapshot` — raw JPEG over `<prefix>/<camera>/snapshot`.
- `image/<camera>/still` — raw JPEG over `<prefix>/<camera>/still`, published only while
  `still_interval_seconds` is not `0`.

The still is an image entity, not a camera entity: Home Assistant offers Turn off on every
camera entity and an MQTT camera has nothing behind that action, so the `Camera on` switch is
the control for a camera. Each connect publishes a retained empty payload on
`camera/<camera>/still/config`, which clears the camera config a previous release left on
the broker.

The NVR device — identifier `client_id`, name `Corvette NVR`, manufacturer `Corvette` —
carries one config, published once per connect even with zero cameras:

- `sensor/<client_id>/dropped` — `sensor` over `<prefix>/stats` with `value_template`
  `{{ value_json.dropped }}`, name `Dropped messages`, `state_class: total_increasing`,
  `entity_category: diagnostic`, `unique_id` `corvette:nvr:dropped`.

### Not yet published

- Clearing a removed camera's configs: at startup, a retained empty payload on each config
  topic of a camera present on the broker but gone from the file.

### Frigate topic mapping

Frigate's topics at the deployed revision, mapped to Corvette counterparts:

| Frigate topic | Corvette counterpart |
|---|---|
| `<prefix>/available` | `<prefix>/available`, same online/offline shape |
| `<cam>/enabled/set` and `<cam>/enabled/state` | `<prefix>/<cam>/enabled/set` and `.../state` |
| every other `<cam>/<kind>/set` and `/state` pair (`frigate/comms/mqtt.py:213-237`) | none: those are restart-required configuration in Corvette; one runtime switch covers the privacy need |
| `<cam>/motion`, `<cam>/<label>/active`, `<cam>/all/active`, zone counts | none: current activity rides the occupancy topic and the event payload; totals live in the HTTP API |
| `<prefix>/events` | `<prefix>/<cam>/event` — per camera, because each camera's HA event entity needs its own state topic |
| `<prefix>/reviews` | none: severity `alert` is already the `event_type` on the same topic |
| `<cam>/<label>` running counts | none: the class rides every event payload and no consumer needs a counter today |
| `<cam>/<label>/snapshot` | `<prefix>/<cam>/snapshot` — one image topic per camera; the event names the class |

### Broker finding (live probe, 2026-11-28)

On the dev broker the `corvette` account receives nothing on `#` wildcard subscriptions:
a retained message arrives on an exact subscription and never on `prefix/#`, while
exact-topic subscriptions deliver and report retain flags correctly. The service
subscribes exact topics only, so product paths are unaffected, and tooling that trusts
wildcards should not assume delivery. Home Assistant uses its own broker account. The
broker software and the cause behind the wildcard behaviour are UNVERIFIED.
