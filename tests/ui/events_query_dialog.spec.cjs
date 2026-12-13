const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The web link an alert carries points at /events?event=<id>; the page must open
// that review's dialog by itself, the way clicking its card does.
const review = {
  id: 7,
  camera: "front",
  severity: "alert",
  start: 1_700_000_000,
  end: 1_700_000_010,
  labels: ["person"],
  media: {
    clip: {
      url: "/corvette/api/v1/media/front/start/1699999996/end/1700000014/master.m3u8",
    },
    snapshot: {
      url: "/corvette/api/v1/media/front/start/1700000000/end/1700000010/still.jpg?height=360",
    },
  },
};

const playlist =
  "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\nsegment.ts\n#EXT-X-ENDLIST\n";

test("an event query opens that review's dialog without a click", async ({ page }) => {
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
  await page.route("**/corvette/api/v1/events?*", (route) =>
    route.fulfill({ json: { reviews: [review] } }),
  );
  await page.route("**/corvette/api/v1/events/7", (route) => route.fulfill({ json: review }));
  await page.route("**/corvette/api/v1/activity?*", (route) => {
    const params = new URL(route.request().url()).searchParams;
    return route.fulfill({
      json: {
        after: Number(params.get("after")),
        before: Number(params.get("before")),
        motion_bucket_seconds: 30,
        reviews: [review],
        motion: [],
      },
    });
  });
  await page.route("**/corvette/api/v1/recordings?*", (route) =>
    route.fulfill({ json: { ranges: [] } }),
  );
  await page.route("**/corvette/api/v1/media/**", (route) =>
    route.fulfill({ contentType: "application/vnd.apple.mpegurl", body: playlist }),
  );

  await page.goto("/events?event=7");

  const dialog = page.getByRole("dialog", { name: "Selected event playback" });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByRole("heading", { name: "person", exact: true })).toBeVisible();
  await expect(dialog.locator("video.recording-player")).toHaveCount(1);

  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await expect(dialog).toHaveCount(0);
});
