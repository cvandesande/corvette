const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);
const { refuseMalformedActivityQuery } = require("./activity_query.cjs");
const { refuseMalformedEventsQuery } = require("./events_query.cjs");
const { refuseMalformedPreviewsQuery } = require("./previews_query.cjs");
const { refuseMalformedRecordingsQuery } = require("./recordings_query.cjs");
const { refuseMalformedClipLinkQuery } = require("./clip_link_query.cjs");

// The recordings page offers Corvette's stitched download only after a head-only probe of the download route answers 200 application/mp4; a next-start header chains further parts, every other answer shows no control and no error text.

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

async function stubRecordingsPage(page, download) {
  const probeRequests = [];
  const probeMethods = [];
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
    const url = route.request().url();
    const path = new URL(url).pathname;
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
    probeRequests.push(url);
    probeMethods.push(route.request().method());
    return download(route, url, probeRequests.length);
  });
  return { probeRequests, probeMethods };
}

async function selectFrontAndLoadLastTenMinutes(page) {
  await page.goto("/recordings");
  await page.selectOption("select", "front");
  await page.getByRole("button", { name: "Last 10 minutes" }).click();
}

const offerGroup = (page) => page.getByRole("group", { name: "Download the recording" });

const offerLinks = (page) => offerGroup(page).getByRole("link");

const mp4Answer = (route, headers = {}) =>
  route.fulfill({
    contentType: "application/mp4",
    headers: { "Cache-Control": "no-store", ...headers },
    body: Buffer.alloc(8),
  });

const startOf = (url) => url.split("/start/")[1].split("/end/")[0];

test("an mp4 head offers one download control with the probe's own address", async ({ page }) => {
  const stubbed = await stubRecordingsPage(page, (route) =>
    route.fulfill({ contentType: "application/mp4", body: Buffer.alloc(8) }),
  );
  await selectFrontAndLoadLastTenMinutes(page);
  const control = page.getByRole("link", { name: "Download video" });
  await expect(control).toBeVisible();
  await expect(offerLinks(page)).toHaveCount(1);
  await expect(control).toHaveAttribute("download", "");
  await expect.poll(() => stubbed.probeRequests.length).toBe(1);
  await expect(control).toHaveAttribute(
    "href",
    new URL(stubbed.probeRequests[0]).pathname,
  );
  expect(new URL(stubbed.probeRequests[0]).pathname).toMatch(
    /^\/corvette\/api\/v1\/media\/front\/start\/\d+\/end\/\d+\/download\.mp4$/,
  );
});

test("a next-start header chains a second part with its own start and the same end", async ({ page }) => {
  const stubbed = await stubRecordingsPage(page, (route, url) => {
    if (url.includes("/start/1008.500/")) {
      return route.fulfill({ contentType: "application/mp4", body: Buffer.alloc(8) });
    }
    return route.fulfill({
      contentType: "application/mp4",
      headers: { "X-Corvette-Next-Start": "1008.500" },
      body: Buffer.alloc(8),
    });
  });
  await selectFrontAndLoadLastTenMinutes(page);
  await expect(offerLinks(page)).toHaveCount(2);
  await expect(page.getByRole("link", { name: "Download video" })).toBeVisible();
  const second = page.getByRole("link", { name: "Download part 2" });
  await expect(second).toBeVisible();
  const secondHref = await second.getAttribute("href");
  expect(secondHref).toMatch(
    /^\/corvette\/api\/v1\/media\/front\/start\/1008\.500\/end\/\d+\/download\.mp4$/,
  );
  const firstHref = await page
    .getByRole("link", { name: "Download video" })
    .getAttribute("href");
  const endOf = (href) => href.split("/end/")[1].split("/download.mp4")[0];
  expect(endOf(secondHref)).toBe(endOf(firstHref));
  await expect(
    page.getByText("The recording changed camera settings partway, so it comes in parts."),
  ).toBeVisible();
  expect(stubbed.probeMethods).toEqual(["GET", "GET"]);
});

test("a four-oh-four head offers nothing and says nothing", async ({ page }) => {
  await stubRecordingsPage(page, (route) => route.fulfill({ status: 404 }));
  await selectFrontAndLoadLastTenMinutes(page);
  await expect(offerGroup(page)).toHaveCount(0);
  await expect(page.getByText(/download/i)).toHaveCount(0);
});

test("a two-hundred html head offers nothing and says nothing", async ({ page }) => {
  await stubRecordingsPage(page, (route) =>
    route.fulfill({ contentType: "text/html", body: "<!doctype html><html><body>index</body></html>" }),
  );
  await selectFrontAndLoadLastTenMinutes(page);
  await expect(offerGroup(page)).toHaveCount(0);
  await expect(page.getByText(/download/i)).toHaveCount(0);
});

test("a stale answer from a slow first probe never shows after the selection moved on", async ({ page }) => {
  let held = null;
  const stubbed = await stubRecordingsPage(page, (route) => {
    if (held === null) {
      held = route;
      return;
    }
    return route.fulfill({ contentType: "application/mp4", body: Buffer.alloc(8) });
  });
  await selectFrontAndLoadLastTenMinutes(page);
  await expect.poll(() => stubbed.probeRequests.length).toBe(1);
  const stalePathname = new URL(stubbed.probeRequests[0]).pathname;
  await page.getByRole("button", { name: "Last hour" }).click();
  await held.fulfill({
    contentType: "application/mp4",
    headers: { "X-Corvette-Next-Start": "9.000" },
    body: Buffer.alloc(8),
  });
  await expect(offerLinks(page)).toHaveCount(1);
  await expect
    .poll(async () => (await offerLinks(page).first().getAttribute("href")) ?? "")
    .toContain("/start/");
  const hrefs = await offerLinks(page).evaluateAll((links) =>
    links.map((link) => link.getAttribute("href")),
  );
  expect(hrefs).not.toContain(stalePathname);
  expect(hrefs[0]).not.toBe(stalePathname);
});

test("one head-only GET is sent per offered part", async ({ page }) => {
  const stubbed = await stubRecordingsPage(page, (route, url) => {
    if (url.includes("/start/1008.500/")) {
      return route.fulfill({ contentType: "application/mp4", body: Buffer.alloc(8) });
    }
    return route.fulfill({
      contentType: "application/mp4",
      headers: { "X-Corvette-Next-Start": "1008.500" },
      body: Buffer.alloc(8),
    });
  });
  await selectFrontAndLoadLastTenMinutes(page);
  await expect(offerLinks(page)).toHaveCount(2);
  await expect.poll(() => stubbed.probeRequests.length).toBe(2);
  expect(stubbed.probeMethods).toEqual(["GET", "GET"]);
  expect(new Set(stubbed.probeRequests).size).toBe(2);
});

test("a next-start chain stops at eight offered parts", async ({ page }) => {
  const stubbed = await stubRecordingsPage(page, (route, url) =>
    mp4Answer(route, {
      "X-Corvette-Next-Start": (Number(startOf(url)) + 1).toFixed(3),
    }),
  );
  await selectFrontAndLoadLastTenMinutes(page);
  await expect(offerLinks(page)).toHaveCount(8);
  await expect.poll(() => new Set(stubbed.probeRequests).size).toBe(8);
  expect(stubbed.probeRequests.length).toBe(8);
  await expect(page.getByRole("link", { name: "Download part 8" })).toBeVisible();
});
