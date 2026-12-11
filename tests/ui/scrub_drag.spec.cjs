const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");
const { refuseMalformedEventsQuery } = require("./events_query.cjs");
const { refuseMalformedPreviewsQuery } = require("./previews_query.cjs");
const { refuseMalformedRecordingsQuery } = require("./recordings_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

// A held one-finger drag across the timeline paints scrub pictures from a
// six-chunk store backed by GET /corvette/api/v1/scrub/<camera>/<start>/<end>
// (SCRH table + JPEGs). Request discipline: cursor moves inside prefetched
// chunks ask for nothing; entering a chunk asks for at most two (the chunk
// under the cursor plus the one ahead). Swap rate: during the drag the
// painted picture changes at least ten times per wall-second and stays
// within one second of the cursor at every rAF sample. First-picture
// latency: the first picture of a newly entered chunk appears within 500 ms.
// Plus: a 404 span shows the no-preview tile, the last picture stays while a
// fetch is outstanding, dragging onto the track edge pans the view under the
// held pointer, and the all-cameras grid paints one overlay per tile.

const JPEG = Buffer.from(
  "/9j/4AAQSkZJRgABAQEASABIAAD/2wBDAAgGBgcGBQgHBwcJCQgKDBQNDAsLDBkSEw8UHRofHh0a" +
    "HBwgJC4nICIsIxwcKDcpLDAxNDQ0Hyc5PTgyPC4zNDL/wAALCAABAAEBAREA/8QAFAABAAAAAA" +
    "AAAAAAAAAAAP/EABQQAQAAAAAAAAAAAAAAAAAAAAD/2gAIAQEAAD8AVN//2Q==",
  "base64",
);

// One chunk body exactly as the contract frames it: "SCRH", u32 BE version,
// u32 BE count, then per picture an i64 BE millisecond offset from the chunk
// start and a u32 BE byte length, then the concatenated JPEGs.
function scrubChunkBody(startSeconds, endSeconds, stepSeconds = 1) {
  const times = [];
  for (let t = startSeconds; t < endSeconds; t += stepSeconds) {
    times.push(t);
  }
  const header = Buffer.alloc(12);
  header.write("SCRH", 0, "ascii");
  header.writeUInt32BE(1, 4);
  header.writeUInt32BE(times.length, 8);
  const table = Buffer.alloc(times.length * 12);
  times.forEach((t, index) => {
    table.writeBigInt64BE(BigInt(Math.round((t - startSeconds) * 1000)), index * 12);
    table.writeUInt32BE(JPEG.length, index * 12 + 8);
  });
  return Buffer.concat([header, table, ...times.map(() => JPEG)]);
}

// Playable media for the window routes: one fragmented-MP4 init segment and
// four 1-second H.264 fragments (ffmpeg-generated, base64 here) so a built
// window really decodes and fires `playing` in headless chromium.
const MEDIA = {
  init: "AAAAHGZ0eXBpc281AAACAGlzbzVpc282bXA0MQAAAuhtb292AAAAbG12aGQAAAAAAAAAAAAAAAAAAAPoAAAAAAABAAABAAAAAAAAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACAAAB6nRyYWsAAABcdGtoZAAAAAMAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAQAAAAEAAAAAAAYZtZGlhAAAAIG1kaGQAAAAAAAAAAAAAAAAAACgAAAAAAFXEAAAAAAAtaGRscgAAAAAAAAAAdmlkZQAAAAAAAAAAAAAAAFZpZGVvSGFuZGxlcgAAAAExbWluZgAAABR2bWhkAAAAAQAAAAAAAAAAAAAAJGRpbmYAAAAcZHJlZgAAAAAAAAABAAAADHVybCAAAAABAAAA8XN0YmwAAAClc3RzZAAAAAAAAAABAAAAlWF2YzEAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAAAQABAAEgAAABIAAAAAAAAAAEVTGF2YzYyLjI4LjEwMiBsaWJ4MjY0AAAAAAAAAAAAAAAY//8AAAAvYXZjQwFCwB7/4QAXZ0LAHtkEJsBEAAADAAQAAAMAUDxYuSABAAVoy4PLIAAAABBwYXNwAAAAAQAAAAEAAAAQc3R0cwAAAAAAAAAAAAAAEHN0c2MAAAAAAAAAAAAAABRzdHN6AAAAAAAAAAAAAAAAAAAAEHN0Y28AAAAAAAAAAAAAAChtdmV4AAAAIHRyZXgAAAAAAAAAAQAAAAEAAAAAAAAAAAAAAAAAAABidWR0YQAAAFptZXRhAAAAAAAAACFoZGxyAAAAAAAAAABtZGlyYXBwbAAAAAAAAAAAAAAAAC1pbHN0AAAAJal0b28AAAAdZGF0YQAAAAEAAAAATGF2ZjYyLjEyLjEwMg==",
  frags: [
    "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",
  ],
};

// One media playlist over the padded bounds a clip link issued: 1-second
// segments whose program dates span the window, rotating four fragments.
const playlistForPath = (path) => {
  const bounds = path.match(/start\/([0-9.]+)\/end\/([0-9.]+)/);
  if (!bounds) {
    return "#EXTM3U\n#EXT-X-ENDLIST\n";
  }
  const first = Math.floor(Number(bounds[1]));
  const last = Math.ceil(Number(bounds[2]));
  let text =
    "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n" +
    "#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-MAP:URI=\"init.mp4\"\n";
  for (let t = first; t < last; t += 1) {
    text +=
      `#EXT-X-PROGRAM-DATE-TIME:${new Date(t * 1000).toISOString()}\n` +
      `#EXTINF:1.000,\nseg-${(t - first) % 4}.m4s\n`;
  }
  return `${text}#EXT-X-ENDLIST\n`;
};

const chunkStart = (t) => Math.floor(t / 60) * 60;

const stubImage = async (page, route) => {
  try {
    await route.fulfill({ contentType: "image/jpeg", body: Buffer.alloc(0) });
  } catch {
    // A still whose request was already answered or abandoned is not the test.
  }
};

// The recordings page with every ordinary route stubbed over a whole-hour
// range. The scrub route answers per chunk and records each request.
async function stubRecordingsPage(page, cameras, scrub = {}, markers = {}, ranges = {}) {
  const scrubRequests = [];
  const clipLinkRequests = [];
  const mediaRequests = [];
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({ json: { cameras } }),
  );
  await page.route("**/corvette/api/v1/events?*", (route) => {
    if (refuseMalformedEventsQuery(route)) {
      return undefined;
    }
    return route.fulfill({ json: { reviews: [] } });
  });
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return undefined;
    }
    const params = new URL(route.request().url()).searchParams;
    const after = Number(params.get("after"));
    const before = Number(params.get("before"));
    return route.fulfill({
      json: {
        after,
        before,
        motion_bucket_seconds: 30,
        // `before` is inside the visible window for every activity query,
        // so `before`-relative placement lands markers in view regardless of
        // the query's `after`.
        reviews:
          markers.reviewBefore === undefined
            ? []
            : [
                {
                  id: 7,
                  camera: cameras[0].name,
                  severity: "alert",
                  start: before - markers.reviewBefore,
                  end: before - markers.reviewBefore + 60,
                  labels: [],
                  media: { clip: null, snapshot: null },
                },
              ],
        motion:
          markers.motionBefore === undefined
            ? []
            : [{ start: before - markers.motionBefore, level: 5, cameras: [cameras[0].name] }],
      },
    });
  });
  await page.route("**/corvette/api/v1/recordings?*", (route) => {
    if (refuseMalformedRecordingsQuery(route)) {
      return undefined;
    }
    const params = new URL(route.request().url()).searchParams;
    return route.fulfill({
      json: {
        ranges: cameras.flatMap((camera) =>
          ranges[camera.name] === undefined
            ? [
                {
                  camera: camera.name,
                  start: Number(params.get("start")),
                  end: Number(params.get("end")),
                },
              ]
            : ranges[camera.name],
        ),
      },
    });
  });
  await page.route("**/corvette/api/v1/previews?*", (route) => {
    if (refuseMalformedPreviewsQuery(route)) {
      return undefined;
    }
    return route.fulfill({ json: { previews: [] } });
  });
  await page.route("**/corvette/api/v1/clip-link?*", (route) => {
    if (refuseMalformedClipLinkQuery(route)) {
      return undefined;
    }
    const params = new URL(route.request().url()).searchParams;
    const start = Number(params.get("start"));
    const end = Number(params.get("end"));
    const camera = params.get("camera");
    const url = `/corvette/api/v1/media/${camera}/start/${start - 4}/end/${end + 4}/master.m3u8`;
    // The player window spans about 900 s around the playhead; motion thumb
    // fetches share this route but answer a different feature with short spans.
    if (end - start >= 899) {
      clipLinkRequests.push({ camera, start, end, url });
    }
    return route.fulfill({
      json: {
        url,
        still: `/corvette/api/v1/media/${camera}/start/${start}/end/${end}/still.jpg?height=${params.get("height")}`,
      },
    });
  });
  await page.route("**/corvette/api/v1/media/**", (route) => {
    const path = new URL(route.request().url()).pathname;
    mediaRequests.push(path);
    if (path.endsWith(".m3u8")) {
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: playlistForPath(path),
      });
    }
    if (path.endsWith("/init.mp4")) {
      return route.fulfill({
        contentType: "video/mp4",
        body: Buffer.from(MEDIA.init, "base64"),
      });
    }
    const segment = path.match(/seg-(\d+)\.m4s$/);
    if (segment) {
      return route.fulfill({
        contentType: "video/mp4",
        body: Buffer.from(MEDIA.frags[Number(segment[1]) % MEDIA.frags.length], "base64"),
      });
    }
    if (path.endsWith("/still.jpg")) {
      return stubImage(page, route);
    }
    return route.fulfill({ contentType: "video/mp4", body: Buffer.alloc(0) });
  });
  await page.route("**/corvette/api/v1/scrub/**", (route) => {
    const parts = new URL(route.request().url()).pathname.split("/");
    const camera = parts[parts.length - 3];
    const start = Number(parts[parts.length - 2]);
    const end = Number(parts[parts.length - 1]);
    scrubRequests.push({ camera, start, end });
    const body = scrubChunkBody(start, end);
    if (scrub.noPreviewFrom !== undefined && start >= scrub.noPreviewFrom) {
      return route.fulfill({ status: 404, body: "no_preview" });
    }
    if (scrub.delayFrom !== undefined && start >= scrub.delayFrom) {
      return setTimeout(() => {
        route
          .fulfill({ contentType: "application/octet-stream", body })
          .catch(() => {});
      }, scrub.delayMs ?? 800);
    }
    return route.fulfill({ contentType: "application/octet-stream", body });
  });
  return { scrub: scrubRequests, clipLink: clipLinkRequests, media: mediaRequests };
}

const ONE_CAMERA = [
  {
    name: "front",
    display_name: "Front",
    order: 1,
    detect_width: 640,
    detect_height: 480,
  },
];

async function openSingleCamera(page, scrub = {}, markers = {}, ranges = {}) {
  const requests = await stubRecordingsPage(page, ONE_CAMERA, scrub, markers, ranges);
  await page.goto("/recordings");
  await page.selectOption("select", "front");
  await page.getByRole("button", { name: "Last hour" }).click();
  const track = page.locator(".recording-timeline .timeline-track");
  await expect(track).toBeVisible();
  await track.scrollIntoViewIfNeeded();
  return requests;
}

const trackBox = (page) =>
  page.locator(".recording-timeline .timeline-track").boundingBox();

const viewWindow = (page) =>
  page.evaluate(() => {
    const track = document.querySelector(".recording-timeline .timeline-track");
    return {
      start: Number(track.dataset.viewStart),
      end: Number(track.dataset.viewEnd),
    };
  });

const cursorTime = (page) =>
  page.evaluate(() =>
    Number(document.querySelector(".recording-timeline .timeline-track").dataset.cursorTime),
  );

const shownPictureTime = (page, scope = ".recording-timeline") =>
  page.evaluate((scopeSelector) => {
    const img = document.querySelector(`${scopeSelector} .scrub-picture-image`);
    return img ? Number(img.dataset.pictureTime) : null;
  }, scope);

const videoState = (page) =>
  page.evaluate(() => {
    const video = document.querySelector(".recording-timeline video.timeline-player");
    if (!video) {
      return null;
    }
    return {
      readyState: video.readyState,
      currentTime: video.currentTime,
      paused: video.paused,
      playlistUrl: video.dataset.playlistUrl ?? null,
      seekTime: video.dataset.seekTime === undefined ? null : Number(video.dataset.seekTime),
    };
  });

// Starts a fresh `playing` stopwatch on the player element; `playingDelay`
// then reports how long after the stopwatch the element started playing.
async function watchPlaying(page) {
  await page.evaluate(() => {
    window.__playingAt = null;
    window.__watchFrom = performance.now();
    document
      .querySelector(".recording-timeline video.timeline-player")
      .addEventListener("playing", () => {
        window.__playingAt = performance.now() - window.__watchFrom;
      });
  });
}

const playingDelay = (page) => page.evaluate(() => window.__playingAt);

const playedWithin = async (page, ms) => {
  await page.waitForFunction(() => window.__playingAt !== null, undefined, { timeout: ms });
  return playingDelay(page);
};

const xForTime = (box, view, t) =>
  box.x + ((t - view.start) / (view.end - view.start)) * box.width;

async function pressAt(page, box, view, t) {
  await page.mouse.move(xForTime(box, view, t), box.y + box.height / 2);
  await page.mouse.down();
  // A drag always contains a move past the 4 px start threshold: that move
  // begins the scrub, sets the cursor and captures the pointer.
  await page.mouse.move(xForTime(box, view, t) + 5, box.y + box.height / 2);
}

async function moveAt(page, box, view, t) {
  await page.mouse.move(xForTime(box, view, t), box.y + box.height / 2);
}

async function waitForPicture(page, scope) {
  await page.waitForFunction(
    (scopeSelector) =>
      Boolean(document.querySelector(`${scopeSelector} .scrub-picture-image`)),
    scope,
    { timeout: 10_000 },
  );
}

test("moves inside prefetched chunks request nothing; entering a chunk requests at most two", async ({ page }) => {
  const requests = await openSingleCamera(page);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const t0 = view.start + (view.end - view.start) / 2;
  await pressAt(page, box, view, t0);
  await waitForPicture(page, ".recording-timeline");
  const afterPress = requests.scrub.length;
  expect(afterPress).toBeGreaterThanOrEqual(1);

  // The press lands at a chunk offset the test cannot choose (pixel-to-time
  // mapping is seconds per pixel), so the first move establishes the
  // direction: forward when the cursor sits in the chunk's first half,
  // backward otherwise. That move may legitimately fetch the new
  // direction's ahead chunk; after it settles, monotone moves inside the
  // chunk must ask for nothing, because cursor and ahead chunks are held.
  const start = chunkStart(t0);
  const offset = (await cursorTime(page)) - start;
  const forward = offset <= 25;
  await moveAt(page, box, view, forward ? start + 45 : start + 15);
  await page.waitForTimeout(250);
  const settled = requests.scrub.length;
  for (const t of forward ? [start + 50, start + 55] : [start + 10, start + 5]) {
    await moveAt(page, box, view, t);
  }
  expect(requests.scrub.length).toBe(settled);

  const beforeEnter = requests.scrub.length;
  await moveAt(page, box, view, start + 70);
  await page.waitForTimeout(300);
  expect(requests.scrub.length - beforeEnter).toBeLessThanOrEqual(2);
  await page.mouse.up();
});

test("a held drag swaps pictures at least ten times per wall-second and tracks the cursor within one second", async ({ page }) => {
  await openSingleCamera(page);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const mid = view.start + (view.end - view.start) / 2;
  const low = mid - 90;
  const high = mid + 90;
  await pressAt(page, box, view, low);
  await waitForPicture(page, ".recording-timeline");

  // Warm the store across the measured span so the sweep only reads memory.
  // The pixel-to-time mapping is seconds-per-pixel coarse, so readiness is
  // checked against the cursor time the page actually resolved, not the
  // intended time.
  for (let t = low; t <= high; t += 45) {
    await moveAt(page, box, view, t);
    await page.waitForFunction(() => {
      const track = document.querySelector(".recording-timeline .timeline-track");
      const img = document.querySelector(".recording-timeline .scrub-picture-image");
      if (!img) {
        return false;
      }
      return Math.abs(Number(img.dataset.pictureTime) - Number(track.dataset.cursorTime)) <= 1.001;
    }, undefined, { timeout: 5_000 });
  }

  await page.evaluate(() => {
    window.__samples = [];
    window.__sample = true;
    const tick = () => {
      if (!window.__sample) {
        return;
      }
      const track = document.querySelector(".recording-timeline .timeline-track");
      const img = document.querySelector(".recording-timeline .scrub-picture-image");
      window.__samples.push({
        t: performance.now(),
        cursor: Number(track.dataset.cursorTime),
        pic: img ? img.dataset.pictureTime : null,
      });
      requestAnimationFrame(tick);
    };
    requestAnimationFrame(tick);
  });

  const steps = 60;
  for (let step = 1; step <= steps; step += 1) {
    await moveAt(page, box, view, low + ((high - low) * step) / steps);
  }
  await page.evaluate(() => {
    window.__sample = false;
  });
  await page.mouse.up();

  const samples = await page.evaluate(() => window.__samples);
  expect(samples.length).toBeGreaterThan(10);
  // A held drag over held chunks always paints: a blank (null) or unpainted
  // frame fails here rather than counting as a swap (NaN !== NaN is true).
  expect(samples.every((sample) => sample.pic !== null)).toBe(true);
  let swaps = 0;
  for (let index = 1; index < samples.length; index += 1) {
    if (samples[index].pic !== samples[index - 1].pic) {
      swaps += 1;
    }
    expect(Math.abs(Number(samples[index].pic) - samples[index].cursor)).toBeLessThanOrEqual(
      1.001,
    );
  }
  const seconds = (samples[samples.length - 1].t - samples[0].t) / 1000;
  expect(swaps).toBeGreaterThanOrEqual(10 * seconds);
});

test("the first picture of a newly entered chunk appears within 500 ms", async ({ page }) => {
  const requests = await openSingleCamera(page);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const t0 = view.start + (view.end - view.start) / 2;
  await pressAt(page, box, view, t0);
  await waitForPicture(page, ".recording-timeline");

  // Drag backward into a chunk two below the press chunk: only the press
  // chunk and one neighbor are prefetched, so the target is certainly
  // unresolved when the cursor enters it. Every position sits at least
  // 10 s inside its chunk (the pixel-to-time mapping is seconds-per-pixel).
  const start = chunkStart(t0);
  const targetStart = start - 120;
  await moveAt(page, box, view, start - 70);
  await page.waitForTimeout(200);
  const enteredAt = Date.now();
  await moveAt(page, box, view, targetStart + 50);
  await page.waitForFunction(
    (target) => {
      const img = document.querySelector(".recording-timeline .scrub-picture-image");
      if (!img) {
        return false;
      }
      const pic = Number(img.dataset.pictureTime);
      return pic >= target && pic < target + 60;
    },
    targetStart,
    { timeout: 2_000 },
  );
  expect(Date.now() - enteredAt).toBeLessThanOrEqual(500);
  expect(requests.scrub.some((request) => request.start === targetStart)).toBe(true);
  await page.mouse.up();
});

test("a 404 no_preview span paints the no-preview tile", async ({ page }) => {
  const scrub = {};
  await openSingleCamera(page, scrub);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const noPreviewFrom = chunkStart(view.start) + 2400;
  scrub.noPreviewFrom = noPreviewFrom;
  await pressAt(page, box, view, view.start + 600);
  await waitForPicture(page, ".recording-timeline");
  await moveAt(page, box, view, noPreviewFrom + 30);
  await expect(page.locator(".recording-timeline .scrub-no-preview")).toBeVisible({
    timeout: 5_000,
  });
  await expect(page.locator(".recording-timeline .scrub-no-preview")).toContainText("No preview");
  await page.mouse.up();
});

test("the last picture stays on the tile while a fetch is outstanding", async ({ page }) => {
  const scrub = { delayMs: 800 };
  const requests = await openSingleCamera(page, scrub);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const targetStart = chunkStart(view.start) + 2400;
  scrub.delayFrom = targetStart;
  await pressAt(page, box, view, view.start + 600);
  await waitForPicture(page, ".recording-timeline");
  const before = await shownPictureTime(page, ".recording-timeline");
  expect(before).not.toBeNull();

  await moveAt(page, box, view, targetStart + 30);
  await page.waitForTimeout(150);
  expect(requests.scrub.some((request) => request.start === targetStart)).toBe(true);
  expect(await shownPictureTime(page, ".recording-timeline")).toBe(before);
  await expect(page.locator(".recording-timeline .scrub-no-preview")).toHaveCount(0);

  await page.waitForFunction(
    (target) => {
      const img = document.querySelector(".recording-timeline .scrub-picture-image");
      return img !== null && Number(img.dataset.pictureTime) >= target;
    },
    targetStart,
    { timeout: 3_000 },
  );
  await page.mouse.up();
});

test("a click that drifts two pixels still seeks the motion band and the review marker", async ({ page }) => {
  // The stub places markers a fixed number of seconds before `before`, and
  // `before` equals the window's end, so expected seek times derive from the
  // page's own view window.
  await openSingleCamera(page, {}, { motionBefore: 2400, reviewBefore: 1200 });
  const view = await viewWindow(page);
  for (const [selector, expected] of [
    [".timeline-motion-recording", view.end - 2400],
    [".timeline-activity.activity-alert", view.end - 1200],
  ]) {
    const marker = page.locator(selector).first();
    await expect(marker).toBeVisible();
    const spot = await marker.boundingBox();
    const x = spot.x + spot.width / 2;
    const y = spot.y + spot.height / 2;
    await page.mouse.move(x, y);
    await page.mouse.down();
    await page.mouse.move(x + 2, y);
    await page.mouse.up();
    const after = await cursorTime(page);
    expect(Math.abs(after - expected)).toBeLessThanOrEqual(0.5);
  }
});

test("dragging onto the track edge pans the view under the held pointer", async ({ page }) => {
  await openSingleCamera(page);
  const box = await trackBox(page);
  // Zoom in so the view is narrower than the loaded range, giving room to pan.
  for (let attempt = 0; attempt < 10; attempt += 1) {
    const view = await viewWindow(page);
    if (view.end - view.start < 1200) {
      break;
    }
    await page.evaluate(
      ({ x, y }) => {
        document
          .querySelector(".recording-timeline .timeline-track")
          .dispatchEvent(
            new WheelEvent("wheel", {
              deltaY: -400,
              ctrlKey: true,
              bubbles: true,
              clientX: x,
              clientY: y,
            }),
          );
      },
      { x: box.x + box.width / 2, y: box.y + box.height / 2 },
    );
  }
  // The loaded range is one hour, so a view under 1200 s sits strictly
  // inside its bounds and has room to pan in either direction.
  const zoomed = await viewWindow(page);
  expect(zoomed.end - zoomed.start).toBeLessThan(1200);
  // The layout can shift while media resources settle, so geometry is
  // read again for the drag itself.
  const pressBox = await trackBox(page);

  const pressTime = zoomed.start + (zoomed.end - zoomed.start) / 2;
  await pressAt(page, pressBox, zoomed, pressTime);
  await waitForPicture(page, ".recording-timeline");
  const beforeView = await viewWindow(page);
  // A few pixels inside the right border, still within the edge zone.
  await moveAt(page, pressBox, zoomed, zoomed.start + (zoomed.end - zoomed.start) * (1.0 - 4.0 / pressBox.width));
  await page.waitForTimeout(400);
  const afterView = await viewWindow(page);
  expect(afterView.start).toBeGreaterThan(beforeView.start);
  await page.mouse.up();
});

test("the all-cameras grid paints one scrub overlay per tile during a drag", async ({ page }) => {
  const cameras = [
    {
      name: "front",
      display_name: "Front",
      order: 1,
      detect_width: 640,
      detect_height: 480,
    },
    {
      name: "back",
      display_name: "Back",
      order: 2,
      detect_width: 640,
      detect_height: 480,
    },
  ];
  const requests = await stubRecordingsPage(page, cameras);
  await page.goto("/recordings");
  await page.getByRole("button", { name: "Last hour" }).click();
  await expect(page.locator(".all-cameras-grid .all-cameras-tile")).toHaveCount(2);
  await page.locator(".recording-timeline .timeline-track").scrollIntoViewIfNeeded();
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const t0 = view.start + (view.end - view.start) / 2;
  await pressAt(page, box, view, t0);
  await waitForPicture(page, '.all-cameras-tile[data-camera="front"]');
  await waitForPicture(page, '.all-cameras-tile[data-camera="back"]');
  expect(requests.scrub.some((request) => request.camera === "front")).toBe(true);
  expect(requests.scrub.some((request) => request.camera === "back")).toBe(true);
  expect(
    await shownPictureTime(page, '.all-cameras-tile[data-camera="front"]'),
  ).not.toBeNull();
  await page.mouse.up();
});

// Part two: a release or a held-still pause inside the loaded window is a
// local seek with no request; a release outside builds exactly one window
// (30 s before, 15 min after, clamped) and plays within 2 s; a cursor still
// for 250 ms more than a minute outside swaps the video window speculatively,
// once per stillness and never per move. Step and enlarge controls complete
// the plant scenario. The window routes serve real fragmented-MP4 media so
// the `playing` event is observable.

test("the page asks a window around the playhead, never the whole hour", async ({ page }) => {
  const requests = await openSingleCamera(page);
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl)
    .toBeTruthy();
  await page.waitForTimeout(300);
  // The camera select and the preset click remount the timeline once, so the
  // page may ask once per mount; what must never happen is an ask spanning
  // more than one window (30 s back, 15 min forward) around the playhead.
  expect(requests.clipLink.length).toBeGreaterThanOrEqual(1);
  for (const asked of requests.clipLink) {
    expect(asked.end - asked.start).toBeLessThanOrEqual(931);
    expect(asked.end - asked.start).toBeGreaterThanOrEqual(899);
  }
});

test("a release outside the loaded window builds one window and plays within 2 s", async ({ page }) => {
  const requests = await openSingleCamera(page);
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl)
    .toBeTruthy();
  await page.waitForTimeout(300);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const linksBefore = requests.clipLink.length;
  const manifestsBefore = requests.media.filter(
    (path) => path.endsWith(".m3u8") || path.endsWith("/init.mp4"),
  ).length;
  await pressAt(page, box, view, view.start + 2000);
  await waitForPicture(page, ".recording-timeline");
  await watchPlaying(page);
  await page.mouse.up();
  const delay = await playedWithin(page, 2000);
  expect(delay).toBeLessThanOrEqual(2000);
  const cursor = await cursorTime(page);
  expect(requests.clipLink.length - linksBefore).toBe(1);
  const built = requests.clipLink[requests.clipLink.length - 1];
  expect(Math.abs(built.start - (cursor - 30))).toBeLessThan(1);
  expect(Math.abs(built.end - (cursor + 900))).toBeLessThan(1);
  const manifests = requests.media.filter(
    (path) => path.endsWith(".m3u8") || path.endsWith("/init.mp4"),
  );
  expect(manifests.length - manifestsBefore).toBe(3);
  expect(requests.media.some((path) => /seg-\d+\.m4s$/.test(path))).toBe(true);
  const state = await videoState(page);
  expect(state.playlistUrl).toBe(built.url);
  expect(state.paused).toBe(false);
});

test("a release inside the loaded window is a local seek with no request", async ({ page }) => {
  const requests = await openSingleCamera(page);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  await pressAt(page, box, view, view.start + 2000);
  await waitForPicture(page, ".recording-timeline");
  await watchPlaying(page);
  await page.mouse.up();
  await playedWithin(page, 2000);
  const built = requests.clipLink[requests.clipLink.length - 1];
  const releasePoint = await cursorTime(page);

  // Twenty seconds before the first release point: inside the window only
  // because it reaches 30 s back from the cursor. The point sits just past
  // the playhead handle the release left behind, so the press is a scrub.
  const linksBefore = requests.clipLink.length;
  const manifestsBefore = requests.media.filter(
    (path) => path.endsWith(".m3u8") || path.endsWith("/init.mp4"),
  ).length;
  await pressAt(page, box, view, releasePoint - 20);
  await waitForPicture(page, ".recording-timeline");
  await watchPlaying(page);
  await page.mouse.up();
  const delay = await playedWithin(page, 500);
  expect(delay).toBeLessThanOrEqual(500);
  expect(requests.clipLink.length).toBe(linksBefore);
  const manifests = requests.media.filter(
    (path) => path.endsWith(".m3u8") || path.endsWith("/init.mp4"),
  );
  expect(manifests.length).toBe(manifestsBefore);
  const cursor = await cursorTime(page);
  const state = await videoState(page);
  expect(state.seekTime).not.toBeNull();
  expect(Math.abs(state.seekTime - cursor)).toBeLessThan(1);
  expect(state.playlistUrl).toBe(built.url);
});

test("a still pause inside the loaded window seeks without a request and stays paused", async ({ page }) => {
  const requests = await openSingleCamera(page);
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl)
    .toBeTruthy();
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const linksBefore = requests.clipLink.length;
  await pressAt(page, box, view, view.start + 400);
  await waitForPicture(page, ".recording-timeline");
  await page.waitForTimeout(500);
  const cursor = await cursorTime(page);
  expect(requests.clipLink.length).toBe(linksBefore);
  const state = await videoState(page);
  expect(state.seekTime).not.toBeNull();
  expect(Math.abs(state.seekTime - cursor)).toBeLessThan(1);
  expect(state.paused).toBe(true);
  expect(state.readyState).toBeGreaterThan(0);
  await page.mouse.up();
});

test("a fast sweep outside builds one speculative window on the stillness, not per move", async ({ page }) => {
  const requests = await openSingleCamera(page);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  await pressAt(page, box, view, view.start + 2000);
  await waitForPicture(page, ".recording-timeline");
  await page.mouse.up();
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl)
    .toBeTruthy();
  const linksBefore = requests.clipLink.length;
  // Press far from the playhead the release just left: a press on the handle
  // is a playhead grab, not a scrub. The wait lets the first stillness pause
  // fire, then the sweep continues from inside that speculative window; each
  // hop lands more than 60 s past its forward edge, so the final stillness
  // swaps to one window around the end of the sweep.
  await pressAt(page, box, view, view.start + 1200);
  await waitForPicture(page, ".recording-timeline");
  await expect.poll(() => requests.clipLink.length).toBe(linksBefore + 1);
  await moveAt(page, box, view, view.start + 2300);
  await moveAt(page, box, view, view.start + 2900);
  await moveAt(page, box, view, view.start + 3100);
  await page.waitForTimeout(400);
  const cursor = await cursorTime(page);
  // Two stillnesses (the press, then the far end of the sweep), so two
  // windows: never one per move, and none between the rapid hops.
  expect(requests.clipLink.length).toBe(linksBefore + 2);
  const built = requests.clipLink[requests.clipLink.length - 1];
  expect(Math.abs(built.start - (cursor - 30))).toBeLessThan(1);
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl)
    .toBe(built.url);
  const state = await videoState(page);
  expect(state.paused).toBe(true);
  await page.mouse.up();
});

test("the plant scenario: marker click, drag, release, stepping, enlarge", async ({ page }) => {
  const requests = await openSingleCamera(page, {}, { reviewBefore: 1200 });
  const view = await viewWindow(page);
  const box = await trackBox(page);

  await page.locator(".timeline-activity.activity-alert").first().click();
  expect(Math.abs((await cursorTime(page)) - (view.end - 1200))).toBeLessThanOrEqual(0.5);

  const beforeDragSource = await videoState(page);

  await pressAt(page, box, view, view.start + 2000);
  await waitForPicture(page, ".recording-timeline");
  await moveAt(page, box, view, view.start + 2020);
  await page.mouse.up();
  // The drag's window replaces the shown source once it arrives, which
  // under suite load can be seconds after the release. Waiting for that
  // change, then settling, bounds the outstanding requests. The
  // release-to-play budget is pinned by the release-outside test; this
  // scenario never needs the element to actually play.
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl !== (beforeDragSource?.playlistUrl ?? null))
    .toBe(true);
  await page.waitForTimeout(500);
  const linksAfterBuild = requests.clipLink.length;

  const before = await cursorTime(page);
  await page.getByRole("button", { name: "Next picture" }).click();
  const stepped = await cursorTime(page);
  expect(stepped).toBeGreaterThan(before);
  expect(stepped - before).toBeLessThanOrEqual(1.01);
  await page.getByRole("button", { name: "Previous picture" }).click();
  // The release cursor sits between stored pictures, so stepping back lands
  // on the picture below the release point, within one picture width.
  const afterPrev = await cursorTime(page);
  expect(afterPrev).toBeLessThan(stepped);
  expect(Math.abs(afterPrev - before)).toBeLessThanOrEqual(1.01);
  expect(requests.clipLink.length).toBe(linksAfterBuild);

  // Arrow keys step from the investigate button focus the click left behind;
  // the playhead slider and video keep their own arrow behaviour.
  await page.keyboard.press("ArrowRight");
  expect(await cursorTime(page)).toBeGreaterThan(afterPrev);

  await page.getByRole("button", { name: "Enlarge picture" }).click();
  const enlarged = page.locator(".scrub-enlarged-image");
  await expect(enlarged).toBeVisible();
  const shown = Number(await enlarged.getAttribute("data-picture-time"));
  expect(Math.abs(shown - (await cursorTime(page)))).toBeLessThanOrEqual(1.01);
  await page.keyboard.press("Escape");
  await expect(enlarged).toHaveCount(0);

  // Escape also dismisses while the slider holds focus: the slider keeps its
  // own arrow behaviour, not the Escape key.
  await page.getByRole("button", { name: "Enlarge picture" }).click();
  await expect(enlarged).toBeVisible();
  await page.getByRole("slider", { name: "Recording playhead" }).focus();
  await page.keyboard.press("Escape");
  await expect(enlarged).toHaveCount(0);
});

test("a release on missing footage leaves nothing waiting to auto-play", async ({ page }) => {
  const now = Date.now() / 1000;
  const requests = await openSingleCamera(page, {}, {}, {
    front: [
      { camera: "front", start: now - 3500, end: now - 1800 },
      { camera: "front", start: now - 1700, end: now - 50 },
    ],
  });
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const at = (offset) => view.end + offset;

  // First release outside any window: the window around the cursor builds
  // and plays, consuming its own play intent.
  await pressAt(page, box, view, at(-3000));
  await waitForPicture(page, ".recording-timeline");
  await page.mouse.up();
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl)
    .toBeTruthy();
  await expect
    .poll(async () => (await videoState(page))?.paused, { timeout: 10_000 })
    .toBe(false);
  const linksAfterFirst = requests.clipLink.length;
  await watchPlaying(page);

  // Second release lands in the gap between the clips: nothing is asked,
  // and the stalled play intent must be dropped, not kept for later.
  await pressAt(page, box, view, at(-2000));
  await moveAt(page, box, view, at(-1790));
  await page.waitForTimeout(400);
  await page.mouse.up();
  expect(requests.clipLink.length).toBe(linksAfterFirst);

  // Third drag: a stillness past the loaded window builds the window around
  // it; it attaches paused and must stay paused while the button is held.
  await pressAt(page, box, view, at(-1710));
  await moveAt(page, box, view, at(-1000));
  await expect
    .poll(() => requests.clipLink.length, { timeout: 15_000 })
    .toBe(linksAfterFirst + 1);
  const built = requests.clipLink[requests.clipLink.length - 1];
  const cursor = await cursorTime(page);
  expect(Math.abs(built.start - (cursor - 30))).toBeLessThan(1);
  await expect
    .poll(async () => (await videoState(page))?.playlistUrl)
    .toBe(built.url);
  await page.waitForTimeout(800);
  expect((await videoState(page)).paused).toBe(true);
  expect(await playingDelay(page)).toBeNull();
  await page.mouse.up();
  await playedWithin(page, 5000);
  expect(requests.clipLink.length).toBe(linksAfterFirst + 1);
});
