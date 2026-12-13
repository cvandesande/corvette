const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedPreviewsQuery } = require("./previews_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

// Issue #4 item A9's own Verify step: the UI's camera list comes from
// Corvette's `/corvette/api/v1/cameras` route -- the order and errors it
// answers with, with no request to Frigate's old camera source.
const mockCameraList = (page, cameras) => {
  return Promise.all([
    page.route("**/corvette/api/v1/cameras", (route) => route.fulfill({ json: { cameras } })),
    page.route("**/corvette/api/v1/events?*", (route) => route.fulfill({ json: { reviews: [] } })),
    page.route("**/corvette/api/v1/activity?*", (route) => {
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
    }),
    page.route("**/corvette/api/v1/recordings?*", (route) =>
      route.fulfill({ json: { ranges: [] } }),
    ),
    page.route("**/corvette/api/v1/previews?*", (route) => {
      if (refuseMalformedPreviewsQuery(route)) {
        return;
      }
      return route.fulfill({ json: { previews: [] } });
    }),
    page.route("**/corvette/api/v1/clip-link?*", (route) => {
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
    }),
    page.route("**/corvette/api/v1/media/**", (route) => {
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
    }),
  ]);
};

const FRONT_CAMERA = {
  name: "front",
  display_name: "Front",
  order: 0,
  detect_width: 1920,
  detect_height: 1080,
};

test("the dashboard shows cameras in the order the camera list route returns them", async ({
  page,
}) => {
  // Neither ordering a UI could infer on its own matches the shown order:
  // names sort to alpha/mid/zeta, display names to Alpha/Mike/Zulu cam.
  await mockCameraList(page, [
    { name: "zeta", display_name: "Zulu cam", order: 30, detect_width: 1920, detect_height: 1080 },
    { name: "alpha", display_name: "Mike cam", order: 10, detect_width: 1280, detect_height: 720 },
    { name: "mid", display_name: "Alpha cam", order: 20, detect_width: 1280, detect_height: 720 },
  ]);

  await page.goto("/");

  await expect(page.locator(".camera-card")).toHaveCount(3);
  await expect(page.locator(".camera-card h2")).toHaveText(["Zulu cam", "Mike cam", "Alpha cam"]);
});

test("no page asks Frigate's /api/config for its camera list", async ({ page }) => {
  const requestPaths = [];
  page.on("request", (request) => requestPaths.push(new URL(request.url()).pathname));
  await mockCameraList(page, [FRONT_CAMERA]);

  // The WASM app issues its camera fetch shortly after `load`, so each page
  // is awaited up to that request; otherwise a navigation would cancel the
  // previous page mid-boot and the assertion below would judge nothing.
  for (const path of ["/", "/recordings", "/monitor"]) {
    const firstRequest = path === "/recordings" ? "**/corvette/api/v1/saved" : "**/corvette/api/v1/cameras";
    const pageRequested = page.waitForRequest(firstRequest, { timeout: 10_000 });
    await page.goto(path);
    await pageRequested;
  }

  expect(requestPaths, `pages requested: ${requestPaths.join(", ")}`).not.toContain("/api/config");
});

test("the dashboard reports unavailable cameras when the camera route answers 503", async ({
  page,
}) => {
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({
      status: 503,
      json: {
        code: "config_unavailable",
        message: "Frigate's configuration could not be read.",
      },
    }),
  );

  await page.goto("/");

  // Scoped to the live section: the events section shows its own status while
  // its (mocked-away) requests settle.
  await expect(page.locator("#live").getByRole("status")).toContainText("Cameras unavailable");
});
