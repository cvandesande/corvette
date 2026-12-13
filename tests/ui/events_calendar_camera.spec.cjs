const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The merged /events day strip dims days from the selected camera's own
// recorded-availability answer, so the strip must re-check when the camera
// select changes: front has footage today, back has none anywhere.
const dayStart = Math.floor(new Date(new Date().setHours(0, 0, 0, 0)).getTime() / 1000);

const todayLabel = new Date().toLocaleDateString("en-IE");

const dayButton = (page) =>
  page.locator(`.calendar-grid button[aria-label^="${todayLabel}, "]`);

test("the events calendar dims per camera when the camera select changes", async ({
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
          {
            name: "back",
            display_name: "Back",
            order: 1,
            detect_width: 1920,
            detect_height: 1080,
          },
        ],
      },
    }),
  );
  await page.route("**/corvette/api/v1/recordings?*", (route) => {
    const camera = new URL(route.request().url()).searchParams.get("cameras");
    if (camera === "back") {
      return route.fulfill({ json: { ranges: [] } });
    }
    return route.fulfill({
      json: { ranges: [{ camera: camera ?? "front", start: dayStart, end: dayStart + 3600 }] },
    });
  });
  await page.route("**/corvette/api/v1/events?*", (route) =>
    route.fulfill({ json: { reviews: [] } }),
  );
  await page.route("**/corvette/api/v1/activity?*", (route) =>
    route.fulfill({
      json: { reviews: [], motion: [], motion_bucket_seconds: 30 },
    }),
  );

  await page.goto("/events");

  const day = dayButton(page);
  await expect(day).toHaveAttribute("aria-label", `${todayLabel}, recordings available`);
  await expect(day).toBeEnabled();

  await page.getByLabel("Camera").selectOption("back");
  await expect(day).toHaveAttribute("aria-label", `${todayLabel}, no recordings`);
  await expect(day).toBeDisabled();

  await page.getByLabel("Camera").selectOption("front");
  await expect(day).toHaveAttribute("aria-label", `${todayLabel}, recordings available`);
  await expect(day).toBeEnabled();
});
