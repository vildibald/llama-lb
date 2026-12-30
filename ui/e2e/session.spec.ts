import { expect, KEY, login, open, PASSWORD, test } from "./llama-lb.ts";

const ADMIN_PAGES = [
  "Dashboard",
  "Performance",
  "Slot usage",
  "Backends",
  "Models",
  "API keys",
  "Users",
  "My keys",
  "OpenRouter",
  "MCP servers",
  "Request log",
  "Settings",
  "Account",
];

test("an admin logs in, sees every page and logs out", async ({ page, lb }) => {
  await login(page, lb);
  const nav = page.getByRole("navigation", { name: "Pages" });
  await expect(nav.getByRole("link")).toHaveText(ADMIN_PAGES);
  for (const title of ADMIN_PAGES) {
    await open(page, title);
    await expect(page).toHaveTitle(`${title} · llama-lb`);
    await expect(page.getByRole("main").getByText("Loading…")).toHaveCount(0);
    // Forms have empty places for problems.
    await expect(
      page.getByRole("main").getByRole("alert").filter({ hasText: /./ }),
    ).toHaveCount(0);
  }
  await expect(page.getByRole("link", { name: "API docs" })).toHaveAttribute(
    "href",
    "../docs/",
  );
  await page.getByRole("main").getByRole("button", { name: "Log out" }).click();
  await expect(page.getByLabel("Username")).toBeVisible();
  await expect(page).toHaveTitle("Log in · llama-lb");
});

test("a wrong password is refused", async ({ page, lb }) => {
  await page.goto(`${lb.url}/admin/`);
  await page.getByLabel("Username").fill("root");
  await page.getByLabel("Password").fill("wrong password!");
  await page.getByRole("button", { name: "Log in" }).click();
  await expect(page.getByRole("alert").filter({ hasText: /./ })).toBeVisible();
  await expect(page.getByLabel("Password")).toBeEmpty();
  await expect(page.getByLabel("Password")).toBeFocused();
});

test("a standard user only sees their own pages", async ({ page, lb }) => {
  await login(page, lb, "sam");
  const nav = page.getByRole("navigation", { name: "Pages" });
  await expect(nav.getByRole("link")).toHaveText([
    "My keys",
    "Usage",
    "Account",
  ]);
  // A page of admins leads to the first page of the user.
  await page.goto(`${lb.url}/admin/#settings`);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("My keys");
  await open(page, "Usage");
  await expect(page.getByRole("region", { name: "model-a" })).toContainText(
    "0 / 4",
  );
});

test("the password can be changed", async ({ page, lb }) => {
  await login(page, lb);
  await open(page, "Account");
  const fresh = "another long password";
  await page.getByLabel("Current password").fill(PASSWORD);
  await page.getByLabel("New password, at least 12 characters").fill(fresh);
  await page.getByLabel("New password again").fill("something else entirely");
  await page.getByRole("button", { name: "Change password" }).click();
  await expect(page.getByText("The new passwords differ.")).toBeVisible();
  await page.getByLabel("New password again").fill(fresh);
  await page.getByRole("button", { name: "Change password" }).click();
  await expect(page.getByText("Password changed.")).toBeVisible();
});

test("a session that ended leads to the login", async ({ page, lb }) => {
  await login(page, lb);
  await page.context().clearCookies();
  await page.goto(`${lb.url}/admin/#backends`);
  await expect(page.getByLabel("Username")).toBeVisible();
});

test("an error of the single sign-on is told once", async ({ page, lb }) => {
  await page.goto(`${lb.url}/admin/?sso_error=expired`);
  await expect(page.getByText("The login took too long")).toBeVisible();
  await expect(page).toHaveURL(`${lb.url}/admin/`);
});

test("a key sees its usage", async ({ browser, lb }) => {
  await lb.chat();
  const context = await browser.newContext({
    httpCredentials: { username: "Laptop", password: KEY },
  });
  const page = await context.newPage();
  await page.goto(`${lb.url}/usage/`);
  await expect(page.getByRole("heading", { level: 1 })).toHaveText("Usage");
  await expect(page.getByRole("banner")).toContainText("Laptop");
  await expect(page.getByRole("region", { name: "model-b" })).toContainText(
    "0 / 2",
  );
  await page.getByRole("button", { name: "7 days" }).click();
  await expect(page).toHaveURL(/#range=7d/);
  await context.close();
});

test.describe("below a base path", () => {
  test.use({ basePath: "/llm" });

  test("the pages work", async ({ page, lb }) => {
    await login(page, lb);
    await open(page, "Backends");
    await expect(page.getByRole("rowheader", { name: "a1" })).toBeVisible();
    await page.goto(`${lb.url}/admin`);
    await expect(page).toHaveURL(`${lb.url}/admin/`);
    await open(page, "My keys");
    await expect(
      page.getByLabel("Install opencode with a local key"),
    ).toHaveValue(`curl -fsSL ${lb.url}/install/opencode | bash`);
  });
});

test.describe("on a phone", () => {
  test.use({ viewport: { width: 390, height: 844 } });

  test("the pages are in a menu", async ({ page, lb }) => {
    await page.goto(`${lb.url}/admin/`);
    await page.getByLabel("Username").fill("root");
    await page.getByLabel("Password").fill(PASSWORD);
    await page.getByRole("button", { name: "Log in" }).click();
    const nav = page.getByRole("navigation", { name: "Pages" });
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(
      "Dashboard",
    );
    await expect(nav).toBeHidden();
    const menu = page.getByRole("button", { name: "Open the menu" });
    await expect(menu).toBeInViewport({ ratio: 1 });
    await menu.click();
    await nav.getByRole("link", { name: "Backends" }).click();
    await expect(nav).toBeHidden();
    await expect(page.getByRole("heading", { level: 1 })).toHaveText(
      "Backends",
    );
    // The form stays on the screen, although its table is wider.
    await page.getByRole("button", { name: "Edit a1" }).click();
    await expect(page.getByLabel("Address")).toBeInViewport({ ratio: 1 });
    await menu.click();
    await page.keyboard.press("Escape");
    await expect(nav).toBeHidden();
  });
});
