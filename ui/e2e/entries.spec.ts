import { expect, login, open, press, row, test } from "./llama-lb.ts";

test.beforeEach(async ({ page, lb }) => {
  await login(page, lb);
});

test("a backend is added, changed, disabled and deleted", async ({
  page,
  lb,
}) => {
  await open(page, "Backends");
  await expect(row(page, "a1")).toContainText("Up");
  await expect(row(page, "a1")).toContainText("0 / 4 slots");

  await page.getByRole("button", { name: "New backend" }).click();
  await page.getByLabel("Id", { exact: true }).fill("c1");
  await page.getByLabel("Model", { exact: true }).selectOption("model-b");
  await page.getByLabel("Address").fill(lb.mock.url);
  await page.getByRole("button", { name: "Create" }).click();
  await expect(page.getByText("c1 was created.")).toBeVisible();
  await expect(row(page, "c1")).toContainText("added here");

  await press(page, "Edit c1");
  await page.getByLabel("Slots", { exact: true }).fill("0");
  await page.getByRole("button", { name: "Save" }).click();
  // The browser does not send a value below the minimum.
  await expect(page.getByLabel("Slots", { exact: true })).toBeVisible();
  await page.getByLabel("Slots", { exact: true }).fill("3");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(page.getByText("c1 was saved.")).toBeVisible();
  await expect(row(page, "c1")).toContainText("/ 3 slots");

  await press(page, "Disable c1");
  await expect(row(page, "c1")).toContainText("Disabled");
  await press(page, "Check now c1");
  await press(page, "Delete c1");
  await expect(page.getByText("c1 was deleted.")).toBeVisible();
  await expect(row(page, "c1")).toHaveCount(0);
});

test("a backend and a model get display names", async ({ page }) => {
  await open(page, "Backends");
  await press(page, "Edit a1");
  await page.getByLabel("Display name").fill("b1");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(
    page.getByRole("alert").filter({ hasText: "already the name" }),
  ).toBeVisible();
  await page.getByLabel("Display name").fill("GPU box");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(page.getByText("GPU box was saved.")).toBeVisible();
  await expect(row(page, "GPU box a1")).toBeVisible();

  await open(page, "Models");
  await press(page, "Edit model-a");
  await page.getByLabel("Display name").fill("Model A");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(row(page, /^Model A model-a/)).toContainText("GPU box");

  await open(page, "Dashboard");
  const card = page.getByRole("region", { name: "GPU box", exact: true });
  await expect(card).toContainText("Model A");
});

test("a problem of the server stands at its field", async ({ page }) => {
  await open(page, "Backends");
  await press(page, "Edit a1");
  await page.getByLabel("Address").fill("not an address");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(page.getByRole("alert").filter({ hasText: /./ })).toBeVisible();
  await expect(page.getByLabel("Address")).toHaveValue("not an address");
});

test("changes of the YAML file are shown and reset", async ({ page }) => {
  await open(page, "Backends");
  await press(page, "Edit a1");
  await page.getByLabel("Slots", { exact: true }).fill("7");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(row(page, "a1")).toContainText("YAML, changed");

  await press(page, "Diff a1");
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("row", { name: "slots 4 7" })).toBeVisible();
  await dialog.getByRole("button", { name: "Close" }).click();
  await expect(dialog).toHaveCount(0);

  await press(page, "Edit a1");
  await expect(page.getByText("changed", { exact: true })).toBeVisible();
  await press(page, "Reset to YAML a1");
  await expect(row(page, "a1")).toContainText("/ 4 slots");
  await expect(row(page, "a1")).not.toContainText("changed");

  await press(page, "Delete a1");
  await expect(
    page.getByText("Deleted, but still in the YAML file"),
  ).toBeVisible();
  await press(page, "Bring back a1");
  await expect(row(page, "a1")).toContainText("/ 4 slots");
});

test("a model gets fallbacks, efforts and is made main", async ({ page }) => {
  await open(page, "Models");
  await page.getByRole("button", { name: "New model" }).click();
  await page.getByLabel("Name", { exact: true }).fill("model-c");
  await page.getByLabel("Aliases").fill("one, two");
  const order = page.getByRole("group", { name: "Fall back to" });
  await order.getByLabel("Add to the list").selectOption("model-a");
  await order.getByLabel("Add to the list").selectOption("model-b");
  await order.getByRole("button", { name: "Move model-b up" }).click();
  await expect(order.getByRole("listitem")).toContainText([
    "model-b",
    "model-a",
  ]);
  const efforts = page.getByRole("group", { name: "Reasoning efforts" });
  const fallbackEffort = page.getByLabel("Default reasoning effort");
  await expect(fallbackEffort.getByRole("option")).toHaveCount(1);
  await efforts.getByLabel("high", { exact: true }).check();
  await fallbackEffort.selectOption("high");
  await page.getByRole("button", { name: "Create" }).click();
  await expect(row(page, "model-c")).toContainText("model-b → model-a");
  await expect(row(page, "model-c")).toContainText("one, two");

  await press(page, "Make main model-c");
  await expect(page.getByText("model-c is the main model now.")).toBeVisible();
  await expect(row(page, /^model-c/)).toContainText("Main");
  await press(page, "Unset main model-c");
  await expect(row(page, "model-c")).not.toContainText("Main");
});

test("an API key is created, shown once and works", async ({ page, lb }) => {
  await open(page, "API keys");
  await page.getByRole("button", { name: "New API key" }).click();
  await page.getByLabel("Name", { exact: true }).fill("Robot");
  const models = page.getByRole("group", { name: "Models" });
  await models.getByLabel("All models, also new ones").uncheck();
  await models.getByLabel("model-a").check();
  await page.getByLabel("Expires").fill("2099-01-01T10:00");
  await page.getByRole("button", { name: "Create" }).click();

  const key = await page.getByLabel("The new API key").inputValue();
  await page.getByRole("button", { name: "Copy" }).first().click();
  await expect(page.getByRole("button", { name: "Copied" })).toBeVisible();
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(key);
  await expect(page.getByLabel("Install omp with the new key")).toHaveValue(
    new RegExp(`Bearer ${key}.*/install/omp`),
  );
  await expect(row(page, "Robot")).toContainText("model-a");
  await expect(row(page, "Robot")).toContainText("2099");

  const answer = await fetch(`${lb.url}/v1/models`, {
    headers: { authorization: `Bearer ${key}` },
  });
  expect(answer.status).toBe(200);
  await press(
    page,
    row(page, "Robot").getByRole("button", { name: /^Delete/ }),
  );
  await expect(row(page, "Robot")).toHaveCount(0);
});

test("a user is added, gets a new password and is removed", async ({
  page,
}) => {
  await open(page, "Users");
  await expect(row(page, "root")).toContainText("Admin");
  // Nobody sets their own password here.
  await expect(
    page.getByRole("button", { name: "Set password root" }),
  ).toHaveCount(0);
  await page.getByRole("button", { name: "New user" }).click();
  await page.getByLabel("Username").fill("kim");
  await page
    .getByLabel("Password, at least 12 characters")
    .fill("a long enough password");
  await page.getByLabel("Maximum slots").fill("2");
  await page.getByRole("button", { name: "Create" }).click();
  await expect(
    page.getByText("kim was created and can log in on this page."),
  ).toBeVisible();
  await press(page, "Set password kim", "another long password");
  await expect(page.getByText("The password of kim was changed")).toBeVisible();
  await press(page, "Disable kim");
  await expect(row(page, "kim")).toContainText("Disabled");
  await press(page, "Delete kim");
  await expect(row(page, "kim")).toHaveCount(0);
});

test("an OpenRouter account is added and tested", async ({ page }) => {
  await open(page, "OpenRouter");
  await expect(row(page, "personal (default)")).toBeVisible();
  await press(page, "Test personal");
  await expect(page.getByText("personal works:")).toBeVisible();
  await page.getByRole("button", { name: "New OpenRouter account" }).click();
  await page.getByLabel("Id", { exact: true }).fill("work");
  await page.getByLabel("OpenRouter key").fill("sk-or-v1-abcdefabcdefabcdef");
  await page.getByLabel("Default model").fill("vendor/model");
  await page.getByRole("button", { name: "Create" }).click();
  await expect(row(page, "work")).toContainText("vendor/model");

  await press(page, "Edit work");
  // An account that is only in the database needs its key.
  await page.getByLabel("Remove the stored key").check();
  await page.getByRole("button", { name: "Save" }).click();
  await expect(
    page.getByRole("alert").filter({ hasText: "missing" }),
  ).toBeVisible();
  await page.getByLabel("Remove the stored key").uncheck();
  await page.getByLabel("Default model").fill("vendor/other");
  await page.getByRole("button", { name: "Save" }).click();
  await expect(row(page, "work")).toContainText("vendor/other");
});

test("an MCP server is added and tested", async ({ page, lb }) => {
  await open(page, "MCP servers");
  // The mock is not one, so the test of it fails.
  await press(page, "Test wiki");
  await expect(page.getByText("wiki does not work:")).toBeVisible();
  await page.getByRole("button", { name: "New MCP server" }).click();
  await page.getByLabel("Id", { exact: true }).fill("docs");
  await page.getByLabel("Address").fill(`${lb.mock.url}/docs`);
  await page.getByLabel("Allowed tools").fill("read, search");
  await page.getByRole("button", { name: "Create" }).click();
  await expect(row(page, "docs")).toContainText("read, search");
});
