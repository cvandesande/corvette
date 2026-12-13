const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The table view. The "Show as table" switch is a real
// button with aria-pressed; while it is on, every plotted number is text in a
// table with one row per sample time, newest first, and the charts are gone.

const REPLY = {
  now: {
    model: "yolov9t-640",
    sample: {
      worker_load_tenths: 500,
      request_mean_us: 12000,
      request_max_us: 30000,
      frames_dropped: 2,
      containers: [{ name: "nvr", cpu_usec: 12000000, memory_mib: 240, cpu_limit_cores: 2, memory_limit_mib: 2048 }],
      cameras: [],
    },
  },
  series: {
    interval_seconds: 10,
    worker_load_tenths: [300, 320, 360, 400, 450, 500],
    request_mean_us: [11000, 11200, 11500, 11600, 11800, 12000],
    request_max_us: [28000, 28500, 29000, 29200, 29500, 30000],
    frames_dropped: [0, 0, 0, 0, 0, 2],
    gpu_load_percent: [28, 30, null, 32, 35, 36, 38],
    gpu_memory_mib: [140, 141, null, 141, 142, 142, 142],
    containers: [
      { name: "nvr", cpu_usec: [12000000, 12050000, 12100000, 12000000, 11900000, 12000000], memory_mib: [240, 240, 241, 241, 242, 240] },
      { name: "worker", cpu_usec: [900000, 1000000, 1000000, 1100000, 1200000, 1200000], memory_mib: [80, 80, 81, 81, 82, 82] },
    ],
  },
  sources: { worker_load: true, request_times: true, nvr_cpu: true, nvr_memory: true },
};

test("the table switch replaces the charts with every plotted number as text", async ({ page }) => {
  await page.route("**/corvette/api/v1/performance", (route) => route.fulfill({ json: REPLY }));
  await page.goto("/performance");
  const toggle = page.getByRole("button", { name: "Show as table" });
  await expect(toggle).toHaveAttribute("aria-pressed", "false");
  await expect(page.locator(".metrics-layout")).toBeVisible();
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-pressed", "true");
  await expect(page.locator(".metrics-layout")).toHaveCount(0);
  const headers = page.locator(".metrics-table thead th");
  await expect(headers).toHaveCount(10);
  await expect(headers.nth(1)).toHaveText("Detector load");
  await expect(headers.nth(2)).toHaveText("Mean request");
  await expect(headers.nth(3)).toHaveText("Slowest request");
  await expect(headers.nth(7)).toHaveText("worker CPU, cores");
  await expect(headers.nth(8)).toHaveText("GPU load, %");
  await expect(headers.nth(9)).toHaveText("GPU memory, MiB");
  await expect(page.getByRole("columnheader", { name: "worker memory, MiB" })).toHaveCount(0);
  const rows = page.locator(".metrics-table tbody tr");
  await expect(rows).toHaveCount(7);
  const newest = rows.nth(0).locator("td");
  await expect(newest.nth(0)).toHaveText("now");
  await expect(newest.nth(1)).toHaveText("-");
  await expect(newest.nth(8)).toHaveText("38 %");
  await expect(newest.nth(9)).toHaveText("142");
  const second = rows.nth(1).locator("td");
  await expect(second).toHaveCount(10);
  await expect(second.nth(1)).toHaveText("50.0 %");
  await expect(second.nth(2)).toHaveText("12 ms");
  await expect(second.nth(3)).toHaveText("30 ms");
  await expect(second.nth(4)).toHaveText("2");
  await expect(second.nth(5)).toHaveText("1.2");
  await expect(second.nth(6)).toHaveText("240");
  await expect(second.nth(7)).toHaveText("0.1");
  await expect(second.nth(8)).toHaveText("36 %");
  await expect(second.nth(9)).toHaveText("142");
  const nullSample = rows.nth(4).locator("td");
  await expect(nullSample.nth(8)).toHaveText("-");
  await expect(nullSample.nth(9)).toHaveText("-");
  await expect(rows.nth(6).locator("td").nth(0)).toHaveText("1 minute ago");
});

test("the switch off brings the charts back", async ({ page }) => {
  await page.route("**/corvette/api/v1/performance", (route) => route.fulfill({ json: REPLY }));
  await page.goto("/performance");
  const toggle = page.getByRole("button", { name: "Show as table" });
  await toggle.click();
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-pressed", "false");
  await expect(page.locator(".metrics-layout")).toBeVisible();
});
