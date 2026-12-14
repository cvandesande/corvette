const { expect, test } = require(process.env.PLAYWRIGHT_TEST_PATH);

// The performance page reachable from the main page's System
// section, reading a mocked `GET /corvette/api/v1/performance` reply: the
// verdict hero with its request-time figure, the detector load history line
// with its threshold labels and keyboard crosshair, camera rows in route order
// with the off camera in place, and the empty state after a restart.

const makeReply = (overrides = {}) => ({
  now: {
    model: "yolov9t-640",
    device: "AMD Radeon RX 560 Series",
    sample: {
      worker_load_tenths: 384,
      request_mean_us: 12000,
      request_max_us: 30000,
      frames_dropped: 0,
      heap_in_use_mib: 1800,
      heap_free_mib: 260,
      gpu: { load_percent: 38, memory_mib: 142, memory_limit_mib: 4096 },
      containers: [
        { name: "nvr", cpu_usec: 12000000, memory_mib: 240, cpu_limit_cores: 2, memory_limit_mib: 2048 },
        { name: "worker", cpu_usec: 3800000, memory_mib: 512, cpu_limit_cores: 4, memory_limit_mib: 2048 },
      ],
      cameras: [
        { name: "front", display_name: "Front", state: "live", load_tenths: 250, frames_in_per_s: 5.0, frames_done_per_s: 4.8, frames_dropped: 0 },
        { name: "living", state: "off" },
        { name: "back", state: "live", load_tenths: 100, frames_in_per_s: 10.0, frames_done_per_s: 10.0, frames_dropped: 0 },
      ],
    },
  },
  series: {
    interval_seconds: 10,
    worker_load_tenths: [300, 320, null, 360, 384],
    request_mean_us: [11000, 11500, null, 11800, 12000],
    request_max_us: [28000, 29000, null, 29500, 52000],
    frames_dropped: [0, 0, 0, 0, 0],
    heap_in_use_mib: [1790, 1795, null, 1800, 1800],
    heap_free_mib: [250, 250, null, 260, 260],
    gpu_load_percent: [30, 32, null, 36, 38],
    gpu_memory_mib: [140, 141, null, 142, 142],
    containers: [
      { name: "nvr", cpu_usec: [12000000, 12100000, 11900000, 12050000, 12000000], memory_mib: [240, 241, 241, 242, 240] },
      { name: "worker", cpu_usec: [3000000, 3100000, 3050000, 3000000, 3800000], memory_mib: [500, 501, 501, 502, 512] },
    ],
  },
  sources: { worker_load: true, request_times: true, nvr_cpu: true, nvr_memory: true, nvr_heap: true, worker_cpu: true, worker_memory: true, gpu_load: true, gpu_memory: true },
  ...overrides,
});

const stubPerformance = (page, reply) =>
  page.route("**/corvette/api/v1/performance", (route) => route.fulfill({ json: reply }));

const CAMERA_LIST = {
  cameras: [
    { name: "front", display_name: "Front", order: 10, detect_width: 1920, detect_height: 1080 },
  ],
};

test("the System section links to the performance page", async ({ page }) => {
  await page.route("**/corvette/api/v1/cameras", (route) => route.fulfill({ json: CAMERA_LIST }));
  await stubPerformance(page, makeReply());
  await page.goto("/");
  const link = page.locator("#system a[href='/performance']");
  await expect(link).toBeVisible();
  await link.click();
  await expect(page).toHaveURL(/\/performance$/);
  await expect(page.getByRole("heading", { name: "Detection performance" })).toBeVisible();
  await expect(page.getByRole("navigation", { name: "Primary navigation" }).getByText("Performance")).toHaveAttribute("aria-current", "page");
});

test("the verdict hero, status word and sentence follow the reply", async ({ page }) => {
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  await expect(page.getByText("Detector load", { exact: true })).toBeVisible();
  await expect(page.locator(".metrics-hero")).toHaveText("38 %");
  await expect(page.locator(".metrics-status-word")).toHaveText("Keeps up");
  await expect(page.locator(".metrics-sentence").first()).toHaveText("yolov9t-640 is busy 38 % of the time");
});

test("the detector line names the device and the model once each", async ({ page }) => {
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  await expect(page.getByText("AMD Radeon RX 560 Series")).toHaveCount(1);
  await expect(page.getByText("yolov9t-640")).toHaveCount(1);
});

test("the load history card shows its title, its line and both threshold labels", async ({ page }) => {
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  await expect(page.getByText("Detector load, last 30 minutes")).toBeVisible();
  await expect(page.locator(".metrics-line").first()).toBeAttached();
  await expect(page.locator(".metrics-ref").first()).toBeAttached();
  await expect(page.locator(".metrics-ref-label")).toHaveText(["tight", "falls behind"]);
});

test("thirty samples plot only the right of the thirty-minute axis", async ({ page }) => {
  const base = makeReply();
  await stubPerformance(page, makeReply({
    series: {
      ...base.series,
      worker_load_tenths: Array.from({ length: 30 }, (_, i) => 200 + 4 * i),
    },
  }));
  await page.goto("/performance");
  const d = await page.locator(".metrics-line").first().getAttribute("d");
  const firstX = Number(/^M ([\d.]+)/.exec(d)[1]);
  expect(firstX).toBeGreaterThan(500);
});

test("the request-time figure gives typical and slowest from the series", async ({ page }) => {
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  await expect(page.locator(".metrics-request-line")).toHaveText(
    "Request time: typical 12 ms, slowest 52 ms, last 30 minutes",
  );
});

test("the chart takes focus and the arrows move the crosshair tooltip", async ({ page }) => {
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  await page.locator(".metrics-chart").press("ArrowRight");
  await expect(page.locator(".metrics-tooltip")).toContainText("%");
  await page.locator(".metrics-chart").press("Escape");
  await expect(page.locator(".metrics-tooltip")).toHaveCount(0);
});

test("camera rows keep configuration order with the off camera in place", async ({ page }) => {
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  const rows = page.locator(".metrics-camera-row");
  await expect(rows).toHaveCount(3);
  await expect(rows.nth(1)).toContainText("living");
  await expect(rows.nth(1)).toContainText("Off by choice");
  await expect(rows.nth(0)).toContainText("in 5.0 / done 4.8 per second");
  await expect(rows.nth(0).locator(".metrics-meter")).toBeVisible();
  await expect(rows.nth(1).locator(".metrics-meter")).toHaveCount(0);
});

test("host rows name the container, the heap and the whole card", async ({ page }) => {
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  await expect(page.locator(".metrics-host-label")).toHaveText([
    "Container CPU",
    "Worker CPU",
    "Container memory",
    "Heap in use",
    "Heap freed, still held",
    "GPU load",
    "GPU memory",
  ]);
  await expect(page.locator(".metrics-host-row", { hasText: "Container CPU" })).toContainText("1.2 cores of 2");
  const workerRow = page.locator(".metrics-host-row", { hasText: "Worker CPU" });
  await expect(workerRow).toContainText("part of the container's CPU");
  await expect(workerRow).toContainText("0.4 cores");
  await expect(workerRow).not.toContainText("no limit set");
  await expect(page.locator(".metrics-host-row", { hasText: "Heap in use" })).toContainText("1800 MiB");
  await expect(page.locator(".metrics-host-row", { hasText: "Heap freed, still held" })).toContainText("260 MiB");
  await expect(page.locator(".metrics-host-row", { hasText: "GPU load" })).toContainText("38 %");
  await expect(page.locator(".metrics-host-row", { hasText: "GPU memory" })).toContainText("142 of 4096 MiB");
  await expect(page.locator(".metrics-host-note")).toHaveText([
    "part of the container's CPU",
    "memory the program is using",
    "freed memory the allocator has not returned to the system",
    "whole card, including video work",
    "whole card, including video work",
  ]);
});

const heapRowsPlacedBelowContainerMemory = async (page) => {
  const card = await page.locator(".metrics-host").boundingBox();
  const memory = await page.locator(".metrics-host-row", { hasText: "Container memory" }).boundingBox();
  for (const label of ["Heap in use", "Heap freed, still held"]) {
    const row = page.locator(".metrics-host-row", { hasText: label });
    await expect(row).toBeVisible();
    const box = await row.boundingBox();
    expect(box.y).toBeGreaterThan(memory.y + memory.height);
    expect(box.x).toBeGreaterThanOrEqual(card.x);
    expect(box.x + box.width).toBeLessThanOrEqual(card.x + card.width);
  }
};

for (const size of [
  { width: 1280, height: 800 },
  { width: 390, height: 800 },
]) {
  test(`heap rows sit below Container memory inside the Host card at ${size.width}x${size.height}`, async ({ page }) => {
    await page.setViewportSize(size);
    await stubPerformance(page, makeReply());
    await page.goto("/performance");
    await expect(page.locator(".metrics-host-label")).toHaveCount(7);
    await heapRowsPlacedBelowContainerMemory(page);
    const shots = process.env.HEAP_SHOTS_DIR;
    if (shots) {
      await page.locator(".metrics-host").screenshot({ path: `${shots}/host-${size.width}.png` });
    }
  });
}

test("a reply without the heap source shows neither heap row", async ({ page }) => {
  const base = makeReply();
  await stubPerformance(page, makeReply({
    sources: { ...base.sources, nvr_heap: false },
  }));
  await page.goto("/performance");
  await expect(page.getByText("Heap in use", { exact: true })).toHaveCount(0);
  await expect(page.getByText("Heap freed, still held", { exact: true })).toHaveCount(0);
  await expect(page.locator(".metrics-host-label")).toHaveCount(5);
});

test("a phone host row stacks the sparkline below its own meter row", async ({ page }) => {
  await page.setViewportSize({ width: 390, height: 844 });
  await stubPerformance(page, makeReply());
  await page.goto("/performance");
  const row = page.locator(".metrics-host-row", { hasText: "Container CPU" });
  await expect(row.locator(".metrics-spark")).toBeVisible();
  const meter = await row.locator(".metrics-meter").boundingBox();
  const spark = await row.locator(".metrics-spark").boundingBox();
  const separated =
    meter !== null && spark !== null &&
    (spark.y >= meter.y + meter.height || meter.y >= spark.y + spark.height);
  expect(separated).toBe(true);
});

test("visibility changes while visible keep one poll chain", async ({ page }) => {
  // Playwright fake timer ids start at 1e12, beyond the app's i32 timer slot,
  // so a clear is only observable against real timers.
  let hits = 0;
  await page.route("**/corvette/api/v1/performance", (route) => {
    hits += 1;
    return route.fulfill({ json: makeReply() });
  });
  await page.goto("/performance");
  await expect(page.locator(".metrics-hero")).toHaveText("38 %");
  // Each dispatch waits for the previous poll to schedule its next tick.
  await page.waitForTimeout(300);
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await expect.poll(() => hits).toBe(2);
  await page.waitForTimeout(300);
  await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
  await expect.poll(() => hits).toBe(3);
  await page.waitForTimeout(12_000);
  await expect.poll(() => hits).toBe(4);
});

test("a fresh restart reads as collecting with an empty chart note", async ({ page }) => {
  await stubPerformance(page, { now: {}, series: { interval_seconds: 10 }, sources: {} });
  await page.goto("/performance");
  await expect(page.locator(".metrics-hero")).toHaveText("Collecting");
  await expect(page.locator(".metrics-collecting").first()).toHaveText(
    "Collecting readings; the chart fills as the service runs.",
  );
});
