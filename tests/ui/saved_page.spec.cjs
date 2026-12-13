const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The saved videos page at /recordings: the list, the cost and warning lines from
// the reply's usage, Play on the stitched route, part downloads, the delete dialog,
// the title and note edit, and the admin-only Delete.

const ENTRY = {
  id: 7,
  camera: "front",
  start: 1765000000,
  end: 1765003600,
  duration: 3600,
  bytes: 7500000000,
  parts: 2,
  event: 12,
  title: "Garage door",
  note: "Delivery van",
  saved_by: "cvan",
  saved_at: 1765004000,
};

const BELOW_WARN_USAGE = {
  saved_bytes: 1500000000,
  volume_bytes: 10000000000,
  max_percent: 30,
  warn_percent: 20,
};

const AT_WARN_USAGE = {
  saved_bytes: 2500000000,
  volume_bytes: 10000000000,
  max_percent: 30,
  warn_percent: 20,
};

async function stubSignedIn(page, role) {
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ json: { user: "cvan", role } }),
  );
}

// A small stateful stub: the list mutates when a delete or an edit lands, so the
// page's own refetch shows the result the way the server would.
async function stubSavedApi(page, { videos = [ENTRY], usage = BELOW_WARN_USAGE } = {}) {
  const calls = { puts: [], deletes: 0 };
  const list = [...videos];
  await page.route("**/corvette/api/v1/saved", (route) => {
    if (route.request().method() !== "GET") {
      return route.fulfill({ status: 405 });
    }
    return route.fulfill({ json: { videos: list, usage } });
  });
  await page.route("**/corvette/api/v1/saved/7", (route) => {
    const request = route.request();
    if (request.method() === "DELETE") {
      calls.deletes += 1;
      list.length = 0;
      return route.fulfill({ status: 204 });
    }
    const body = JSON.parse(request.postData() ?? "{}");
    calls.puts.push(body);
    const updated = { ...list[0], ...body };
    list.splice(0, list.length, updated);
    return route.fulfill({ status: 200, json: updated });
  });
  return calls;
}

test("the list shows the entry with its facts, chip and note", async ({ page }) => {
  await stubSignedIn(page, "admin");
  await stubSavedApi(page);
  await page.goto("/recordings");
  await expect(page.getByRole("heading", { name: "Saved videos", exact: true })).toBeVisible();
  const row = page.locator(".saved-row");
  await expect(row.getByRole("heading", { name: "Garage door" })).toBeVisible();
  await expect(row.getByText("front")).toBeVisible();
  await expect(row.getByText("1 h 00 min")).toBeVisible();
  await expect(row.getByText("7.5 GB")).toBeVisible();
  await expect(row.getByText("cvan")).toBeVisible();
  await expect(row.getByText("from event 12")).toBeVisible();
  await expect(row.getByText("Delivery van")).toBeVisible();
});

test("the empty list offers the way to save", async ({ page }) => {
  await stubSignedIn(page, "admin");
  await stubSavedApi(page, { videos: [] });
  await page.goto("/recordings");
  await expect(
    page.getByText("Nothing saved yet. Open a video and choose Save."),
  ).toBeVisible();
});

test("a failed list fetch is one line and a retry", async ({ page }) => {
  await stubSignedIn(page, "admin");
  await page.route("**/corvette/api/v1/saved", (route) =>
    route.fulfill({ status: 503, json: { code: "recording_unavailable", message: "no" } }),
  );
  await page.goto("/recordings");
  await expect(page.getByText("Saved videos are unavailable", { exact: false })).toBeVisible();
  await expect(page.getByRole("button", { name: "Retry" })).toBeVisible();
});

test("the delete dialog names the video and the row goes after confirming", async ({ page }) => {
  await stubSignedIn(page, "admin");
  const calls = await stubSavedApi(page);
  await page.goto("/recordings");
  await page.getByRole("button", { name: "Delete Garage door" }).click();
  const dialog = page.getByRole("dialog", { name: "Delete saved video" });
  await expect(dialog.getByText("Delete Garage door? It is gone for good.")).toBeVisible();
  await dialog.getByRole("button", { name: "Confirm delete Garage door" }).click();
  await expect(page.locator(".saved-row")).toHaveCount(0);
  expect(calls.deletes).toBe(1);
});

test("the player points at the stitched video route and the parts keep their offers", async ({ page }) => {
  await stubSignedIn(page, "admin");
  await stubSavedApi(page);
  await page.goto("/recordings");
  const row = page.locator(".saved-row");
  const offers = row.getByRole("group", { name: "Download the recording" });
  await expect(offers.getByRole("link", { name: "Download video" })).toHaveAttribute(
    "href",
    "/corvette/api/v1/saved/7/download.mp4",
  );
  await expect(offers.getByRole("link", { name: "Download part 2" })).toHaveAttribute(
    "href",
    "/corvette/api/v1/saved/7/part-2.download.mp4",
  );
  await expect(
    offers.getByText("The recording changed camera settings partway, so it comes in parts."),
  ).toBeVisible();
  await row.getByRole("button", { name: "Play" }).click();
  await expect(row.locator("video")).toHaveAttribute(
    "src",
    "/corvette/api/v1/saved/7/video.mp4",
  );
});

test("the nav Recordings opens the saved page", async ({ page }) => {
  await stubSignedIn(page, "admin");
  await stubSavedApi(page);
  await page.goto("/");
  await page.getByRole("link", { name: "Recordings" }).click();
  await expect(page).toHaveURL(/\/recordings$/);
  await expect(page.getByRole("heading", { name: "Saved videos", exact: true })).toBeVisible();
});

test("the cost line reads the usage and stays quiet below the warning level", async ({ page }) => {
  await stubSignedIn(page, "admin");
  await stubSavedApi(page, { usage: BELOW_WARN_USAGE });
  await page.goto("/recordings");
  await expect(
    page.getByText("Saved videos use 1.5 GB, 15 % of the recording disk."),
  ).toBeVisible();
  await expect(page.getByText("saved share of the recording disk is filling")).toHaveCount(0);
});

test("the warning line shows at the warn level", async ({ page }) => {
  await stubSignedIn(page, "admin");
  await stubSavedApi(page, { usage: AT_WARN_USAGE });
  await page.goto("/recordings");
  await expect(
    page.getByText(
      "The saved share of the recording disk is filling; an admin needs to delete some.",
    ),
  ).toBeVisible();
});

test("Delete is hidden from a signed-in non-admin", async ({ page }) => {
  await stubSignedIn(page, "viewer");
  await stubSavedApi(page);
  await page.goto("/recordings");
  await expect(page.locator(".saved-row")).toHaveCount(1);
  await expect(page.getByRole("button", { name: /^Delete / })).toHaveCount(0);
});

test("editing the title and note sends a PUT", async ({ page }) => {
  await stubSignedIn(page, "admin");
  const calls = await stubSavedApi(page);
  await page.goto("/recordings");
  const row = page.locator(".saved-row");
  await row.getByRole("button", { name: "Edit" }).click();
  await row.locator('input[name="title"]').fill("Gate held open");
  await row.locator('textarea[name="note"]').fill("Blue van, 15:12");
  await row.getByRole("button", { name: "Save changes" }).click();
  await expect
    .poll(() => calls.puts.length)
    .toBe(1);
  expect(calls.puts[0]).toEqual({ title: "Gate held open", note: "Blue van, 15:12" });
  await expect(row.getByRole("heading", { name: "Gate held open" })).toBeVisible();
});
