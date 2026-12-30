import { expect, filter, login, open, row, test } from "./llama-lb.ts";

test.beforeEach(async ({ page, lb }) => {
  await login(page, lb);
});

test("the dashboard follows what happens", async ({ page, lb }) => {
  const backend = page.getByRole("region", { name: "a1" });
  await expect(backend).toContainText("Up");
  await expect(backend).toContainText("0 / 4");
  const held = lb.chat("please wait");
  await expect(backend).toContainText("1 / 4");
  await backend.getByRole("button", { name: "Show active slots" }).click();
  await expect(backend.getByRole("row", { name: /Laptop/ })).toBeVisible();
  // Kept open and focused through the next updates.
  const toggle = backend.getByRole("button", { name: "Hide active slots" });
  await toggle.focus();
  lb.mock.release();
  expect((await held).status).toBe(200);
  await expect(backend).toContainText("No slot is in use.");
  await expect(toggle).toBeFocused();
});

test("slot usage shows who holds slots", async ({ page, lb }) => {
  await open(page, "Slot usage");
  const live = page.getByRole("region", { name: "Slots in use now" });
  await expect(live).toContainText("0 of 6 slots");
  const held = lb.chat("please wait");
  await expect(live).toContainText("1 of 6 slots");
  const usage = page.getByRole("region", { name: "Usage per API key" });
  await expect(usage.getByRole("row", { name: /Laptop/ })).toBeVisible();
  await usage.getByRole("button", { name: "Requests" }).click();
  await expect(
    usage.getByRole("columnheader", { name: "Requests" }),
  ).toHaveAttribute("aria-sort", "descending");
  lb.mock.release();
  await held;
  await expect(live).toContainText("0 of 6 slots");
  await page.getByRole("button", { name: "7 days" }).click();
  await expect(page).toHaveURL(/#slots\?range=7d/);
  await filter(page, "Backend").selectOption("b1");
  await expect(live).toContainText("0 of 2 slots");
  await expect(page).toHaveURL(/backend=b1/);
});

test("the request log filters and grows", async ({ page, lb }) => {
  await lb.chat();
  await open(page, "Request log");
  const rows = page.getByRole("main").locator("tbody tr");
  await expect(rows).toHaveCount(1);
  await expect(rows.first()).toContainText("Laptop");
  await lb.chat("Hi", "model-b");
  await expect(rows).toHaveCount(2);
  await filter(page, "Model").selectOption("model-b");
  await expect(rows).toHaveCount(1);
  await expect(page).toHaveURL(/#logs\?model=model-b/);
  await page.reload();
  await expect(rows).toHaveCount(1);
  await filter(page, "Status").selectOption("error");
  await expect(page.getByText("No request matches the filters.")).toBeVisible();
});

test("performance draws charts with tables", async ({ page, lb }) => {
  lb.addStats();
  await open(page, "Performance");
  await expect(
    page.getByRole("heading", { name: "Generation speed" }),
  ).toBeVisible();
  const whole = page.getByRole("table").filter({ hasText: "Prompt tokens" });
  await expect(whole).toContainText("a1");
  await page.getByRole("button", { name: "By model" }).click();
  await expect(whole).toContainText("model-a");
  await expect(page).toHaveURL(/by=model/);
  await page.getByRole("button", { name: "Median" }).click();
  await expect(page).toHaveURL(/kind=p50/);
  const chart = page.getByRole("img", { name: /^Time to first token/ });
  await chart.focus();
  await chart.press("ArrowLeft");
  const card = page.getByRole("main").locator("section", { has: chart });
  await card.getByText("Show as table").click();
  await expect(
    card.getByRole("table", { name: "Time to first token" }),
  ).toBeVisible();
});

test("settings are saved, compared and reset", async ({ page }) => {
  await open(page, "Settings");
  const routing = page.getByRole("region", { name: "Routing" });
  await routing.getByLabel("Attempts").fill("5");
  await routing.getByRole("button", { name: "Save" }).click();
  await expect(page.getByText("Routing was saved.")).toBeVisible();
  await page.getByText("Show the configuration in use").click();
  await expect(page.getByRole("main").locator("pre")).toContainText(
    '"max_attempts": 5',
  );
  await page.getByRole("button", { name: "Compare with YAML" }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("row", { name: "max_attempts" })).toBeVisible();
  await page.keyboard.press("Escape");
  await routing.getByRole("button", { name: "Reset to YAML" }).click();
  await expect(page.getByText("Routing was reset.")).toBeVisible();
  await expect(routing.getByLabel("Attempts")).toHaveValue("3");
});

test("the account page shows the user", async ({ page }) => {
  await open(page, "Account");
  await expect(page.getByRole("main")).toContainText("Logged in as root.");
});

test("my keys of an admin are separate", async ({ page }) => {
  await open(page, "My keys");
  await expect(page.getByText("There is no API key yet.")).toBeVisible();
  await expect(row(page, "Laptop")).toHaveCount(0);
});
