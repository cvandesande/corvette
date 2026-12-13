const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The states where the reading is not there. A host source
// the machine does not provide reads "Not available on this host" with no
// meter, and a fetch failure keeps the last readings on screen, dimmed, with
// the retry line naming the last good update.

const makeReply = (sources) => ({
  now: {
    model: "yolov9t-640",
    sample: {
      worker_load_tenths: 384,
      request_mean_us: 12000,
      request_max_us: 30000,
      frames_dropped: 0,
      containers: [
        { name: "nvr", memory_mib: 240, memory_limit_mib: 2048 },
      ],
      cameras: [],
    },
  },
  series: {
    interval_seconds: 10,
    worker_load_tenths: [384],
    request_mean_us: [12000],
    request_max_us: [30000],
    frames_dropped: [0],
    containers: [{ name: "nvr", memory_mib: [240] }],
  },
  sources,
});

test("a missing host source reads unavailable and draws no meter", async ({ page }) => {
  const reply = makeReply({ worker_load: true, request_times: true, nvr_cpu: false, nvr_memory: true });
  await page.route("**/corvette/api/v1/performance", (route) => route.fulfill({ json: reply }));
  await page.goto("/performance");
  await expect(page.getByText("Detector load", { exact: true })).toBeVisible();
  const cpuRow = page.locator(".metrics-host-row", { hasText: "Container CPU" });
  await expect(cpuRow).toContainText("Not available on this host");
  await expect(cpuRow.locator(".metrics-meter")).toHaveCount(0);
  await expect(cpuRow.locator(".metrics-spark")).toHaveCount(0);
});

test("a host without the card reads its GPU rows unavailable, never zero", async ({ page }) => {
  const reply = makeReply({
    worker_load: true,
    request_times: true,
    nvr_memory: true,
    gpu_load: false,
    gpu_memory: false,
  });
  await page.route("**/corvette/api/v1/performance", (route) => route.fulfill({ json: reply }));
  await page.goto("/performance");
  for (const label of ["GPU load", "GPU memory"]) {
    const row = page.locator(".metrics-host-row", { hasText: label });
    await expect(row).toContainText("Not available on this host");
    await expect(row.locator(".metrics-meter")).toHaveCount(0);
    await expect(row.locator(".metrics-spark")).toHaveCount(0);
  }
});

test("a fetch failure dims the last readings and names the last update", async ({ page }) => {
  let hits = 0;
  await page.route("**/corvette/api/v1/performance", (route) => {
    hits += 1;
    if (hits === 1) {
      return route.fulfill({ json: makeReply({ worker_load: true, request_times: true, nvr_memory: true }) });
    }
    return route.fulfill({ status: 500, body: "down" });
  });
  await page.goto("/performance");
  await expect(page.locator(".metrics-hero")).toHaveText("38 %");
  await page.waitForTimeout(11000);
  await expect(page.locator(".metrics-retry")).toContainText("Last updated");
  await expect(page.locator(".metrics-retry")).toContainText("Retrying.");
  await expect(page.locator(".metrics-content.metrics-dimmed")).toBeVisible();
  await expect(page.locator(".metrics-hero")).toHaveText("38 %");
});

test("a failure before the first reply says no readings yet", async ({ page }) => {
  await page.route("**/corvette/api/v1/performance", (route) =>
    route.fulfill({ status: 500, body: "down" }),
  );
  await page.goto("/performance");
  await expect(page.locator(".metrics-retry")).toContainText("No readings yet. Retrying.");
});
