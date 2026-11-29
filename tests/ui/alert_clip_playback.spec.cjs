const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

// The alert dialog's "no clip" outcomes for review alerts and Motion entries, an alert in progress that plays its link, and the player's failure state: each message exact, a visible Retry, and one Retry tap that re-asks the route or rebuilds the player.

const activityAnswer = (request, reviews, motion = []) => {
  const params = new URL(request.url()).searchParams;
  return {
    after: Number(params.get("after")),
    before: Number(params.get("before")),
    motion_bucket_seconds: 30,
    reviews,
    motion,
  };
};

const REVIEW_ID = 1;

const activityReview = (id, bounds, clipUrl) => ({
  id,
  camera: "front",
  severity: "alert",
  start: bounds.start,
  end: bounds.end ?? null,
  labels: ["person"],
  media: {
    clip: clipUrl === null ? null : { url: clipUrl },
    snapshot: null,
  },
});

// The main page lists the card, the dialog re-asks `/activity` for its camera and
// plays the review it answers; `firstActivityAnswer` answers that first re-ask.
async function stubAlertModal(page, firstActivityAnswer, card) {
  const activityRequests = [];
  const clipLinkRequests = [];
  const playlistRequests = [];
  const media = { failing: false };
  const now = Date.now() / 1000;
  const fixture = {
    bounds: { start: now - 60, end: now - 50 },
    playlist:
      `/corvette/api/v1/media/front/start/${now - 60}/end/${now - 50}/master.m3u8`,
    link:
      `/corvette/api/v1/media/front/start/${now - 60}/end/${now - 60 + 90}/master.m3u8`,
    motion: {
      start: now - 180,
      end: now - 150,
      // The query is an address only the route could invent, so playing it proves the page used the answer.
      playlist:
        `/corvette/api/v1/media/front/start/${now - 180}/end/${now - 150}/master.m3u8?grant=issued-by-the-route`,
      still:
        `/corvette/api/v1/media/front/start/${now - 180}/end/${now - 150}/still.jpg?height=360&grant=issued-by-the-route`,
    },
  };
  const cardReview = () => {
    if (!card.openReview) {
      return activityReview(REVIEW_ID, fixture.bounds, fixture.playlist);
    }
    return activityReview(
      REVIEW_ID,
      { ...fixture.bounds, end: null },
      card.inProgressWithLink ? fixture.link : null,
    );
  };
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({ json: { cameras: [] } }),
  );
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    if (params.get("cameras")) {
      activityRequests.push(route.request().url());
      if (activityRequests.length === 1 && firstActivityAnswer) {
        return firstActivityAnswer(route, fixture);
      }
      if (!firstActivityAnswer && activityRequests.length === 1) {
        return route.fulfill({
          status: 500,
          json: { code: "unexpected", message: "a motion entry does not ask the activity route" },
        });
      }
      return route.fulfill({
        json: activityAnswer(route.request(), [
          activityReview(REVIEW_ID, fixture.bounds, fixture.playlist),
        ]),
      });
    }
    const reviews = card.motion ? [] : [cardReview()];
    const motion = card.motion
      ? [{ start: fixture.motion.start, level: 42, cameras: ["front"] }]
      : [];
    return route.fulfill({ json: activityAnswer(route.request(), reviews, motion) });
  });
  await page.route("**/corvette/api/v1/clip-link?*", (route) => {
    clipLinkRequests.push(route.request().url());
    if (refuseMalformedClipLinkQuery(route)) {
      return;
    }
    return card.clipLinkAnswer
      ? card.clipLinkAnswer(route, fixture, clipLinkRequests.length)
      : route.fulfill({ status: 500, json: { code: "unexpected", message: "no clip link was expected" } });
  });
  await page.route("**/corvette/api/v1/media/**", (route) => {
    const requestUrl = route.request().url();
    if (new URL(requestUrl).pathname.endsWith("/master.m3u8")) {
      playlistRequests.push(requestUrl);
      if (media.failing) {
        return route.fulfill({ status: 404 });
      }
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n",
      });
    }
    return route.fulfill({ status: 404 });
  });
  return { activityRequests, clipLinkRequests, fixture, media, playlistRequests };
}

async function assertUnavailabilityThenRetry(page, activityRequests, fixture, playlistRequests, message) {
  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  await expect(playback.getByRole("alert")).toHaveText(message);
  const retry = playback.getByRole("button", { name: "Retry" });
  await expect(retry).toBeVisible();
  const video = playback.locator("video");
  await expect(video).toHaveCount(0);
  await expect.poll(() => activityRequests.length).toBe(1);
  const activityUrl = new URL(activityRequests[0]);
  expect(activityUrl.pathname).toBe("/corvette/api/v1/activity");
  expect(activityUrl.searchParams.get("cameras")).toBe("front");
  expect(activityUrl.searchParams.get("include")).toBe("reviews");
  await retry.click();
  await expect.poll(() => activityRequests.length).toBe(2);
  await expect(video).toHaveAttribute("data-clip-url", fixture.playlist);
  await expect.poll(() =>
    playlistRequests.some((request) => {
      const recorded = new URL(request);
      return `${recorded.pathname}${recorded.search}` === fixture.playlist;
    }),
  ).toBe(true);
  await expect(retry).toHaveCount(0);
  await expect(playback.getByText(message)).toHaveCount(0);
}

async function assertMotionUnavailabilityThenRetry(page, stubbed, message) {
  await page.goto("/");
  await page.getByRole("button", { name: "Motion", exact: true }).click();
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  await expect(playback.getByRole("alert")).toHaveText(message);
  const retry = playback.getByRole("button", { name: "Retry" });
  await expect(retry).toBeVisible();
  const video = playback.locator("video");
  await expect(video).toHaveCount(0);
  // The card's still ask lands first, then the dialog's own clip-link request.
  await expect.poll(() => stubbed.clipLinkRequests.length).toBe(2);
  await retry.click();
  await expect.poll(() => stubbed.clipLinkRequests.length).toBe(3);
  await expect(video).toHaveAttribute("data-clip-url", stubbed.fixture.motion.playlist);
  await expect.poll(() =>
    stubbed.playlistRequests.some((request) => {
      const recorded = new URL(request);
      return `${recorded.pathname}${recorded.search}` === stubbed.fixture.motion.playlist;
    }),
  ).toBe(true);
  await expect(retry).toHaveCount(0);
  await expect(playback.getByText(message)).toHaveCount(0);
  expect(stubbed.activityRequests).toHaveLength(0);
}

test("an activity answer without the review says the server did not return the alert", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route, fixture) =>
      route.fulfill({
        json: activityAnswer(route.request(), [
          activityReview(2, fixture.bounds, fixture.playlist),
        ]),
      }),
    { openReview: false },
  );
  await assertUnavailabilityThenRetry(page, stubbed.activityRequests, stubbed.fixture, stubbed.playlistRequests,
    "The server did not return this alert.");
});

test("an alert in progress with no recording yet says so and offers Retry", async ({ page }) => {
  const testStartSeconds = Date.now() / 1000;
  const stubbed = await stubAlertModal(
    page,
    (route, fixture) =>
      route.fulfill({
        json: activityAnswer(route.request(), [
          activityReview(REVIEW_ID, { ...fixture.bounds, end: null }, null),
        ]),
      }),
    { openReview: true },
  );
  await assertUnavailabilityThenRetry(page, stubbed.activityRequests, stubbed.fixture, stubbed.playlistRequests,
    "This alert is still in progress and has no recording to play yet.");
  const activityUrl = new URL(stubbed.activityRequests[0]);
  expect(Number(activityUrl.searchParams.get("after"))).toBe(stubbed.fixture.bounds.start);
  const windowEnd = Number(activityUrl.searchParams.get("before"));
  expect(windowEnd).toBeGreaterThanOrEqual(testStartSeconds);
  expect(windowEnd).toBeLessThanOrEqual(Date.now() / 1000);
});

test("an alert still in progress with a link plays that link", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route, fixture) =>
      route.fulfill({
        json: activityAnswer(route.request(), [
          activityReview(REVIEW_ID, { ...fixture.bounds, end: null }, fixture.link),
        ]),
      }),
    { openReview: true, inProgressWithLink: true },
  );
  const link = stubbed.fixture.link;
  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  const video = playback.locator("video");
  await expect(video).toHaveAttribute("data-clip-url", link);
  await expect.poll(() =>
    stubbed.playlistRequests.some((request) => {
      const recorded = new URL(request);
      return `${recorded.pathname}${recorded.search}` === link;
    }),
  ).toBe(true);
  await expect(playback.getByRole("alert")).toHaveCount(0);
  await expect(playback.getByRole("button", { name: "Retry" })).toHaveCount(0);
  expect(stubbed.activityRequests.length).toBe(1);
});

test("an activity answer of 503 says the clip could not be loaded", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route) => route.fulfill({ status: 503, json: { error: "unavailable" } }),
    { openReview: false },
  );
  await assertUnavailabilityThenRetry(page, stubbed.activityRequests, stubbed.fixture, stubbed.playlistRequests,
    "Could not load this alert's clip.");
});

test("an aborted activity request says the clip could not be loaded", async ({ page }) => {
  const stubbed = await stubAlertModal(page, (route) => route.abort(), { openReview: false });
  await assertUnavailabilityThenRetry(page, stubbed.activityRequests, stubbed.fixture, stubbed.playlistRequests,
    "Could not load this alert's clip.");
});

test("a clip the player cannot play says so, and Retry builds a new player for the same link", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route, fixture) =>
      route.fulfill({
        json: activityAnswer(route.request(), [
          activityReview(REVIEW_ID, fixture.bounds, fixture.playlist),
        ]),
      }),
    { openReview: false },
  );
  stubbed.media.failing = true;
  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  const failure = playback.getByText("This clip did not play in this browser.");
  await expect(failure).toBeVisible();
  const retry = playback.getByRole("button", { name: "Retry" });
  await expect(retry).toBeVisible();
  const video = playback.locator("video");
  await expect(video).toHaveAttribute("data-clip-url", stubbed.fixture.playlist);
  await expect(playback.getByRole("alert")).toHaveText("This clip did not play in this browser.");
  const requestsBeforeRetry = stubbed.playlistRequests.length;
  await video.evaluate((element) => {
    element.firstPlayer = true;
  });
  stubbed.media.failing = false;
  await retry.click();
  await expect(failure).toHaveCount(0);
  await expect(retry).toHaveCount(0);
  await expect.poll(() => stubbed.playlistRequests.length).toBeGreaterThan(requestsBeforeRetry);
  await expect.poll(() => video.evaluate((element) => element.firstPlayer === true)).toBe(false);
  expect(stubbed.activityRequests.length).toBe(1);
});

test("a browser with no native HLS shows the same failure after hls.js fails", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route, fixture) =>
      route.fulfill({
        json: activityAnswer(route.request(), [
          activityReview(REVIEW_ID, fixture.bounds, fixture.playlist),
        ]),
      }),
    { openReview: false },
  );
  stubbed.media.failing = true;
  // Models a browser that cannot play HLS itself; the code checks the capability, never a browser name.
  await page.addInitScript(() => {
    HTMLMediaElement.prototype.canPlayType = () => "";
  });
  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback.getByText("This clip did not play in this browser.")).toBeVisible();
  await expect(playback.getByRole("button", { name: "Retry" })).toBeVisible();
  expect(stubbed.playlistRequests.length).toBe(1);
});

test("a motion entry plays the link the server issues for its range", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route) =>
      route.fulfill({
        status: 500,
        json: { code: "unexpected", message: "a motion entry does not ask the activity route" },
      }),
    {
      motion: true,
      clipLinkAnswer: (route, fixture) =>
        route.fulfill({ json: { url: fixture.motion.playlist, still: fixture.motion.still } }),
    },
  );
  await page.goto("/");
  await page.getByRole("button", { name: "Motion", exact: true }).click();
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  const video = playback.locator("video");
  await expect(video).toHaveAttribute("data-clip-url", stubbed.fixture.motion.playlist);
  await expect.poll(() =>
    stubbed.playlistRequests.some((request) => {
      const recorded = new URL(request);
      return `${recorded.pathname}${recorded.search}` === stubbed.fixture.motion.playlist;
    }),
  ).toBe(true);
  await expect(playback.getByRole("alert")).toHaveCount(0);
  await expect(playback.getByRole("button", { name: "Retry" })).toHaveCount(0);
  // One clip-link per card for its still (row 8), then the dialog's own request.
  expect(stubbed.clipLinkRequests).toHaveLength(2);
  const clipLinkUrl = new URL(stubbed.clipLinkRequests[0]);
  expect(clipLinkUrl.pathname).toBe("/corvette/api/v1/clip-link");
  expect(clipLinkUrl.searchParams.get("camera")).toBe("front");
  expect(clipLinkUrl.searchParams.get("height")).toBe("360");
  expect(clipLinkUrl.searchParams.get("start")).toBe(String(stubbed.fixture.motion.start));
  expect(clipLinkUrl.searchParams.get("end")).toBe(String(stubbed.fixture.motion.end));
  expect(stubbed.activityRequests).toHaveLength(0);
});

test("a motion entry with no recorded footage says so and offers Retry", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route) =>
      route.fulfill({
        status: 500,
        json: { code: "unexpected", message: "a motion entry does not ask the activity route" },
      }),
    {
      motion: true,
      clipLinkAnswer: (route, fixture, attempt) =>
        attempt === 2
          ? route.fulfill({ status: 404, json: { code: "not_found", message: "no recording" } })
          : route.fulfill({ json: { url: fixture.motion.playlist, still: fixture.motion.still } }),
    },
  );
  await assertMotionUnavailabilityThenRetry(
    page,
    stubbed,
    "There is no recording available for this alert.",
  );
});

test("a motion entry whose link request fails says the clip could not be loaded", async ({ page }) => {
  const stubbed = await stubAlertModal(
    page,
    (route) =>
      route.fulfill({
        status: 500,
        json: { code: "unexpected", message: "a motion entry does not ask the activity route" },
      }),
    {
      motion: true,
      clipLinkAnswer: (route, fixture, attempt) =>
        attempt === 2
          ? route.fulfill({
              status: 503,
              json: { code: "config_unavailable", message: "configuration unavailable" },
            })
          : route.fulfill({ json: { url: fixture.motion.playlist, still: fixture.motion.still } }),
    },
  );
  await assertMotionUnavailabilityThenRetry(page, stubbed, "Could not load this alert's clip.");
});
