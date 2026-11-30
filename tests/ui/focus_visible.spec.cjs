const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");
const { refuseMalformedEventsQuery } = require("./events_query.cjs");
const { refuseMalformedPreviewsQuery } = require("./previews_query.cjs");
const { refuseMalformedRecordingsQuery } = require("./recordings_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

// styles.css harmonizes every element's keyboard focus indicator to this one
// outline (see the pre-existing `.camera-card-link:focus-visible` and its
// siblings). This spec proves each control that did not yet use it -- some
// showed no outline at all, others a mismatched color or width -- now does,
// reached by a real keyboard Tab rather than read off the stylesheet source.
const expectHarmonizedOutline = async (locator) => {
  await expect(locator).toHaveCSS("outline-color", "rgb(105, 209, 186)"); // #69d1ba
  await expect(locator).toHaveCSS("outline-style", "solid");
  await expect(locator).toHaveCSS("outline-width", "2px");
  await expect(locator).toHaveCSS("outline-offset", "-2px");
};

// Presses Tab from `anchor` until `target` is the focused element, asserting
// it lands there within `maxTabs` presses. Focusing `anchor` first (a plain
// DOM `.focus()`, not a click) only sets where Tab starts from; the target
// itself always gains focus through a genuine keyboard Tab key event, which
// is what makes the browser mark it `:focus-visible`.
const tabToFocus = async (page, anchor, target, maxTabs = 1) => {
  await anchor.focus();
  for (let pressed = 0; pressed < maxTabs; pressed += 1) {
    await page.keyboard.press("Tab");
    if (await target.evaluate((element) => element === document.activeElement)) {
      await expect(target).toBeFocused();
      return;
    }
  }
  throw new Error(`Tab did not reach the target within ${maxTabs} press(es)`);
};

// Calendar availability as recorded ranges: one recorded minute at each of
// the last `count` local noons, overlapping its local day.
const recentRecordingRanges = (count) =>
  Array.from({ length: count }, (_, offset) => {
    const noon = new Date();
    noon.setHours(12, 0, 0, 0);
    noon.setDate(noon.getDate() - offset);
    const start = noon.getTime() / 1000;
    return { camera: "front", start, end: start + 60 };
  });

test.describe("site chrome", () => {
  test("primary navigation link shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    await page.goto("/");
    const wordmark = page.getByRole("link", { name: "Corvette home" });
    const firstNavLink = page.getByRole("link", { name: "Live" });

    await tabToFocus(page, wordmark, firstNavLink);
    await expectHarmonizedOutline(firstNavLink);
  });
});

test.describe("recent-activity filters", () => {
  test("activity filter button shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    await page.goto("/");
    const lastNavLink = page.getByRole("link", { name: "Monitor" });
    const alertsAndDetectionsFilter = page.getByRole("button", {
      name: "Alerts and detections",
      exact: true,
    });

    await tabToFocus(page, lastNavLink, alertsAndDetectionsFilter);
    await expectHarmonizedOutline(alertsAndDetectionsFilter);
  });

  test("compact event list's show-more toggle shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    await page.setViewportSize({ width: 390, height: 844 });
    await page.route("**/corvette/api/v1/cameras", (route) =>
      route.fulfill({ json: { cameras: [] } }),
    );
    await page.route("**/corvette/api/v1/activity?*", (route) => {
      if (refuseMalformedActivityQuery(route)) {
        return;
      }
      const params = new URL(route.request().url()).searchParams;
      const before = Number(params.get("before"));
      const reviews = Array.from({ length: 5 }, (_, index) => ({
        id: index + 1,
        camera: "front",
        severity: "alert",
        start: before - (index + 1) * 60,
        end: before - (index + 1) * 60 + 10,
        labels: ["person"],
        media: { clip: null, snapshot: null },
      }));
      // The list and the motion buckets arrive as two `include` requests.
      const onlyMotion = params.get("include") === "motion";
      return route.fulfill({
        json: {
          after: Number(params.get("after")),
          before,
          motion_bucket_seconds: 30,
          reviews: onlyMotion ? [] : reviews,
          motion: onlyMotion
            ? [{ start: before - 90, level: 25, cameras: ["front"] }]
            : [],
        },
      });
    });

    await page.goto("/");
    const lastVisibleEventCard = page.locator(".event-card-link:visible").last();
    const showMoreToggle = page.locator(".event-toggle");
    await expect(showMoreToggle).toBeVisible();

    await tabToFocus(page, lastVisibleEventCard, showMoreToggle);
    await expectHarmonizedOutline(showMoreToggle);
  });
});

test.describe("recording browser controls", () => {
  test.beforeEach(async ({ page }) => {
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
      return route.fulfill({ json: { ranges: recentRecordingRanges(21) } });
    });

    await page.goto("/recordings");
    // The calendar's day buttons render disabled until `recording_days`
    // resolves; waiting for the first one to enable avoids a race between
    // that fetch and the Tab presses below.
    await expect(page.locator(".calendar-grid button").first()).toBeEnabled();
  });

  test("recording preset button shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    const lastNavLink = page.getByRole("link", { name: "Monitor" });
    const todayPreset = page.getByRole("button", { name: "Today", exact: true });

    await tabToFocus(page, lastNavLink, todayPreset);
    await expectHarmonizedOutline(todayPreset);
  });

  test("recording calendar's camera select shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    const lastPreset = page.getByRole("button", { name: "Last 7 days", exact: true });
    const cameraSelect = page.locator(".recording-calendar select");

    await tabToFocus(page, lastPreset, cameraSelect);
    await expectHarmonizedOutline(cameraSelect);
  });

  test("recording time input shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    const cameraSelect = page.locator(".recording-calendar select");
    const fromInput = page.getByLabel("From", { exact: true });

    await tabToFocus(page, cameraSelect, fromInput);
    await expectHarmonizedOutline(fromInput);
  });

  test("calendar day button shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    const toInput = page.getByLabel("To", { exact: true });
    const firstDay = page.locator(".calendar-grid button").first();

    // A time input's hour/minute/period segments are each their own Tab
    // stop before Tab leaves the control, so reaching the next element
    // takes more than one press.
    await tabToFocus(page, toInput, firstDay, 5);
    await expectHarmonizedOutline(firstDay);
  });
});

test.describe("recording timeline", () => {
  // One camera with a retained motion span and two reviews (one an
  // instantaneous point, one a range), mirroring the fixture the timeline's
  // own rendering tests already use.
  let now;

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
      const include = params.get("include");
      const reviews =
        include === "reviews"
          ? [
              {
                id: 1, camera: "front", severity: "detection",
                start: now - 1800, end: now - 1800,
                labels: [], media: { clip: null, snapshot: null },
              },
              {
                id: 2, camera: "front", severity: "alert",
                start: now - 200, end: now - 190,
                labels: [], media: { clip: null, snapshot: null },
              },
            ]
          : [];
      const motion =
        include === "motion"
          ? [{ start: now - 510, level: 5, cameras: ["front"] }]
          : [];
      return route.fulfill({
        json: {
          after: Number(params.get("after")),
          before: Number(params.get("before")),
          motion_bucket_seconds: 30,
          reviews,
          motion,
        },
      });
    });
    await page.route("**/corvette/api/v1/recordings?*", (route) => {
      if (refuseMalformedRecordingsQuery(route)) {
        return;
      }
      const { pathname, searchParams } = new URL(route.request().url());
      const ranges = searchParams.get("camera")
        ? [{ camera: "front", start: now - 510, end: now - 480 }]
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
    await page.route("**/corvette/api/v1/clip-link?*", (route) => {
      if (refuseMalformedClipLinkQuery(route)) {
        return;
      }
      const params = new URL(route.request().url()).searchParams;
      const start = Number(params.get("start"));
      const end = Number(params.get("end"));
      return route.fulfill({
        json: {
          url: `/corvette/api/v1/media/front/start/${start - 4}/end/${end + 4}/master.m3u8`,
          still: `/corvette/api/v1/media/front/start/${start}/end/${end}/still.jpg?height=${params.get("height")}`,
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

    await page.goto("/recordings");
    await expect(page.locator(".calendar-grid button").first()).toBeEnabled();
    // Recordings default to the all-cameras view (issue #22, D-5); select the
    // single camera these tests target so "Last hour" lands on the
    // single-camera RecordingTimeline rather than AllCamerasPlayback.
    await page.getByRole("combobox", { name: "Camera" }).selectOption("front");
    await page.getByRole("button", { name: "Last hour" }).click();
    await expect(page.getByRole("region", { name: "Recording timeline" })).toBeVisible();
  });

  test("timeline availability span shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    const lastDay = page.locator(".calendar-grid button").last();
    const firstAvailability = page.locator(".timeline-availability").first();

    await tabToFocus(page, lastDay, firstAvailability);
    await expectHarmonizedOutline(firstAvailability);
  });

  test("timeline activity span shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    const detectionPoint = page.locator(
      ".timeline-activity.activity-detection.timeline-point",
    );
    const alertSpan = page.locator(".timeline-activity.activity-alert");

    await tabToFocus(page, detectionPoint, alertSpan);
    await expectHarmonizedOutline(alertSpan);
  });

  test("timeline player control button shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
    const playhead = page.getByRole("slider", { name: "Recording playhead" });
    const playButton = page.locator(".timeline-player-controls button");

    await tabToFocus(page, playhead, playButton);
    await expectHarmonizedOutline(playButton);
  });
});

test.describe("sign-in form", () => {
  test("sign-in submit shows the harmonized outline on keyboard focus", async ({ page }) => {
    await page.route("**/corvette/api/v1/auth/session", (route) =>
      route.fulfill({ status: 401, json: { code: "unauthorized", message: "no identity" } }),
    );
    await page.route("**/corvette/api/v1/auth/setup", (route) =>
      route.fulfill({ status: 410, json: { code: "gone", message: "users exist" } }),
    );
    await page.goto("/");

    const username = page.getByLabel("Username", { exact: true });
    const password = page.getByLabel("Password", { exact: true });
    const submit = page.getByRole("button", { name: "Sign in" });

    await tabToFocus(page, password, submit);
    await expectHarmonizedOutline(submit);
    await tabToFocus(page, username, password);
    await expectHarmonizedOutline(password);
  });
});

test.describe("selected-event playback", () => {
  test("recording playback's close button shows the harmonized outline on keyboard focus", async ({
    page,
  }) => {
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
    const review = {
      id: 7,
      camera: "front",
      severity: "alert",
      start: 1_700_000_000,
      end: 1_700_000_010,
      labels: ["person"],
      media: {
        clip: {
          url:
            "/corvette/api/v1/media/front/start/1699999996/end/1700000014/master.m3u8",
        },
        snapshot: {
          url:
            "/corvette/api/v1/media/front/start/1700000000/end/1700000010/still.jpg?height=360",
        },
      },
    };
    await page.route("**/corvette/api/v1/events?*", (route) => {
      if (refuseMalformedEventsQuery(route)) {
        return;
      }
      return route.fulfill({ json: { reviews: [review] } });
    });
    await page.route("**/corvette/api/v1/events/7", (route) =>
      route.fulfill({
        json: {
          ...review,
          events: [
            { label: "person", box: [0.1, 0.2, 0.3, 0.4], zones: ["front"], first_motion: 1_700_000_000 },
          ],
        },
      }),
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
          reviews: [],
          motion: [],
        },
      });
    });
    await page.route("**/corvette/api/v1/recordings?*", (route) => {
      if (refuseMalformedRecordingsQuery(route)) {
        return;
      }
      return route.fulfill({ json: { ranges: recentRecordingRanges(21) } });
    });

    await page.goto("/recordings?event=7");
    await expect(page.locator(".calendar-grid button").first()).toBeEnabled();
    await expect(page.getByRole("heading", { name: "person on front" })).toBeVisible();
    await expect(page.locator("video.recording-player")).toHaveAttribute(
      "poster",
      review.media.snapshot.url,
    );
    const lastDay = page.locator(".calendar-grid button").last();
    const closeButton = page.getByRole("button", { name: "Close", exact: true });

    await tabToFocus(page, lastDay, closeButton);
    await expectHarmonizedOutline(closeButton);
  });
});
