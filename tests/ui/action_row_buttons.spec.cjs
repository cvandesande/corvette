const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { mkdirSync } = require("node:fs");
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");
const { refuseMalformedEventsQuery } = require("./events_query.cjs");
const { refuseMalformedPreviewsQuery } = require("./previews_query.cjs");
const { refuseMalformedRecordingsQuery } = require("./recordings_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

// The Save and Download action row: one line with the dialog's Close button, never over the player at any width, and one shared look between the Save button and the Download link.

const SHOT_DIR = process.env.SHOTS_DIR ?? "";
if (SHOT_DIR) {
  mkdirSync(SHOT_DIR, { recursive: true });
}

const shot = (page, name) =>
  SHOT_DIR ? page.screenshot({ path: `${SHOT_DIR}/${name}.png` }) : Promise.resolve();

const VIEWPORTS = [
  { name: "desktop", width: 1280, height: 800 },
  { name: "phone", width: 390, height: 800 },
];

const disjoint = (a, b) =>
  a.x + a.width <= b.x + 0.5 ||
  b.x + b.width <= a.x + 0.5 ||
  a.y + a.height <= b.y + 0.5 ||
  b.y + b.height <= a.y + 0.5;

const contains = (outer, inner) =>
  inner.x >= outer.x - 1 &&
  inner.y >= outer.y - 1 &&
  inner.x + inner.width <= outer.x + outer.width + 1 &&
  inner.y + inner.height <= outer.y + outer.height + 1;

const lookOf = (locator) =>
  locator.evaluate((element) => {
    const style = getComputedStyle(element);
    return {
      radius: style.borderRadius,
      family: style.fontFamily,
      size: style.fontSize,
      color: style.color,
      border: style.borderTopColor,
      background: style.backgroundColor,
    };
  });

const reviewFixture = () => {
  const now = Date.now() / 1000;
  return {
    clip: `/corvette/api/v1/media/front/start/${now - 60}/end/${now - 50}/master.m3u8`,
    review: {
      id: 1,
      camera: "front",
      severity: "alert",
      start: now - 55,
      end: now - 49,
      labels: ["person"],
      media: {
        clip: { url: null },
        snapshot: {
          url: `/corvette/api/v1/media/front/start/${now - 55}/end/${now - 49}/still.jpg?height=360`,
        },
      },
    },
  };
};

async function stubEventDialog(page) {
  const fixture = reviewFixture();
  fixture.review.media.clip = { url: fixture.clip };
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({ json: { cameras: [] } }),
  );
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    return route.fulfill({
      json: {
        after: Number(params.get("after")),
        before: Number(params.get("before")),
        motion_bucket_seconds: 30,
        reviews: [fixture.review],
        motion: [],
      },
    });
  });
  await page.route("**/corvette/api/v1/media/**", (route) => {
    const path = new URL(route.request().url()).pathname;
    if (path.endsWith("/master.m3u8")) {
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n",
      });
    }
    if (path.endsWith("/still.jpg")) {
      return route.fulfill({ contentType: "image/jpeg", body: Buffer.alloc(0) });
    }
    return route.fulfill({ status: 404 });
  });
  return fixture;
}

const DEFAULT_USAGE = {
  saved_bytes: 1000,
  volume_bytes: 100000,
  max_percent: 30,
  warn_percent: 20,
};

async function stubSaved(page) {
  const saved = {
    held: [],
    hold: false,
    usage: { ...DEFAULT_USAGE },
    answer: () => ({ status: 201, json: {} }),
  };
  await page.route("**/corvette/api/v1/saved", (route) => {
    const request = route.request();
    if (request.method() === "GET") {
      return route.fulfill({ json: { videos: [], usage: saved.usage } });
    }
    if (saved.hold) {
      saved.held.push(route);
      return;
    }
    return route.fulfill(saved.answer());
  });
  return saved;
}

const CAMERA_ANSWER = {
  cameras: [
    { name: "front", display_name: "Front", order: 1, detect_width: 640, detect_height: 480 },
  ],
};

async function stubRecordingsPage(page) {
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({ json: CAMERA_ANSWER }),
  );
  await page.route("**/corvette/api/v1/events?*", (route) => {
    if (refuseMalformedEventsQuery(route)) {
      return;
    }
    return route.fulfill({ json: { reviews: [] } });
  });
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    return route.fulfill({
      json: {
        after: Number(params.get("after")),
        before: Number(params.get("before")),
        motion_bucket_seconds: 30,
        reviews: [],
        motion: [],
      },
    });
  });
  await page.route("**/corvette/api/v1/recordings?*", (route) => {
    if (refuseMalformedRecordingsQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    return route.fulfill({
      json: {
        ranges: [
          {
            camera: params.get("camera") ?? "front",
            start: Number(params.get("start")),
            end: Number(params.get("end")),
          },
        ],
      },
    });
  });
  await page.route("**/corvette/api/v1/previews?*", (route) => {
    if (refuseMalformedPreviewsQuery(route)) {
      return;
    }
    return route.fulfill({ json: { previews: [] } });
  });
  await page.route("**/corvette/api/v1/clip-link?*", (route) => {
    if (refuseMalformedClipLinkQuery(route)) {
      return;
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
    if (path.endsWith("/master.m3u8")) {
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: '#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000000,RESOLUTION=640x360\nindex.m3u8\n',
      });
    }
    if (path.endsWith("/index.m3u8")) {
      const firstPiece = Number(path.split("/start/")[1].split("/end/")[0]) + 1;
      let body = '#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI="init-0.mp4"\n';
      body += `#EXT-X-PROGRAM-DATE-TIME:${new Date(firstPiece * 1000).toISOString()}\n`;
      for (let n = 0; n < 16; n += 1) {
        body += `#EXTINF:2.000,\nseg-${n}.m4s\n`;
      }
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: `${body}#EXT-X-ENDLIST\n`,
      });
    }
    if (/\/(seg-\d+\.m4s|init-\d+\.mp4)$/.test(path)) {
      return route.fulfill({ contentType: "video/mp4", body: Buffer.alloc(0) });
    }
    if (path.endsWith("/still.jpg")) {
      return route.fulfill({ contentType: "image/jpeg", body: Buffer.alloc(0) });
    }
    return route.fulfill({
      contentType: "application/mp4",
      headers: { "Cache-Control": "no-store" },
      body: Buffer.alloc(8),
    });
  });
}

async function openDialog(page) {
  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  const video = playback.locator("video");
  await expect(video).toBeVisible();
  await expect(playback.getByRole("button", { name: "Save", exact: true })).toBeVisible();
  await expect(playback.getByRole("link", { name: "Download", exact: true })).toBeVisible();
  return playback;
}

async function openDownloadBlock(page, phone) {
  await page.goto("/events");
  if (phone) {
    // Narrow widths fold the camera and time controls behind a disclosure button.
    await page.getByRole("button", { name: "Choose camera and times" }).click();
  }
  await page.selectOption(".recording-calendar select", "front");
  await page.getByRole("button", { name: "Last 10 minutes" }).click();
  const group = page.getByRole("group", { name: "Download the recording" });
  await expect(group.getByRole("link", { name: "Download video" })).toBeVisible();
  const video = page.locator("video.recording-player").first();
  await expect(video).toBeVisible();
  return group;
}

const saveButton = (scope) => scope.getByRole("button", { name: "Save", exact: true });

const titleHeight = (playback) =>
  playback.locator("h2").evaluate((el) => el.getBoundingClientRect().height);

const bottomOf = (...boxes) => Math.max(...boxes.map((box) => box.y + box.height));

for (const viewport of VIEWPORTS) {
  test(`the dialog's Save and Download share Close's line and never cross the player on ${viewport.name} width`, async ({ page }) => {
    await page.setViewportSize({ width: viewport.width, height: viewport.height });
    await stubEventDialog(page);
    await stubSaved(page);
    const playback = await openDialog(page);
    const [videoBox, saveBox, downloadBox, closeBox, dialogBox] = await Promise.all([
      playback.locator("video").boundingBox(),
      saveButton(playback).boundingBox(),
      playback.getByRole("link", { name: "Download", exact: true }).boundingBox(),
      playback.getByRole("button", { name: "Close" }).boundingBox(),
      playback.boundingBox(),
    ]);
    await shot(page, `dialog-${viewport.name}`);
    expect(Math.abs(saveBox.y - downloadBox.y)).toBeLessThanOrEqual(2);
    expect(Math.abs(saveBox.y - closeBox.y)).toBeLessThanOrEqual(2);
    expect(saveBox.x).toBeLessThan(downloadBox.x);
    expect(saveBox.x + saveBox.width).toBeLessThanOrEqual(closeBox.x);
    expect(downloadBox.x + downloadBox.width).toBeLessThanOrEqual(closeBox.x);
    const fontSize = await page.evaluate(() => parseFloat(getComputedStyle(document.documentElement).fontSize));
    expect(Math.abs(downloadBox.x - (saveBox.x + saveBox.width) - fontSize * 0.5)).toBeLessThanOrEqual(0.5);
    if (viewport.width < 704) {
      const inset = await playback.evaluate(
        (el) => parseFloat(getComputedStyle(el).paddingRight) + parseFloat(getComputedStyle(el).borderRightWidth),
      );
      const rowBox = await playback.locator(".playback-actions").boundingBox();
      expect(Math.abs(rowBox.x + rowBox.width - (dialogBox.x + dialogBox.width - inset))).toBeLessThanOrEqual(0.5);
    }
    expect(disjoint(saveBox, videoBox)).toBe(true);
    expect(disjoint(downloadBox, videoBox)).toBe(true);
    expect(contains(dialogBox, saveBox)).toBe(true);
    expect(contains(dialogBox, downloadBox)).toBe(true);
  });

  test(`the dialog's Save and Download look like one family with Close on ${viewport.name} width`, async ({ page }) => {
    await page.setViewportSize({ width: viewport.width, height: viewport.height });
    await stubEventDialog(page);
    await stubSaved(page);
    const playback = await openDialog(page);
    const [saveLook, downloadLook, closeLook] = await Promise.all([
      lookOf(saveButton(playback)),
      lookOf(playback.getByRole("link", { name: "Download", exact: true })),
      lookOf(playback.getByRole("button", { name: "Close" })),
    ]);
    expect(saveLook.radius).toBe(downloadLook.radius);
    expect(saveLook.family).toBe(downloadLook.family);
    expect(saveLook.size).toBe(downloadLook.size);
    expect(saveLook.radius).toBe(closeLook.radius);
  });

  test(`the download block's Save and Download share one line below its player on ${viewport.name} width`, async ({ page }) => {
    await page.setViewportSize({ width: viewport.width, height: viewport.height });
    await stubRecordingsPage(page);
    const group = await openDownloadBlock(page, viewport.width < 704);
    const link = group.getByRole("link", { name: "Download video" });
    const save = saveButton(page);
    await expect(save).toBeVisible();
    const [videoBox, groupBox, saveBox, linkBox] = await Promise.all([
      page.locator("video.recording-player").first().boundingBox(),
      group.boundingBox(),
      save.boundingBox(),
      link.boundingBox(),
    ]);
    await shot(page, `block-${viewport.name}`);
    expect(Math.abs(saveBox.y - linkBox.y)).toBeLessThanOrEqual(2);
    expect(saveBox.x).toBeLessThan(linkBox.x);
    expect(Math.min(saveBox.y, linkBox.y)).toBeGreaterThanOrEqual(
      videoBox.y + videoBox.height,
    );
    expect(contains(groupBox, saveBox)).toBe(true);
    const [saveLook, linkLook] = await Promise.all([lookOf(save), lookOf(link)]);
    expect(saveLook.radius).toBe(linkLook.radius);
    expect(saveLook.family).toBe(linkLook.family);
    expect(saveLook.size).toBe(linkLook.size);
  });
}

const SAVE_STATES = [
  { name: "saved", statusText: "Saved the video." },
  { name: "already", answer: () => ({ status: 200, json: {} }), statusText: "This video is already saved." },
  {
    name: "refused",
    answer: () => ({ status: 409, json: { code: "saved_full", message: "the saved list is using its share of the disk" } }),
    statusText: "The saved list is using its share of the disk; an admin needs to delete some.",
  },
  {
    name: "confirm",
    usage: { saved_bytes: 25000, volume_bytes: 100000, max_percent: 30, warn_percent: 20 },
    statusText: "Saved videos are filling their share of the recording disk: 25% used. Save anyway?",
  },
];

for (const viewport of VIEWPORTS) {
  for (const state of SAVE_STATES) {
    test(`an answered ${state.name} keeps the dialog's buttons on one line on ${viewport.name} width`, async ({ page }) => {
      await page.setViewportSize({ width: viewport.width, height: viewport.height });
      await stubEventDialog(page);
      const saved = await stubSaved(page);
      if (state.usage) saved.usage = { ...state.usage };
      if (state.answer) saved.answer = state.answer;
      const playback = await openDialog(page);
      const idleTitle = await titleHeight(playback);
      await saveButton(playback).click();
      const status = playback.getByText(state.statusText, { exact: true });
      await expect(status).toBeVisible();
      const [videoBox, saveBox, downloadBox, closeBox, statusBar] = await Promise.all([
        playback.locator("video").boundingBox(),
        saveButton(playback).boundingBox(),
        playback.getByRole("link", { name: "Download", exact: true }).boundingBox(),
        playback.getByRole("button", { name: "Close" }).boundingBox(),
        status.boundingBox(),
      ]);
      await shot(page, `state-${state.name}-${viewport.name}`);
      const bottom = bottomOf(saveBox, downloadBox, closeBox);
      expect(Math.abs(saveBox.y - downloadBox.y)).toBeLessThanOrEqual(1);
      expect(Math.abs(saveBox.y - closeBox.y)).toBeLessThanOrEqual(1);
      expect(statusBar.y).toBeGreaterThanOrEqual(bottom);
      for (const box of [saveBox, downloadBox, closeBox]) {
        expect(disjoint(box, videoBox)).toBe(true);
      }
      expect(Math.abs((await titleHeight(playback)) - idleTitle)).toBeLessThanOrEqual(1);
      if (state.name === "confirm") {
        const anyway = await playback.getByRole("button", { name: "Save anyway" }).boundingBox();
        expect(anyway.y).toBeGreaterThanOrEqual(bottom);
      }
    });
  }
}

test("an answered Save keeps the download block's row on one line", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await stubRecordingsPage(page);
  await stubSaved(page);
  const group = await openDownloadBlock(page, false);
  const save = saveButton(page);
  await save.click();
  const status = group.getByText("Saved the video.", { exact: true });
  await expect(status).toBeVisible();
  const [videoBox, saveBox, linkBox, statusBar] = await Promise.all([
    page.locator("video.recording-player").first().boundingBox(),
    save.boundingBox(),
    group.getByRole("link", { name: "Download video" }).boundingBox(),
    status.boundingBox(),
  ]);
  await shot(page, "block-saved-desktop");
  expect(Math.abs(saveBox.y - linkBox.y)).toBeLessThanOrEqual(1);
  expect(statusBar.y).toBeGreaterThanOrEqual(bottomOf(saveBox, linkBox));
  expect(disjoint(statusBar, videoBox)).toBe(true);
});

test("a working Save shows its disabled look", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  const playback = await openDialog(page);
  const control = saveButton(playback);
  const idleLook = await lookOf(control);
  saved.hold = true;
  await control.click();
  await expect(control).toBeDisabled();
  const busyLook = await lookOf(control);
  expect(busyLook.color).not.toBe(idleLook.color);
  expect(busyLook.border).not.toBe(idleLook.border);
});
