const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The app asks the session route who the browser is before showing anything.
// These specs drive the sign-in form: landing on it, resuming the intended
// view after it, and the swap when a mid-session call comes back unauthorized.

const CAMERAS = {
  cameras: [
    { name: "front", display_name: "Front", order: 0, detect_width: 640, detect_height: 360 },
  ],
};

const stubData = async (page) => {
  await page.route("**/corvette/api/v1/cameras", (route) => route.fulfill({ json: CAMERAS }));
  await page.route("**/corvette/api/v1/cameras/status", (route) =>
    route.fulfill({ json: { cameras: [] } }),
  );
  await page.route("**/corvette/api/v1/activity?*", (route) => {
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
  await page.route("**/corvette/api/v1/events?*", (route) =>
    route.fulfill({ json: { reviews: [] } }),
  );
  await page.route("**/corvette/api/v1/recordings?*", (route) =>
    route.fulfill({ json: { ranges: [] } }),
  );
};

const stubSignedIn = async (page, { user = "cvan", role = "admin", status = 200 } = {}) => {
  await stubData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    status === 200
      ? route.fulfill({ json: { user, role } })
      : route.fulfill({ status }),
  );
};

const stubUnauthenticated = async (page) => {
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ status: 401, json: { code: "unauthorized", message: "no identity" } }),
  );
  await page.route("**/corvette/api/v1/auth/setup", (route) =>
    route.fulfill({ status: 410, json: { code: "gone", message: "users exist" } }),
  );
};

test("login_unauthenticated_lands_on_form", async ({ page }) => {
  await stubUnauthenticated(page);
  await page.goto("/events");

  await expect(page.getByLabel("Username", { exact: true })).toBeVisible();
  await expect(page.getByLabel("Password", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Sign in" })).toBeVisible();
  await expect(page).toHaveURL("/events");
  await expect(page.locator(".camera-grid")).toHaveCount(0);
});

test("login_resumes_kept_view", async ({ page }) => {
  await stubUnauthenticated(page);
  await stubData(page);
  await page.route("**/corvette/api/v1/auth/login", (route) =>
    route.fulfill({ json: { user: "cvan", role: "admin" } }),
  );
  await page.goto("/?keep=1");

  await expect(page.getByLabel("Username", { exact: true })).toBeVisible();
  await expect(page).toHaveURL("/?keep=1");

  await page.getByLabel("Username", { exact: true }).fill("cvan");
  await page.getByLabel("Password", { exact: true }).fill("correct horse battery");
  await page.getByRole("button", { name: "Sign in" }).click();

  await expect(page.locator(".camera-grid")).toBeVisible();
  await expect(page.getByLabel("Username", { exact: true })).toHaveCount(0);
  await expect(page).toHaveURL("/?keep=1");
});

test("login_wrong_password_one_generic_line", async ({ page }) => {
  await stubUnauthenticated(page);
  await page.route("**/corvette/api/v1/auth/login", (route) =>
    route.fulfill({ status: 401, json: { code: "unauthorized", message: "no" } }),
  );
  await page.goto("/");

  await page.getByLabel("Username", { exact: true }).fill("cvan");
  await page.getByLabel("Password", { exact: true }).fill("wrong password");
  await page.getByRole("button", { name: "Sign in" }).click();

  await expect(page.getByRole("alert")).toHaveText("Wrong username or password");
  await expect(page.locator(".auth-error")).toHaveCount(1);
  await expect(page.getByLabel("Password", { exact: true })).toHaveValue("");
});

test("login_rate_limited_message", async ({ page }) => {
  await stubUnauthenticated(page);
  await page.route("**/corvette/api/v1/auth/login", (route) =>
    route.fulfill({ status: 429, json: { code: "too_many_requests", message: "slow down" } }),
  );
  await page.goto("/");

  await page.getByLabel("Username", { exact: true }).fill("cvan");
  await page.getByLabel("Password", { exact: true }).fill("correct horse battery");
  await page.getByRole("button", { name: "Sign in" }).click();

  await expect(page.getByRole("alert")).toHaveText("Too many attempts, wait a minute");
  await expect(page.getByLabel("Password", { exact: true })).toHaveValue("");
});

test("logout_returns_to_form", async ({ page }) => {
  await stubSignedIn(page);
  await page.route("**/corvette/api/v1/auth/logout", (route) =>
    route.fulfill({
      status: 204,
      headers: { "set-cookie": "corvette_session=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax" },
    }),
  );
  await page.goto("/");

  await expect(page.locator(".camera-grid")).toBeVisible();
  await page.getByRole("button", { name: "Log out" }).click();

  await expect(page.getByLabel("Username", { exact: true })).toBeVisible();
  await expect(page.locator(".camera-grid")).toHaveCount(0);
});

test("midsession_401_swaps_app_once_and_resumes", async ({ page }) => {
  let authorized = true;
  await stubData(page);
  await page.route("**/corvette/api/v1/recordings?*", (route) =>
    authorized
      ? route.fulfill({ json: { ranges: [] } })
      : route.fulfill({ status: 401, json: { code: "unauthorized", message: "expired" } }),
  );
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ json: { user: "cvan", role: "admin" } }),
  );
  await page.route("**/corvette/api/v1/auth/login", (route) => {
    authorized = true;
    return route.fulfill({ json: { user: "cvan", role: "admin" } });
  });
  await page.goto("/");
  await expect(page.locator(".camera-grid")).toBeVisible();

  authorized = false;
  await page.getByRole("link", { name: "Recordings" }).click();

  await expect(page.getByLabel("Username", { exact: true })).toHaveCount(1);
  await expect(page.locator(".camera-grid")).toHaveCount(0);
  await expect(page.getByLabel("Password", { exact: true })).toHaveCount(1);

  authorized = true;
  await page.getByLabel("Password", { exact: true }).fill("correct horse battery");
  await page.getByRole("button", { name: "Sign in" }).click();

  await expect(page).toHaveURL("/recordings");
  await expect(page.getByLabel("Username", { exact: true })).toHaveCount(0);
});

test("headers_mode_session_200_never_shows_form", async ({ page }) => {
  await stubSignedIn(page, { user: "front-user", role: "viewer" });
  await page.goto("/");

  await expect(page.locator(".camera-grid")).toBeVisible();
  await expect(page.getByRole("heading", { name: "Sign in" })).toHaveCount(0);
  await expect(page.getByLabel("Username", { exact: true })).toHaveCount(0);
});

test("headers_mode_session_404_never_shows_form", async ({ page }) => {
  await stubSignedIn(page, { status: 404 });
  await page.goto("/");

  await expect(page.locator(".camera-grid")).toBeVisible();
  await expect(page.getByLabel("Username", { exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Log out" })).toHaveCount(0);
});

test("no_credential_in_storage_or_url", async ({ page }) => {
  let attempts = 0;
  await stubUnauthenticated(page);
  await stubData(page);
  await page.route("**/corvette/api/v1/auth/login", (route) => {
    attempts += 1;
    if (attempts === 1) {
      return route.fulfill({ status: 401, json: { code: "unauthorized", message: "no" } });
    }
    return route.fulfill({
      json: { user: "cvan", role: "admin" },
      headers: {
        "set-cookie": "corvette_session=tok3nOpaqueValue; Path=/; HttpOnly; SameSite=Lax",
      },
    });
  });
  await page.goto("/");

  const secretSweep = async () => {
    const dump = await page.evaluate(() => ({
      local: JSON.stringify(localStorage),
      session: JSON.stringify(sessionStorage),
      url: window.location.href,
      cookie: document.cookie,
    }));
    for (const value of Object.values(dump)) {
      expect(value).not.toMatch(/hunter2-secret|tok3nOpaqueValue/);
    }
  };

  await page.getByLabel("Username", { exact: true }).fill("cvan");
  await page.getByLabel("Password", { exact: true }).fill("hunter2-secret");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.getByRole("alert")).toHaveText("Wrong username or password");
  await secretSweep();

  await page.getByLabel("Password", { exact: true }).fill("hunter2-secret");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.locator(".camera-grid")).toBeVisible();
  await secretSweep();
});
