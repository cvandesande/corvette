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
async function stubRecordingsPage(page, cameras, scrub = {}, markers = {}) {
  const scrubRequests = [];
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
        ranges: cameras.map((camera) => ({
          camera: camera.name,
          start: Number(params.get("start")),
          end: Number(params.get("end")),
        })),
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
    return route.fulfill({
      json: {
        url: `/corvette/api/v1/media/${camera}/start/${start - 4}/end/${end + 4}/master.m3u8`,
        still: `/corvette/api/v1/media/${camera}/start/${start}/end/${end}/still.jpg?height=${params.get("height")}`,
      },
    });
  });
  await page.route("**/corvette/api/v1/media/**", (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path.endsWith(".m3u8")) {
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: "#EXTM3U\n#EXT-X-ENDLIST\n",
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
  return scrubRequests;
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

async function openSingleCamera(page, scrub = {}, markers = {}) {
  const scrubRequests = await stubRecordingsPage(page, ONE_CAMERA, scrub, markers);
  await page.goto("/recordings");
  await page.selectOption("select", "front");
  await page.getByRole("button", { name: "Last hour" }).click();
  const track = page.locator(".recording-timeline .timeline-track");
  await expect(track).toBeVisible();
  await track.scrollIntoViewIfNeeded();
  return scrubRequests;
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
  const scrubRequests = await openSingleCamera(page);
  const box = await trackBox(page);
  const view = await viewWindow(page);
  const t0 = view.start + (view.end - view.start) / 2;
  await pressAt(page, box, view, t0);
  await waitForPicture(page, ".recording-timeline");
  const afterPress = scrubRequests.length;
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
  const settled = scrubRequests.length;
  for (const t of forward ? [start + 50, start + 55] : [start + 10, start + 5]) {
    await moveAt(page, box, view, t);
  }
  expect(scrubRequests.length).toBe(settled);

  const beforeEnter = scrubRequests.length;
  await moveAt(page, box, view, start + 70);
  await page.waitForTimeout(300);
  expect(scrubRequests.length - beforeEnter).toBeLessThanOrEqual(2);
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
  const scrubRequests = await openSingleCamera(page);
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
  expect(scrubRequests.some((request) => request.start === targetStart)).toBe(true);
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
  const scrubRequests = await openSingleCamera(page, scrub);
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
  expect(scrubRequests.some((request) => request.start === targetStart)).toBe(true);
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
  const scrubRequests = await stubRecordingsPage(page, cameras);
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
  expect(scrubRequests.some((request) => request.camera === "front")).toBe(true);
  expect(scrubRequests.some((request) => request.camera === "back")).toBe(true);
  expect(
    await shownPictureTime(page, '.all-cameras-tile[data-camera="front"]'),
  ).not.toBeNull();
  await page.mouse.up();
});
