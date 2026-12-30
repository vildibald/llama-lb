import { defineConfig, devices } from "@playwright/test";

export default defineConfig({
  testDir: "e2e",
  // Every test has a server of its own, so they do not disturb each other.
  fullyParallel: true,
  forbidOnly: !!process.env["CI"],
  timeout: 30_000,
  reporter: "list",
  use: {
    ...devices["Desktop Chrome"],
    permissions: ["clipboard-read", "clipboard-write"],
  },
});
