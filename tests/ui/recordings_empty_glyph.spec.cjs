const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The shared browser's no-range status draws the glyph the hosting page gives
// it: /recordings keeps its recording glyph, as it had before the pages shared
// these parts.
test("the recordings empty state shows the recording glyph", async ({ page }) => {
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({ json: { cameras: [] } }),
  );
  await page.route("**/corvette/api/v1/events?*", (route) =>
    route.fulfill({ json: { reviews: [] } }),
  );
  await page.route("**/corvette/api/v1/activity?*", (route) =>
    route.fulfill({
      json: { reviews: [], motion: [], motion_bucket_seconds: 30 },
    }),
  );
  await page.route("**/corvette/api/v1/recordings?*", (route) =>
    route.fulfill({ json: { ranges: [] } }),
  );

  await page.goto("/recordings");

  const empty = page.getByRole("status").filter({
    has: page.getByRole("heading", { name: "Choose a time range" }),
  });
  await expect(empty).toBeVisible();
  await expect(empty.locator(".recording-glyph")).toHaveCount(1);
  await expect(empty.locator(".event-glyph")).toHaveCount(0);
});
