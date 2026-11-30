const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// A store with no user swaps the sign-in form for the create-first-account
// form; the first `GET /corvette/api/v1/auth/setup` answer decides which.

const CAMERAS = {
  cameras: [
    { name: "front", display_name: "Front", order: 0, detect_width: 640, detect_height: 360 },
  ],
};

const stubUnauthenticated = async (page) => {
  await page.route("**/corvette/api/v1/cameras", (route) => route.fulfill({ json: CAMERAS }));
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ status: 401, json: { code: "unauthorized", message: "no identity" } }),
  );
};

test("first_run_creates_account_and_lands_signed_in", async ({ page }) => {
  await stubUnauthenticated(page);
  await page.route("**/corvette/api/v1/auth/setup", (route) =>
    route.request().method() === "GET"
      ? route.fulfill({ json: { first_run: true } })
      : route.fulfill({ status: 201, json: { user: "cvan", role: "admin" } }),
  );
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "Create the first account" })).toBeVisible();
  await expect(page.getByText("Use at least 12 characters.")).toBeVisible();

  await page.getByLabel("Username", { exact: true }).fill("cvan");
  await page.getByLabel("Password", { exact: true }).fill("short");
  await expect(page.getByRole("button", { name: "Create account" })).toBeDisabled();
  await page.getByLabel("Password", { exact: true }).fill("correct horse battery");
  await page.getByRole("button", { name: "Create account" }).click();

  await expect(page.locator(".camera-grid")).toBeVisible();
  await expect(page.getByRole("heading", { name: "Create the first account" })).toHaveCount(0);
});

test("first_run_gone_falls_back_to_login", async ({ page }) => {
  await stubUnauthenticated(page);
  await page.route("**/corvette/api/v1/auth/setup", (route) =>
    route.fulfill({ status: 410, json: { code: "gone", message: "users exist" } }),
  );
  await page.goto("/");

  await expect(page.getByRole("heading", { name: "Sign in" })).toBeVisible();
  await expect(page.getByText("Use at least 12 characters.")).toHaveCount(0);
});
