import { expect, login, press, row, test } from "./llama-lb.ts";

test("a standard user makes a key of their own", async ({ page, lb }) => {
  await login(page, lb, "sam");
  await expect(page.getByText("There is no API key yet.")).toBeVisible();
  await page.getByRole("button", { name: "New API key" }).click();
  await page.getByLabel("Name", { exact: true }).fill("Editor");
  // Only what the user may do is offered.
  await expect(page.getByLabel("OpenRouter account")).toHaveCount(0);
  await page.getByRole("button", { name: "Create" }).click();
  await expect(page.getByLabel("The new API key")).toHaveValue(/.{20,}/);
  await expect(row(page, "Editor")).toContainText("all");
  await press(
    page,
    row(page, "Editor").getByRole("button", { name: /^Delete/ }),
  );
  await expect(page.getByText("There is no API key yet.")).toBeVisible();
});
