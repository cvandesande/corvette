const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");
const { refuseMalformedEventsQuery } = require("./events_query.cjs");
const { refuseMalformedPreviewsQuery } = require("./previews_query.cjs");
const { refuseMalformedRecordingsQuery } = require("./recordings_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

const isRecordingPayload = (request) =>
  new URL(request.url()).pathname.includes("split___recordings_route_view_");

// Calendar availability as recorded ranges: one recorded minute at each of the
// last `count` local noons, which overlaps its local day even on a
// daylight-saving shift.
const recentRecordingRanges = (count) =>
  Array.from({ length: count }, (_, offset) => {
    const noon = new Date();
    noon.setHours(12, 0, 0, 0);
    noon.setDate(noon.getDate() - offset);
    const start = noon.getTime() / 1000;
    return { camera: "front", start, end: start + 60 };
  });

const rangesForDates = (dates) =>
  dates.map((date) => {
    const start = Date.parse(`${date}T12:00:00`) / 1000;
    return { camera: "front", start, end: start + 60 };
  });

// Civil-date arithmetic, done in UTC where no daylight-saving shift can occur.
const consecutiveDates = (lastDate, count) =>
  Array.from({ length: count }, (_, index) => {
    const date = new Date(`${lastDate}T00:00:00Z`);
    date.setUTCDate(date.getUTCDate() - (count - 1 - index));
    return date.toISOString().slice(0, 10);
  });

// A 1x1 PNG. An <img> fires `error` on an empty body, so any test that asserts
// an image was kept rather than replaced has to serve bytes that decode.
const DECODABLE_IMAGE = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==",
  "base64",
);

const calendarDayLabel = (date) =>
  `${new Intl.DateTimeFormat("en-IE", { timeZone: "UTC" }).format(
    new Date(`${date}T00:00:00Z`),
  )}, recordings available`;

test.describe("daylight-saving date conversion", () => {
  test.use({ timezoneId: "America/New_York" });

  const transitions = [
    { day: "23-hour day", now: "2026-03-09T00:30:00-04:00", lastDate: "2026-03-09" },
    { day: "25-hour day", now: "2026-11-01T23:30:00-05:00", lastDate: "2026-11-01" },
  ];

  for (const { day, now, lastDate } of transitions) {
    test(`event calendar covers every local date across a ${day}`, async ({ page }) => {
      const dates = consecutiveDates(lastDate, 21);
      await page.clock.setFixedTime(new Date(now));
      await page.route("**/corvette/api/v1/recordings?*", (route) => {
        if (refuseMalformedRecordingsQuery(route)) {
          return;
        }
        return route.fulfill({ json: { ranges: rangesForDates(dates) } });
      });
      await page.route("**/corvette/api/v1/activity?*", (route) =>
        route.fulfill({
          json: { after: 0, before: 0, motion_bucket_seconds: 30, reviews: [], motion: [] },
        }),
      );

      await page.goto("/events");
      const eventDays = page.getByRole("group", { name: "Event days" }).getByRole("button");
      await expect(eventDays).toHaveCount(21);
      expect(
        await eventDays.evaluateAll((buttons) =>
          buttons.map((button) => button.getAttribute("aria-label")),
        ),
      ).toEqual(dates.map(calendarDayLabel));
    });
  }
});

test.describe("single-day request bounds", () => {
  test.use({ timezoneId: "America/New_York" });

  // Frigate matches reviews with `start_time < before`, so a day's upper bound is
  // exclusive and belongs at the *next* day's local midnight. Browsing 31 July
  // therefore asks Frigate for everything before 1 August 00:00; an end bound of
  // 23:59 on the day itself would silently drop its final minute.
  test("a chosen day is requested from its local midnight to the next", async ({ page }) => {
    const julyThirtyFirstStart = 1785470400;
    const augustFirstStart = 1785556800;
    const reviewBounds = [];
    const motionBounds = [];
    const boundsOf = (request) => {
      const params = new URL(request.url()).searchParams;
      return [Number(params.get("after")), Number(params.get("before"))];
    };

    await page.clock.setFixedTime(new Date("2026-08-03T12:00:00-04:00"));
    await page.route("**/corvette/api/v1/recordings?*", (route) => {
      if (refuseMalformedRecordingsQuery(route)) {
        return;
      }
      return route.fulfill({ json: { ranges: rangesForDates(consecutiveDates("2026-08-03", 21)) } });
    });
    await page.route("**/corvette/api/v1/activity?*", (route) => {
      const params = new URL(route.request().url()).searchParams;
      const bounds = [Number(params.get("after")), Number(params.get("before"))];
      (params.get("include") === "motion" ? motionBounds : reviewBounds).push(bounds);
      return route.fulfill({
        json: {
          after: bounds[0], before: bounds[1],
          motion_bucket_seconds: 30, reviews: [], motion: [],
        },
      });
    });

    await page.goto("/events");
    const eventDays = page.getByRole("group", { name: "Event days" }).getByRole("button");
    await expect(eventDays).toHaveCount(21);
    await expect(eventDays.nth(17)).toHaveAccessibleName(calendarDayLabel("2026-07-31"));
    await eventDays.nth(17).click();

    await expect
      .poll(() => reviewBounds)
      .toContainEqual([julyThirtyFirstStart, augustFirstStart]);
    await expect
      .poll(() => motionBounds)
      .toContainEqual([julyThirtyFirstStart, augustFirstStart]);
  });
});

test("recording payload loads only after recordings navigation", async ({ page }) => {
  const recordingPayloads = [];
  page.on("request", (request) => {
    if (isRecordingPayload(request)) recordingPayloads.push(request.url());
  });

  await page.goto("/");
  await expect(page.getByRole("link", { name: "Recordings" })).toBeVisible();
  await expect(page.getByRole("link", { name: "Monitor" })).toHaveAttribute(
    "href",
    "/monitor",
  );
  expect(recordingPayloads).toEqual([]);

  await page.getByRole("link", { name: "Events" }).click();
  await expect(page).toHaveURL(/\/events$/);
  expect(recordingPayloads).toEqual([]);

  await page.getByRole("link", { name: "Recordings" }).click();
  await expect(page).toHaveURL(/\/recordings$/);
  await expect.poll(() => recordingPayloads.length).toBe(1);
});

test("events route supports direct navigation", async ({ page }) => {
  const response = await page.goto("/events");

  expect(response?.status()).toBe(200);
  await expect(page.getByRole("link", { name: "Recordings" })).toBeVisible();
});

test.describe("recording timeline", () => {
  // One camera with two retained spans in the last hour: an earlier one that
  // recorded motion, and a later one that did not. Two reviews sit inside the
  // window, the first of them instantaneous.
  let now;
  let clipLinkRequests;

  test.beforeEach(async ({ page }) => {
    now = Date.now() / 1000;
    await page.addInitScript(() => {
      HTMLMediaElement.prototype.play = function play() {
        Object.defineProperty(this, "paused", { configurable: true, get: () => false });
        this.dispatchEvent(new Event("play"));
        return Promise.resolve();
      };
    });
    await page.route("**/corvette/api/v1/cameras", (route) =>
      route.fulfill({
        json: {
          cameras: [
            {
              name: "front",
              display_name: "Front",
              order: 0,
              detect_width: 1920,
              detect_height: 1080,
            },
          ],
        },
      }),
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
      const answer = (reviews, motion) => ({
        after: Number(params.get("after")),
        before: Number(params.get("before")),
        motion_bucket_seconds: 30,
        reviews,
        motion,
      });
      if (params.get("include") === "motion") {
        return route.fulfill({
          json: answer([], [{ start: now - 510, level: 5, cameras: ["front"] }]),
        });
      }
      return route.fulfill({
        json: answer(
          [
            {
              id: 1, camera: "front", severity: "detection",
              start: now - 1800, end: now - 1800,
              labels: ["car"], media: { clip: null, snapshot: null },
            },
            {
              id: 2, camera: "front", severity: "alert",
              start: now - 200, end: now - 190,
              labels: ["person"], media: { clip: null, snapshot: null },
            },
          ],
          [],
        ),
      });
    });
    await page.route("**/corvette/api/v1/recordings?*", (route) => {
      if (refuseMalformedRecordingsQuery(route)) {
        return;
      }
      const params = new URL(route.request().url()).searchParams;
      // The player asks for its camera's ranges; the calendar asks for the
      // whole camera set and needs every recent day covered.
      const ranges = params.get("camera")
        ? [
            { camera: "front", start: now - 510, end: now - 480 },
            { camera: "front", start: now - 210, end: now - 180 },
          ]
        : recentRecordingRanges(21);
      return route.fulfill({ json: { ranges } });
    });
    await page.route("**/corvette/api/v1/previews?*", (route) => {
      if (refuseMalformedPreviewsQuery(route)) {
        return;
      }
      return route.fulfill({
        json: {
          previews: [
            {
              camera: "front",
              start: now - 3600,
              end: now,
              url: "/corvette/api/v1/previews/front/hour.mp4",
            },
          ],
        },
      });
    });
    await page.route("**/corvette/api/v1/previews/front/hour.mp4", (route) =>
      route.fulfill({ contentType: "video/mp4", body: Buffer.alloc(0) }),
    );
    clipLinkRequests = [];
    await page.route("**/corvette/api/v1/clip-link?*", (route) => {
      if (refuseMalformedClipLinkQuery(route)) {
        return;
      }
      const params = new URL(route.request().url()).searchParams;
      clipLinkRequests.push(route.request().url());
      const start = Number(params.get("start"));
      const end = Number(params.get("end"));
      return route.fulfill({
        json: {
          url: `/corvette/api/v1/media/front/start/${start - 4}/end/${end + 4}/master.m3u8`,
          still: `/corvette/api/v1/media/front/start/${start}/end/${end}/still.jpg`,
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
      return route.fulfill({ contentType: "image/jpeg", body: Buffer.alloc(0) });
    });

    await page.goto("/events");
    // "All cameras" is the page's own default (issue #22 D-5); every test in
    // this block exercises the single-camera path, so it must explicitly
    // pick the one mocked camera rather than relying on a former
    // default-to-first-camera behavior that no longer exists.
    await page.getByLabel("Camera").selectOption("front");
    await page.getByRole("button", { name: "Last hour" }).click();
    await expect(page.getByRole("region", { name: "Recording timeline" })).toBeVisible();
  });

  test("marks each retained span, motion span and review severity", async ({ page }) => {
    await expect(page.locator(".timeline-availability")).toHaveCount(2);
    await expect(page.locator(".timeline-activity")).toHaveCount(3);
    await expect(page.locator(".timeline-motion-recording")).toHaveCount(1);
    await expect(
      page.locator(".timeline-activity.activity-detection.timeline-point"),
    ).toHaveCount(1);
  });

  test("scrubs against Frigate's low-resolution preview video", async ({ page }) => {
    await expect(page.locator(".timeline-player")).toHaveAttribute(
      "src",
      "/corvette/api/v1/previews/front/hour.mp4",
    );
  });

  test("advances through each later activity and stops after the last", async ({ page }) => {
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 510, 0);

    await page.locator(".timeline-motion-recording").click();
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 510, 0);

    await page.locator(".timeline-player").dispatchEvent("ended");
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 200, 0);

    await page.locator(".timeline-player").dispatchEvent("ended");
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 190, 0);
    await expect(page.getByRole("button", { name: "Play", exact: true })).toBeVisible();
  });

  test("snaps a playhead time in a gap to the nearest retained span", async ({ page }) => {
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    await playhead.evaluate((input, value) => {
      input.value = value;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }, String(now - 300));

    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 210, 0);
  });

  test("plays full quality from the clip-link playlist once playback starts", async ({ page }) => {
    const video = page.locator(".timeline-player");
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    await playhead.evaluate((input, value) => {
      input.value = value;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }, String(now - 300));
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 210, 0);

    await page.getByRole("button", { name: "Play", exact: true }).click();
    expect(
      clipLinkRequests.some((url) => url.includes("camera=front") && url.includes("start=")),
    ).toBe(true);
    expect(clipLinkRequests.every((url) => !url.includes("height="))).toBe(true);
    await expect(video).toHaveAttribute(
      "data-playlist-url",
      `/corvette/api/v1/media/front/start/${now - 214}/end/${now - 176}/master.m3u8`,
    );
    await expect(video).toHaveAttribute(
      "poster",
      new RegExp(
        `/corvette/api/v1/media/front/start/${now - 210}/end/${now - 180}/still\\.jpg$`,
      ),
    );
  });

  test("seeks the full-resolution playlist at its own media time", async ({ page }) => {
    const video = page.locator(".timeline-player");
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    // A real `<video>` never loads media under this suite's stubs, so the
    // element reports its own time and records seeks, as the mid-seek test does.
    await video.evaluate((el) => {
      el._time = 0;
      Object.defineProperty(el, "currentTime", {
        configurable: true,
        get: () => el._time,
        set: (value) => {
          el._requestedTime = value;
        },
      });
      Object.defineProperty(el, "readyState", { configurable: true, get: () => 4 });
    });
    await playhead.evaluate((input, value) => {
      input.value = value;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }, String(now - 300));
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 210, 0);

    await page.getByRole("button", { name: "Play", exact: true }).click();
    await expect(video).toHaveAttribute(
      "data-playlist-url",
      `/corvette/api/v1/media/front/start/${now - 214}/end/${now - 176}/master.m3u8`,
    );
    // The playlist's first piece starts one second after the padded window
    // start and carries two-second pieces, so the playhead at `now - 210`
    // sits three seconds into the playlist's own media time -- not the four
    // seconds the padded path's own offset would give.
    await video.dispatchEvent("loadedmetadata");
    await expect
      .poll(() => video.evaluate((el) => el._requestedTime))
      .toBeCloseTo(3, 1);
  });

  test("a late clip-link answer for a span that is no longer selected is dropped", async ({
    page,
  }) => {
    let heldAnswer = null;
    await page.route(/\/(master\.m3u8|init-\d+\.mp4|seg-\d+\.m4s)$/, () => {});
    await page.route("**/corvette/api/v1/clip-link?*", (route) => {
      const params = new URL(route.request().url()).searchParams;
      const start = Number(params.get("start"));
      const end = Number(params.get("end"));
      if (start === now - 510) {
        heldAnswer = route;
        return;
      }
      return route.fulfill({
        json: {
          url: `/corvette/api/v1/media/front/start/${start - 4}/end/${end + 4}/master.m3u8`,
          still: `/corvette/api/v1/media/front/start/${start}/end/${end}/still.jpg`,
        },
      });
    });

    await page.getByRole("button", { name: "Play", exact: true }).click();
    await expect.poll(() => heldAnswer !== null).toBe(true);

    // The scrub re-arms the preview track, so this second Play is what
    // switches the selection to the second span's own full-quality source.
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    await playhead.evaluate((input, value) => {
      input.value = value;
      input.dispatchEvent(new Event("input", { bubbles: true }));
    }, String(now - 210));
    await page.getByRole("button", { name: "Play", exact: true }).click();
    const secondSpanUrl = `/corvette/api/v1/media/front/start/${now - 214}/end/${now - 176}/master.m3u8`;
    await expect(page.locator(".timeline-player")).toHaveAttribute(
      "data-playlist-url",
      secondSpanUrl,
    );

    await heldAnswer.fulfill({
      json: {
        url: `/corvette/api/v1/media/front/start/${now - 514}/end/${now - 476}/master.m3u8`,
        still: `/corvette/api/v1/media/front/start/${now - 510}/end/${now - 480}/still.jpg?height=720`,
      },
    });
    // Each poll round waits first, so the late answer has reached the page
    // and been judged before the element is read.
    await expect
      .poll(
        async () => {
          await new Promise((resolve) => setTimeout(resolve, 200));
          return page.locator(".timeline-player").getAttribute("data-playlist-url");
        },
        { timeout: 3000 },
      )
      .toBe(secondSpanUrl);
    await expect(page.getByRole("alert")).toHaveCount(0);
  });

  test("footage the clip-link route does not serve shows the failure state", async ({ page }) => {
    await page.route("**/corvette/api/v1/clip-link?*", (route) =>
      route.fulfill({ status: 404, json: { code: "no_footage", message: "no footage served" } }),
    );
    await page.getByRole("button", { name: "Play", exact: true }).click();
    await expect(page.getByRole("alert")).toHaveText("The recording is not available.");
    await expect(page.locator(".timeline-player")).not.toHaveAttribute("data-playlist-url", /.*/);
  });

  // Issue #22 item R3: exercises `TimelinePlayer`'s own seek/settle state
  // machine (`pending_seek`/`on:seeked`/`tracks_playback`, `timeline.rs`)
  // directly on the existing, unmodified single-camera player -- nothing
  // else in this suite drives `seeking`/`seeked`/`currentTime` at all.
  test("suppresses playhead progress mid-seek until the video reports it landed, then resumes", async ({
    page,
  }) => {
    const video = page.locator(".timeline-player");
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    const scrubTo = (time) =>
      playhead.evaluate((input, value) => {
        input.value = value;
        input.dispatchEvent(new Event("input", { bubbles: true }));
      }, String(time));

    // A real `<video>` never actually loads media under this suite's mocked,
    // empty-body clip/preview routes, so `readyState`/`seeking`/`currentTime`
    // are stubbed on this one element to drive the state machine directly,
    // the same way this suite already dispatches synthetic `ended` events
    // rather than waiting for real playback.
    await video.evaluate((el) => {
      el._time = 0;
      el._seeking = false;
      Object.defineProperty(el, "currentTime", {
        configurable: true,
        get: () => el._time,
        set: (value) => {
          el._requestedTime = value;
        },
      });
      Object.defineProperty(el, "seeking", {
        configurable: true,
        get: () => el._seeking,
      });
      Object.defineProperty(el, "readyState", {
        configurable: true,
        get: () => 4,
      });
    });

    // Baseline: this player's initial source is the full-hour preview
    // (`start_time = now - 3600`); its initial playhead lands on
    // `now - 510` (the earlier retained clip, confirmed by the "advances
    // through each later activity" test above), an offset of
    // `3600 - 510 = 3090` into that preview. Reporting the video already
    // sitting there settles the player, exactly as a real `loadedmetadata`
    // would when a freshly loaded source already sits close enough.
    await video.evaluate((el) => {
      el._time = 3090;
    });
    await video.dispatchEvent("loadedmetadata");

    // A first scrub, not yet mid-seek: issues a real seek and reports
    // unsettled (the "not already seeking" branch of `timeline.rs`'s own
    // reconciliation, which calls `video.set_current_time` directly).
    await scrubTo(now - 500);
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 500, 0);

    // A second scrub while the (simulated) first seek is still in flight --
    // the one branch that actually populates `pending_seek`, a path nothing
    // in this suite exercised before this test.
    await video.evaluate((el) => {
      el._seeking = true;
    });
    await scrubTo(now - 200);
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 200, 0);

    // Suppressed: a `timeupdate` while unsettled must not move the playhead,
    // even though the video reports a plausible-looking later time.
    await video.evaluate((el) => {
      el._time = 3450;
    });
    await video.dispatchEvent("timeupdate");
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 200, 0);

    // A landing outside `SETTLED_SEEK_TOLERANCE_SECONDS` (0.5s) re-issues
    // the seek instead of accepting it, so playhead progress stays
    // suppressed afterward too.
    await video.evaluate((el) => {
      el._time = 3405;
      el._seeking = false;
    });
    await video.dispatchEvent("seeked");
    await video.evaluate((el) => {
      el._time = 3460;
    });
    await video.dispatchEvent("timeupdate");
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 200, 0);

    // A landing within tolerance accepts it and resumes `timeupdate`-driven
    // progress.
    await video.evaluate((el) => {
      el._time = 3400;
    });
    await video.dispatchEvent("seeked");
    await video.evaluate((el) => {
      el._time = 3415;
    });
    await video.dispatchEvent("timeupdate");
    await expect.poll(() => playhead.inputValue().then(Number)).toBeCloseTo(now - 185, 0);
  });

  // The playhead's own bounds are the window the track is showing, so their
  // span is what zooming changes.
  const visibleSeconds = async (page) => {
    const playhead = page.locator(".timeline-track input");
    return (
      Number(await playhead.getAttribute("max")) - Number(await playhead.getAttribute("min"))
    );
  };

  test("ctrl and the wheel zoom the window, stopping at the whole selection", async ({
    page,
  }) => {
    const wholeSelection = await visibleSeconds(page);
    expect(wholeSelection).toBeCloseTo(3600, 0);

    await page.locator(".timeline-track").hover();
    await page.keyboard.down("Control");
    await page.mouse.wheel(0, -500);
    await page.keyboard.up("Control");
    await expect.poll(() => visibleSeconds(page)).toBeLessThan(wholeSelection / 2);

    await page.keyboard.down("Control");
    await page.mouse.wheel(0, 5000);
    await page.keyboard.up("Control");
    await expect.poll(() => visibleSeconds(page)).toBeCloseTo(wholeSelection, 0);
  });

  test("pinching the track widens the spans inside it", async ({ page }) => {
    const track = page.locator(".timeline-track");
    const motionWidth = () =>
      page
        .locator(".timeline-motion-recording")
        .evaluate((span) => Number.parseFloat(span.style.width));
    const box = await track.boundingBox();
    const acrossTrack = (fraction) => box.x + box.width * fraction;

    // A 30-second span of a one-hour selection, before zooming: under a
    // percent of the track, which is a handful of pixels to aim at.
    const beforePinch = await motionWidth();
    expect(beforePinch).toBeCloseTo((30 / 3600) * 100, 2);

    await track.dispatchEvent("pointerdown", { pointerId: 1, clientX: acrossTrack(0.8) });
    await track.dispatchEvent("pointerdown", { pointerId: 2, clientX: acrossTrack(0.9) });
    await track.dispatchEvent("pointermove", { pointerId: 2, clientX: acrossTrack(0.98) });

    await expect.poll(motionWidth).toBeGreaterThan(beforePinch);
    await expect.poll(() => visibleSeconds(page)).toBeLessThan(3600);
  });

  test("dragging the playhead does not scroll the page", async ({ page }) => {
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    await page.evaluate(() => window.scrollTo(0, document.body.scrollHeight));
    const scrollBeforeDrag = await page.evaluate(() => window.scrollY);
    const sliderBounds = await playhead.boundingBox();
    expect(sliderBounds).not.toBeNull();

    await page.mouse.move(sliderBounds.x + sliderBounds.width * 0.25, sliderBounds.y + 5);
    await page.mouse.down();
    await page.mouse.move(sliderBounds.x + sliderBounds.width * 0.75, sliderBounds.y + 5);
    await page.mouse.up();

    await expect.poll(() => page.evaluate(() => window.scrollY)).toBeCloseTo(scrollBeforeDrag, 0);
  });

  test("tapping two days on a phone selects a calendar range", async ({ page }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    const recordingDayButtons = page
      .getByRole("group", { name: "Event days" })
      .getByRole("button", { disabled: false });

    await recordingDayButtons.nth(0).click();
    await recordingDayButtons.nth(1).click();

    await expect(page.locator(".calendar-grid button[aria-pressed='true']")).toHaveCount(2);
  });

  test("a cleared start time is reported instead of loading a range", async ({ page }) => {
    await page.getByRole("textbox", { name: "From" }).fill("");
    await page
      .getByRole("group", { name: "Event days" })
      .getByRole("button", { disabled: false })
      .nth(0)
      .click();

    await expect(page.getByRole("alert")).toContainText(
      "Enter both times as 24-hour HH:MM before choosing a date.",
    );
  });
});

test("recent events are filtered review activity from the last six hours", async ({ page }) => {
  const alertLookups = [];
  const playlistRequests = [];
  let alertBounds;
  let mergedMotionStillPath;
  const alertReview = (bounds) => ({
    id: 7,
    camera: "front",
    severity: "alert",
    start: bounds.start,
    end: bounds.end,
    labels: ["person"],
    media: {
      clip: {
        url:
          `/corvette/api/v1/media/front/start/${bounds.start}` +
          `/end/${bounds.end}/master.m3u8`,
      },
      snapshot: null,
    },
  });
  const activityAnswer = (params, reviews, motion) => ({
    after: Number(params.get("after")),
    before: Number(params.get("before")),
    motion_bucket_seconds: 30,
    reviews,
    motion,
  });
  await page.route("**/corvette/api/v1/cameras", (route) => route.fulfill({ json: { cameras: [] } }));
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    if (params.get("cameras")) {
      alertLookups.push(route.request().url());
      return route.fulfill({ json: activityAnswer(params, [alertReview(alertBounds)], []) });
    }
    const after = Number(params.get("after"));
    const before = Number(params.get("before"));
    if (params.get("include") === "reviews") {
      expect(before - after).toBeCloseTo(6 * 60 * 60, 0);
      alertBounds = { start: before - 60, end: before - 50 };
      return route.fulfill({ json: activityAnswer(params, [alertReview(alertBounds)], []) });
    }
    mergedMotionStillPath =
      `/corvette/api/v1/media/back/start/${before - 180}/end/${before - 120}/still.jpg?grant=issued-by-the-route`;
    return route.fulfill({
      json: activityAnswer(params, [], [
        { start: before - 180, level: 42, cameras: ["back"] },
        { start: before - 150, level: 21, cameras: ["back"] },
        { start: before - 120, level: 0, cameras: [] },
        { start: before - 60, level: 12, cameras: ["back"] },
      ]),
    });
  });
  await page.route("**/corvette/api/v1/clip-link?*", (route) => {
    const params = new URL(route.request().url()).searchParams;
    const base =
      `/corvette/api/v1/media/${params.get("camera")}/start/${params.get("start")}` +
      `/end/${params.get("end")}`;
    return route.fulfill({
      json: {
        url: `${base}/master.m3u8`,
        // The query is an address only the route could invent, so showing it proves the page used the answer.
        still: `${base}/still.jpg?grant=issued-by-the-route`,
      },
    });
  });
  await page.route("**/corvette/api/v1/media/**", (route) => {
    const requestUrl = route.request().url();
    if (requestUrl.endsWith("/master.m3u8")) {
      playlistRequests.push(requestUrl);
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n",
      });
    }
    return route.fulfill({ status: 404 });
  });

  await page.goto("/");
  const cards = page.locator(".event-card");
  await expect(
    page.getByRole("button", { name: "Alerts and detections", exact: true }),
  ).toHaveAttribute("aria-pressed", "true");
  await expect(cards).toHaveCount(1);
  await page.getByRole("button", { name: "Motion", exact: true }).click();
  await expect(cards).toHaveCount(2);
  await expect(cards).toContainText(["Motion", "Motion"]);
  await expect(cards.nth(1).locator("img")).toHaveAttribute(
    "src",
    mergedMotionStillPath,
  );
  await page.getByRole("button", { name: "Alerts", exact: true }).click();
  await expect(cards).toHaveCount(1);
  await expect(cards).toContainText("person");
  const hlsScriptRequests = [];
  page.on("request", (request) => {
    if (new URL(request.url()).pathname === "/vendor/hls.min.js") {
      hlsScriptRequests.push(request.url());
    }
  });
  await cards.getByRole("button").click();
  await expect(page.getByRole("dialog", { name: "Selected event playback" })).toBeVisible();
  await expect(page.locator(".playback-modal")).toHaveCSS("position", "fixed");
  const alertClipUrl =
    `/corvette/api/v1/media/front/start/${alertBounds.start}` +
    `/end/${alertBounds.end}/master.m3u8`;
  await expect(page.locator(".review-playback video")).toHaveAttribute(
    "data-clip-url",
    alertClipUrl,
  );
  await expect.poll(() =>
    playlistRequests.some((request) => {
      const recorded = new URL(request);
      return `${recorded.pathname}${recorded.search}` === alertClipUrl;
    }),
  ).toBe(true);
  await expect.poll(() => hlsScriptRequests.length).toBe(1);
  const activityUrl = new URL(alertLookups[0]);
  expect(activityUrl.pathname).toBe("/corvette/api/v1/activity");
  expect(activityUrl.searchParams.get("cameras")).toBe("front");
  expect(Number(activityUrl.searchParams.get("after"))).toBe(alertBounds.start);
  expect(Number(activityUrl.searchParams.get("before"))).toBe(alertBounds.end);
  expect(activityUrl.searchParams.get("include")).toBe("reviews");
  await page.keyboard.press("Escape");
  await expect(page.getByRole("dialog", { name: "Selected event playback" })).toHaveCount(0);
  await page.getByRole("button", { name: "Detections", exact: true }).click();
  await expect(
    page.getByRole("heading", { name: "No events in the last 6 hours" }),
  ).toBeVisible();
});

test("recent events open on alerts and detections and motion is one tap away", async ({ page }) => {
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({
      json: {
        cameras: [
          {
            name: "living",
            display_name: "Living",
            order: 10,
            detect_width: 1280,
            detect_height: 720,
            enabled: false,
          },
        ],
      },
    }),
  );
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    const after = Number(params.get("after"));
    const reviews = [
      {
        id: 7,
        camera: "front",
        severity: "alert",
        start: after + 60,
        end: after + 70,
        labels: ["person"],
        media: { clip: null, snapshot: null },
      },
      {
        id: 8,
        camera: "living",
        severity: "detection",
        start: after + 120,
        end: after + 130,
        labels: ["cat"],
        media: { clip: null, snapshot: null },
      },
    ];
    const motion = [{ start: after + 180, level: 25, cameras: ["front"] }];
    const onlyMotion = params.get("include") === "motion";
    return route.fulfill({
      json: {
        after,
        before: Number(params.get("before")),
        motion_bucket_seconds: 30,
        reviews: onlyMotion ? [] : reviews,
        motion: onlyMotion ? motion : [],
      },
    });
  });

  await page.goto("/");
  const cards = page.locator(".event-card");
  const filterButtons = page.locator(".activity-filters button");
  await expect(filterButtons.first()).toHaveText("Alerts and detections");
  await expect(filterButtons.first()).toHaveAttribute("aria-pressed", "true");
  await expect(cards).toHaveCount(2);
  await expect(cards.filter({ hasText: "person" })).toHaveCount(1);
  await expect(cards.filter({ hasText: "cat" })).toHaveCount(1);
  await expect(cards.filter({ hasText: "living" })).toHaveCount(1);
  await expect(cards.filter({ hasText: "Motion" })).toHaveCount(0);
  await page.getByRole("button", { name: "Motion", exact: true }).click();
  await expect(cards).toHaveCount(1);
  await expect(cards.filter({ hasText: "Motion" })).toHaveCount(1);
  await expect(page.getByRole("button", { name: "Motion", exact: true }))
    .toHaveAttribute("aria-pressed", "true");
  await page.getByRole("button", { name: "All", exact: true }).click();
  await expect(cards).toHaveCount(3);
  await page.getByRole("button", { name: "Alerts and detections", exact: true }).click();
  await expect(cards).toHaveCount(2);
});

test("event cards show the issued still, and no picture when the review has none", async ({
  page,
}) => {
  let snapshotUrl = null;
  await page.route("**/corvette/api/v1/cameras", (route) => route.fulfill({ json: { cameras: [] } }));
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    const onlyMotion = params.get("include") === "motion";
    const before = Number(params.get("before"));
    const kept = { start: before - 60, end: before - 50 };
    const snapshot =
      `/corvette/api/v1/media/front/start/${kept.start}/end/${kept.end}/still.jpg?height=360`;
    // The review bar and the motion bar ask separately, and their windows
    // differ by milliseconds; only the review answer carries the still.
    if (!onlyMotion) {
      snapshotUrl = snapshot;
    }
    const review = (id, severity, offset, labels, snap) => ({
      id,
      camera: "front",
      severity,
      start: before - offset,
      end: before - offset + 10,
      labels,
      media: { clip: null, snapshot: snap === null ? null : { url: snap } },
    });
    return route.fulfill({
      json: {
        after: Number(params.get("after")),
        before,
        motion_bucket_seconds: 30,
        reviews: onlyMotion
          ? []
          : [
              review(7, "alert", 60, ["person"], snapshot),
              review(8, "alert", 120, ["car"], null),
              review(9, "detection", 180, [], null),
            ],
        motion: [],
      },
    });
  });

  await page.goto("/");
  const images = page.locator(".event-card img");
  await expect(images).toHaveCount(3);

  await expect(images.nth(0)).toHaveAttribute("src", snapshotUrl);
  // A review whose midpoint has no piece covering it gets no picture: the
  // card keeps the `img` slot with its alt text instead of a dead address.
  expect(await images.nth(1).evaluate((image) => image.getAttribute("src"))).toBeNull();
  expect(await images.nth(2).evaluate((image) => image.getAttribute("src"))).toBeNull();
});

test("a review whose footage expired reports the absence, not a media error", async ({
  page,
}) => {
  let alertLookups = 0;
  await page.route("**/corvette/api/v1/cameras", (route) => route.fulfill({ json: { cameras: [] } }));
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    const after = Number(params.get("after"));
    const before = Number(params.get("before"));
    const lookup = Boolean(params.get("cameras"));
    if (lookup) {
      alertLookups += 1;
    }
    return route.fulfill({
      json: {
        after,
        before,
        motion_bucket_seconds: 30,
        reviews: [
          {
            id: 7,
            camera: "front",
            severity: "alert",
            start: lookup ? after : before - 60,
            end: lookup ? before : before - 50,
            labels: ["person"],
            media: { clip: null, snapshot: null },
          },
        ],
        motion: [],
      },
    });
  });

  await page.goto("/");
  await page.locator(".event-card").getByRole("button").click();
  const playback = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(playback).toBeVisible();
  await expect(playback.getByRole("alert")).toHaveText(
    "There is no recording available for this alert.",
  );
  await expect(playback.getByRole("button", { name: "Retry" })).toBeVisible();
  await expect(playback.locator("video")).toHaveCount(0);
  await playback.getByRole("button", { name: "Retry" }).click();
  await expect.poll(() => alertLookups).toBe(2);
});

test("events route browses a selected day and filters severity", async ({ page }) => {
  const alertLookups = [];
  const playlistRequests = [];
  let alertBounds;
  const activityAnswer = (params, reviews, motion) => ({
    after: Number(params.get("after")),
    before: Number(params.get("before")),
    motion_bucket_seconds: 30,
    reviews,
    motion,
  });
  const alertReview = (bounds) => ({
    id: 7,
    camera: "front",
    severity: "alert",
    start: bounds.start,
    end: bounds.end,
    labels: ["person"],
    media: {
      clip: {
        url:
          `/corvette/api/v1/media/front/start/${bounds.start}` +
          `/end/${bounds.end}/master.m3u8`,
      },
      snapshot: null,
    },
  });
  const catReview = (after) => ({
    id: 8,
    camera: "back",
    severity: "detection",
    start: after + 120,
    end: after + 130,
    labels: ["cat"],
    media: { clip: null, snapshot: null },
  });
  await page.setViewportSize({ width: 390, height: 844 });
  await page.route("**/corvette/api/v1/recordings?*", (route) => {
    if (refuseMalformedRecordingsQuery(route)) {
      return;
    }
    return route.fulfill({ json: { ranges: recentRecordingRanges(20) } });
  });
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    if (refuseMalformedActivityQuery(route)) {
      return;
    }
    const params = new URL(route.request().url()).searchParams;
    if (params.get("cameras")) {
      alertLookups.push(route.request().url());
      return route.fulfill({ json: activityAnswer(params, [alertReview(alertBounds)], []) });
    }
    const after = Number(params.get("after"));
    const before = Number(params.get("before"));
    const buckets = [{ start: after + 180, level: 25, cameras: ["front"] }];
    if (params.get("include") !== "motion") {
      const rangeDuration = before - after;
      if (rangeDuration < 2 * 24 * 60 * 60) {
        expect(rangeDuration).toBeGreaterThanOrEqual(23 * 60 * 60);
        expect(rangeDuration).toBeLessThanOrEqual(25 * 60 * 60);
      }
      alertBounds = { start: after + 60, end: after + 70 };
      const reviews = [alertReview(alertBounds), catReview(after)];
      // The calendar strip asks without `include`, and the route answers both kinds.
      if (params.get("include") === null) {
        return route.fulfill({ json: activityAnswer(params, reviews, buckets) });
      }
      return route.fulfill({ json: activityAnswer(params, reviews, []) });
    }
    return route.fulfill({ json: activityAnswer(params, [], buckets) });
  });
  await page.route("**/corvette/api/v1/clip-link?*", (route) => {
    const params = new URL(route.request().url()).searchParams;
    const base =
      `/corvette/api/v1/media/${params.get("camera")}/start/${params.get("start")}` +
      `/end/${params.get("end")}`;
    return route.fulfill({ json: { url: `${base}/master.m3u8`, still: `${base}/still.jpg` } });
  });
  await page.route("**/corvette/api/v1/media/**", (route) => {
    const requestUrl = route.request().url();
    if (requestUrl.endsWith("/master.m3u8")) {
      playlistRequests.push(requestUrl);
      return route.fulfill({
        contentType: "application/vnd.apple.mpegurl",
        body: "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n",
      });
    }
    return route.fulfill({ status: 404 });
  });

  await page.goto("/events");
  await expect(page.getByRole("heading", { name: "Events", exact: true })).toBeVisible();
  await expect(page.getByRole("link", { name: "Events" })).toHaveAttribute(
    "aria-current",
    "page",
  );
  await expect(page.getByRole("group", { name: "Event days" }).getByRole("button"))
    .toHaveCount(21);
  await expect(
    page.getByRole("group", { name: "Event days" }).getByRole("button", { disabled: true }),
  ).toHaveCount(1);
  await expect(
    page.getByRole("group", { name: "Event days" }).locator(".activity-alert"),
  ).toHaveCount(1);
  const eventDays = page.getByRole("group", { name: "Event days" }).getByRole("button");
  await eventDays.nth(1).click();
  await eventDays.nth(2).click();
  await expect(page.locator(".calendar-grid button[aria-pressed='true']")).toHaveCount(2);
  const cards = page.locator(".event-card");
  await expect(cards).toHaveCount(2);
  await expect(cards.filter({ hasText: "person" })).toHaveCount(1);
  await expect(cards.filter({ hasText: "cat" })).toHaveCount(1);
  await expect(cards.filter({ hasText: "Motion" })).toHaveCount(0);
  await cards.filter({ hasText: "person" }).getByRole("button").click();
  await expect(page.getByRole("dialog", { name: "Selected event playback" })).toBeVisible();
  const alertClipUrl =
    `/corvette/api/v1/media/front/start/${alertBounds.start}` +
    `/end/${alertBounds.end}/master.m3u8`;
  await expect(page.locator(".review-playback video")).toHaveAttribute(
    "data-clip-url",
    alertClipUrl,
  );
  await expect.poll(() =>
    playlistRequests.some((request) => {
      const recorded = new URL(request);
      return `${recorded.pathname}${recorded.search}` === alertClipUrl;
    }),
  ).toBe(true);
  const activityUrl = new URL(alertLookups[0]);
  expect(activityUrl.pathname).toBe("/corvette/api/v1/activity");
  expect(activityUrl.searchParams.get("cameras")).toBe("front");
  expect(Number(activityUrl.searchParams.get("after"))).toBe(alertBounds.start);
  expect(Number(activityUrl.searchParams.get("before"))).toBe(alertBounds.end);
  expect(activityUrl.searchParams.get("include")).toBe("reviews");
  await page.getByRole("button", { name: "Close" }).click();
  await page.getByRole("button", { name: "Detections", exact: true }).click();
  await expect(cards).toHaveCount(1);
  await expect(cards).toContainText("cat");
  await page.getByRole("button", { name: "Motion", exact: true }).click();
  await expect(cards).toHaveCount(1);
  await expect(cards).toContainText("Motion");
});
