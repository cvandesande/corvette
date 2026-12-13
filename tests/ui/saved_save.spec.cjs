const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");
const { refuseMalformedEventsQuery } = require("./events_query.cjs");
const { refuseMalformedPreviewsQuery } = require("./previews_query.cjs");
const { refuseMalformedRecordingsQuery } = require("./recordings_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

// Saving from the event dialog and from the recordings download block: each press posts the range its own offer shows, every answer leaves one line, and a pressed Save waits on the server.

const REVIEW_ID = 1;

const DEFAULT_USAGE = {
  saved_bytes: 1000,
  volume_bytes: 100000,
  max_percent: 30,
  warn_percent: 20,
};

const activityAnswer = (request, reviews) => {
  const params = new URL(request.url()).searchParams;
  return {
    after: Number(params.get("after")),
    before: Number(params.get("before")),
    motion_bucket_seconds: 30,
    reviews,
    motion: [],
  };
};

// The issued clip covers seconds wider than the review's own bounds, so a posted
// range equal to the clip's proves the control used the issued link.
async function stubEventDialog(page) {
  const now = Date.now() / 1000;
  const fixture = {
    clip: `/corvette/api/v1/media/front/start/${now - 60}/end/${now - 50}/master.m3u8`,
  };
  const review = {
    id: REVIEW_ID,
    camera: "front",
    severity: "alert",
    start: now - 55,
    end: now - 49,
    labels: ["person"],
    media: {
      clip: { url: fixture.clip },
      snapshot: {
        url: `/corvette/api/v1/media/front/start/${now - 55}/end/${now - 49}/still.jpg?height=360`,
      },
    },
  };
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({ json: { cameras: [] } }),
  );
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    return route.fulfill({ json: activityAnswer(route.request(), [review]) });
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
  return { fixture };
}

// One route answers both verbs: the GET carries the share, the POST records its
// body and can be held open or answered with any status.
async function stubSaved(page) {
  const saved = {
    posts: [],
    usageRequests: 0,
    held: [],
    hold: false,
    answer: () => ({ status: 201, json: {} }),
    usage: { ...DEFAULT_USAGE },
  };
  await page.route("**/corvette/api/v1/saved", (route) => {
    const request = route.request();
    if (request.method() === "GET") {
      saved.usageRequests += 1;
      return route.fulfill({ json: { videos: [], usage: saved.usage } });
    }
    saved.posts.push(request.postData());
    if (saved.hold) {
      saved.held.push(route);
      return;
    }
    return route.fulfill(saved.answer());
  });
  return saved;
}

async function openDialog(page) {
  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  return playback;
}

const saveButton = (scope) => scope.getByRole("button", { name: "Save", exact: true });

const clipSeconds = (url) => ({
  start: Number(url.split("/start/")[1].split("/end/")[0]),
  end: Number(url.split("/end/")[1].split("/master.m3u8")[0]),
});

const downloadSeconds = (href) => ({
  start: Number(href.split("/start/")[1].split("/end/")[0]),
  end: Number(href.split("/end/")[1].split("/download.mp4")[0]),
});

const cameraAnswer = {
  cameras: [
    {
      name: "front",
      display_name: "Front",
      order: 1,
      detect_width: 640,
      detect_height: 480,
    },
  ],
};

async function stubRecordingsPage(page) {
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({ json: cameraAnswer }),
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

test("the dialog's Save posts the padded range of the clip it plays and the event's id", async ({ page }) => {
  const { fixture } = await stubEventDialog(page);
  const saved = await stubSaved(page);
  const playback = await openDialog(page);
  await saveButton(playback).click();
  await expect(playback.getByText("Saved the video.")).toBeVisible();
  expect(saved.posts).toHaveLength(1);
  expect(JSON.parse(saved.posts[0])).toEqual({
    camera: "front",
    ...clipSeconds(fixture.clip),
    event: REVIEW_ID,
  });
  expect(saved.usageRequests).toBe(1);
});

test("the dialog's Download link points at the issued clip address's own download", async ({ page }) => {
  const { fixture } = await stubEventDialog(page);
  const playback = await openDialog(page);
  const link = playback.getByRole("link", { name: "Download", exact: true });
  await expect(link).toHaveAttribute(
    "href",
    fixture.clip.replace("/master.m3u8", "/download.mp4"),
  );
  await expect(link).toHaveAttribute("download", "");
});

test("a pressed Save stays disabled until the server answers", async ({ page }) => {
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  saved.hold = true;
  const playback = await openDialog(page);
  const control = saveButton(playback);
  await control.click();
  await expect(control).toBeDisabled();
  await expect.poll(() => saved.held.length).toBe(1);
  await saved.held[0].fulfill({ status: 201, json: {} });
  await expect(playback.getByText("Saved the video.")).toBeVisible();
  await expect(control).toBeEnabled();
});

test("a range already in the saved list is reported as already saved", async ({ page }) => {
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  saved.answer = () => ({ status: 200, json: {} });
  const playback = await openDialog(page);
  await saveButton(playback).click();
  await expect(playback.getByText("This video is already saved.")).toBeVisible();
  expect(saved.posts).toHaveLength(1);
});

test("the download block's Save keeps the range its first link offers", async ({ page }) => {
  await stubRecordingsPage(page);
  const saved = await stubSaved(page);
  await page.goto("/recordings");
  await page.selectOption("select", "front");
  await page.getByRole("button", { name: "Last 10 minutes" }).click();
  const link = page
    .getByRole("group", { name: "Download the recording" })
    .getByRole("link", { name: "Download video" });
  await expect(link).toBeVisible();
  const href = await link.getAttribute("href");
  await saveButton(page).click();
  await expect(page.getByText("Saved the video.")).toBeVisible();
  expect(saved.posts).toHaveLength(1);
  expect(JSON.parse(saved.posts[0])).toEqual({
    camera: "front",
    ...downloadSeconds(href),
  });
});
