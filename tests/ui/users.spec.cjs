const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The admin user screens: list, add, delete with a confirmation step, own
// password change, log out everywhere; and the JSON content type every
// state-changing auth call carries.

const stubChromeData = async (page) => {
  await page.route("**/corvette/api/v1/cameras", (route) =>
    route.fulfill({
      json: {
        cameras: [
          { name: "front", display_name: "Front", order: 0, detect_width: 640, detect_height: 360 },
        ],
      },
    }),
  );
  await page.route("**/corvette/api/v1/cameras/status", (route) =>
    route.fulfill({ json: { cameras: [] } }),
  );
};

const stubUserRoutes = async (page) => {
  const writes = [];
  let users = [
    { user: "cvan", role: "admin" },
    { user: "yard", role: "viewer" },
  ];
  await page.route("**/corvette/api/v1/auth/users**", (route) => {
    const request = route.request();
    const path = new URL(request.url()).pathname;
    const method = request.method();
    if (method !== "GET") {
      writes.push({ method, path, contentType: request.headers()["content-type"] || "" });
    }
    if (path.endsWith("/sessions")) {
      return route.fulfill({ status: 204 });
    }
    if (path.endsWith("/password")) {
      return route.fulfill({ json: { user: "cvan", role: "admin" } });
    }
    if (method === "POST") {
      const body = JSON.parse(request.postData());
      users = [...users, { user: body.username, role: body.role }];
      return route.fulfill({ status: 201, json: { user: body.username, role: body.role } });
    }
    if (method === "DELETE") {
      const name = path.split("/").pop();
      users = users.filter((row) => row.user !== name);
      return route.fulfill({ status: 204 });
    }
    return route.fulfill({ json: users });
  });
  return writes;
};

test("users_screen_admin_only", async ({ page }) => {
  await stubChromeData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ json: { user: "cvan", role: "admin" } }),
  );
  await stubUserRoutes(page);
  await page.goto("/");

  await expect(page.getByRole("link", { name: "Users" })).toBeVisible();
  await page.goto("/users");
  await expect(page.locator(".user-name", { hasText: "cvan" })).toBeVisible();
  await expect(page.locator(".user-name", { hasText: "yard" })).toBeVisible();
});

test("users_screen_hidden_for_non_admin_roles", async ({ page }) => {
  await stubChromeData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ json: { user: "yard", role: "viewer" } }),
  );
  await page.goto("/");

  await expect(page.getByRole("link", { name: "Users" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Log out" })).toBeVisible();
});

test("users_screen_hidden_behind_a_front", async ({ page }) => {
  await stubChromeData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) => route.fulfill({ status: 404 }));
  await page.goto("/");

  await expect(page.locator(".camera-grid")).toBeVisible();
  await expect(page.getByRole("link", { name: "Users" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Log out" })).toHaveCount(0);
});

test("add_user_and_delete_with_confirmation", async ({ page }) => {
  await stubChromeData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ json: { user: "cvan", role: "admin" } }),
  );
  await stubUserRoutes(page);
  await page.goto("/users");
  await expect(page.locator(".user-name", { hasText: "yard" })).toBeVisible();

  await page.getByLabel("New user name", { exact: true }).fill("gate");
  await page.getByLabel("Password", { exact: true }).fill("gate horse battery");
  await page.getByRole("combobox", { name: "Role" }).selectOption("viewer");
  await page.getByRole("button", { name: "Add user" }).click();

  await expect(page.locator(".user-name", { hasText: "gate" })).toBeVisible();
  await expect(page.getByText("Added gate.")).toBeVisible();

  await page.getByRole("button", { name: "Delete gate" }).click();
  await expect(page.getByRole("button", { name: "Confirm delete gate" })).toBeVisible();
  await expect(page.locator(".user-name", { hasText: "gate" })).toBeVisible();

  await page.getByRole("button", { name: "Confirm delete gate" }).click();
  await expect(page.locator(".user-name", { hasText: "gate" })).toHaveCount(0);
});

test("own_password_change_keeps_signed_in", async ({ page }) => {
  await stubChromeData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ json: { user: "cvan", role: "admin" } }),
  );
  await stubUserRoutes(page);
  await page.goto("/users");
  await page.evaluate(() => {
    window.__noReload = 1;
  });

  await page.getByLabel("Current password", { exact: true }).fill("old horse battery");
  await page.getByLabel("New password", { exact: true }).fill("new horse battery");
  await page.getByRole("button", { name: "Change password" }).click();

  await expect(page.getByText("Password changed; this device stays signed in.")).toBeVisible();
  expect(await page.evaluate(() => window.__noReload)).toBe(1);
  await expect(page.getByRole("heading", { name: "Users" })).toBeVisible();
  await expect(page.getByLabel("Username", { exact: true })).toHaveCount(0);
});

test("logout_everywhere_button_sends_json_delete", async ({ page }) => {
  await stubChromeData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    route.fulfill({ json: { user: "cvan", role: "admin" } }),
  );
  const writes = await stubUserRoutes(page);
  await page.goto("/users");

  await page.getByRole("button", { name: "Log out everywhere" }).click();
  await expect(page.getByText("Other devices are signed out.")).toBeVisible();

  const deleteCall = writes.find((call) => call.method === "DELETE" && call.path.endsWith("/sessions"));
  expect(deleteCall).toBeDefined();
  expect(deleteCall.contentType).toBe("application/json");
});

test("writes_send_json_content_type", async ({ page }) => {
  let authorized = false;
  await stubChromeData(page);
  await page.route("**/corvette/api/v1/auth/session", (route) =>
    authorized
      ? route.fulfill({ json: { user: "cvan", role: "admin" } })
      : route.fulfill({ status: 401, json: { code: "unauthorized", message: "no identity" } }),
  );
  await page.route("**/corvette/api/v1/auth/setup", (route) =>
    route.fulfill({ status: 410, json: { code: "gone", message: "users exist" } }),
  );
  await page.route("**/corvette/api/v1/auth/login", (route) => {
    authorized = true;
    return route.fulfill({ json: { user: "cvan", role: "admin" } });
  });
  await page.route("**/corvette/api/v1/auth/logout", (route) => route.fulfill({ status: 204 }));
  const writes = await stubUserRoutes(page);
  const loginWrites = [];
  page.on("request", (request) => {
    const url = request.url();
    if (request.method() !== "GET" && url.includes("/corvette/api/v1/auth/")) {
      loginWrites.push({
        method: request.method(),
        path: new URL(url).pathname,
        contentType: request.headers()["content-type"] || "",
      });
    }
  });

  await page.goto("/");
  await page.getByLabel("Username", { exact: true }).fill("cvan");
  await page.getByLabel("Password", { exact: true }).fill("correct horse battery");
  await page.getByRole("button", { name: "Sign in" }).click();
  await expect(page.locator(".camera-grid")).toBeVisible();

  await page.goto("/users");
  await page.getByLabel("New user name", { exact: true }).fill("gate");
  await page.getByLabel("Password", { exact: true }).fill("gate horse battery");
  await page.getByRole("button", { name: "Add user" }).click();
  await expect(page.getByText("Added gate.")).toBeVisible();
  await page.getByLabel("Current password", { exact: true }).fill("old horse battery");
  await page.getByLabel("New password", { exact: true }).fill("new horse battery");
  await page.getByRole("button", { name: "Change password" }).click();
  await page.getByRole("button", { name: "Log out everywhere" }).click();
  await page.getByRole("button", { name: "Log out", exact: true }).click();
  await expect(page.getByLabel("Username", { exact: true })).toBeVisible();

  const all = [...writes, ...loginWrites.filter((call) => !writes.includes(call))];
  const expected = [
    ["POST", "/corvette/api/v1/auth/login"],
    ["POST", "/corvette/api/v1/auth/users"],
    ["PUT", "/corvette/api/v1/auth/users/cvan/password"],
    ["DELETE", "/corvette/api/v1/auth/users/cvan/sessions"],
    ["POST", "/corvette/api/v1/auth/logout"],
  ];
  for (const [method, path] of expected) {
    const call = all.find((entry) => entry.method === method && entry.path === path);
    expect(call, `${method} ${path} was sent`).toBeDefined();
    expect(call.contentType, `${method} ${path} content type`).toBe("application/json");
  }
});
