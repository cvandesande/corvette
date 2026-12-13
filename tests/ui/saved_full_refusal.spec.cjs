const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");

// What a refused or nearly-full save shows in the event dialog: one plain line per
// failure kind, the Save control kept usable, and a confirmation before a full share.

const REVIEW_ID = 1;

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

async function stubEventDialog(page) {
  const now = Date.now() / 1000;
  const review = {
    id: REVIEW_ID,
    camera: "front",
    severity: "alert",
    start: now - 55,
    end: now - 49,
    labels: ["person"],
    media: {
      clip: {
        url: `/corvette/api/v1/media/front/start/${now - 60}/end/${now - 50}/master.m3u8`,
      },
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
}

async function stubSaved(page) {
  const saved = {
    posts: [],
    held: [],
    answer: () => ({ status: 201, json: {} }),
    usage: {
      saved_bytes: 1000,
      volume_bytes: 100000,
      max_percent: 30,
      warn_percent: 20,
    },
  };
  await page.route("**/corvette/api/v1/saved", (route) => {
    const request = route.request();
    if (request.method() === "GET") {
      return route.fulfill({ json: { videos: [], usage: saved.usage } });
    }
    saved.posts.push(request.postData());
    return route.fulfill(saved.answer());
  });
  return saved;
}

async function openDialogAndPressSave(page) {
  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  await playback.getByRole("button", { name: "Save", exact: true }).click();
  return playback;
}

test("a full saved list refuses in one plain line and the Save control stays", async ({ page }) => {
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  saved.answer = () => ({
    status: 409,
    json: {
      code: "saved_full",
      message: "the saved list is using its share of the disk; an admin needs to delete some",
    },
  });
  const playback = await openDialogAndPressSave(page);
  await expect(playback.getByRole("alert")).toHaveText(
    "The saved list is using its share of the disk; an admin needs to delete some.",
  );
  const control = playback.getByRole("button", { name: "Save", exact: true });
  await expect(control).toBeVisible();
  await expect(control).toBeEnabled();
});

test("a range longer than the save limit shows the server's own words", async ({ page }) => {
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  saved.answer = () => ({
    status: 400,
    json: { code: "bad_request", message: "`end` is more than 14400 seconds after `start`" },
  });
  const playback = await openDialogAndPressSave(page);
  await expect(playback.getByRole("alert")).toHaveText(
    "`end` is more than 14400 seconds after `start`",
  );
});

test("any other failure is one plain line naming the server's message", async ({ page }) => {
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  saved.answer = () => ({
    status: 500,
    json: { code: "unexpected", message: "the recorder did not answer" },
  });
  const playback = await openDialogAndPressSave(page);
  await expect(playback.getByRole("alert")).toHaveText(
    "Could not save the video: the recorder did not answer",
  );
});

test("an error body without words says the server did not explain", async ({ page }) => {
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  saved.answer = () => ({ status: 502, body: "a gateway in no shape to answer" });
  const playback = await openDialogAndPressSave(page);
  await expect(playback.getByRole("alert")).toHaveText(
    "Could not save the video: the server did not explain",
  );
});

test("a share at its warning level asks before saving and names the used share", async ({ page }) => {
  await stubEventDialog(page);
  const saved = await stubSaved(page);
  saved.usage.saved_bytes = 25000;
  const playback = await openDialogAndPressSave(page);
  await expect(
    playback.getByText(
      "Saved videos are filling their share of the recording disk: 25% used. Save anyway?",
    ),
  ).toBeVisible();
  expect(saved.posts).toHaveLength(0);
  await playback.getByRole("button", { name: "Save anyway" }).click();
  await expect.poll(() => saved.posts.length).toBe(1);
  await expect(playback.getByText("Saved the video.")).toBeVisible();
});
