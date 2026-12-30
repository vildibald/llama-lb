// A llama-lb of its own for every test, with a temporary database, and helpers for the pages.
import { execFileSync, spawn } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { createServer, type AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { DatabaseSync } from "node:sqlite";

import {
  expect,
  test as base,
  type Dialog,
  type Locator,
  type Page,
} from "@playwright/test";

import { startMock, type Mock } from "./mock.ts";

const BINARY = resolve(
  process.env["LLAMA_LB_BIN"] ?? "../target/debug/llama-lb",
);
export const PASSWORD = "correct horse battery";
/** The key of the configuration file; its SHA-256 is in it. */
export const KEY = "test";

export interface Lb {
  /** Of the server, with the base path, without a slash at the end. */
  url: string;
  mock: Mock;
  /**
   * Adds the numbers of a minute that has ended, for the charts. The server only computes them at
   * the end of a minute, which a test cannot wait for.
   */
  addStats(): void;
  /** A chat of the key `laptop`. With "wait" in it, the mock holds it. */
  chat(text?: string, model?: string): Promise<Response>;
}

function freePort(): Promise<number> {
  return new Promise((done) => {
    const server = createServer().listen(0, "127.0.0.1", () => {
      const { port } = server.address() as AddressInfo;
      server.close(() => done(port));
    });
  });
}

const config = (port: number, basePath: string, mock: string) => `
server:
  listen: 127.0.0.1:${port}
  public_base_path: ${basePath || "/"}
database:
  path: \${E2E_DB}
security:
  secret: MDEyMzQ1Njc4OTAxMjM0NTY3ODkwMTIzNDU2Nzg5MDE=
models:
  - name: model-a
    aliases: [default]
    fallback_order: [model-b]
  - name: model-b
backends:
  - {id: a1, model: model-a, base_url: "${mock}", slots: 4, api_key: backend-key-0123456789}
  - {id: b1, model: model-b, base_url: "${mock}", slots: 2}
openrouter:
  base_url: ${mock}/v1
  accounts:
    - {id: personal, api_key: sk-or-v1-0123456789abcdef, default_model: some/model}
  default_account: personal
mcp_servers:
  - {id: wiki, url: "${mock}/mcp", api_key: wiki-token-0123456789}
api_keys:
  - id: laptop
    name: Laptop
    key_sha256: 9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08
`;

export const test = base.extend<{
  basePath: string;
  lb: Lb;
  /** What the page complained about, such as blocked styles. Every test expects nothing. */
  complaints: string[];
}>({
  basePath: ["", { option: true }],
  lb: async ({ basePath }, use) => {
    const directory = mkdtempSync(join(tmpdir(), "llama-lb-e2e-"));
    const mock = await startMock();
    const port = await freePort();
    const file = join(directory, "config.yaml");
    writeFileSync(file, config(port, basePath, mock.url));
    const env = { ...process.env, E2E_DB: join(directory, "db.sqlite") };
    for (const [name, role] of [
      ["root", "admin"],
      ["sam", "standard"],
    ] as const) {
      execFileSync(
        BINARY,
        ["--config", file, "admin", "add", name, "--role", role],
        { env, input: `${PASSWORD}\n`, stdio: ["pipe", "ignore", "pipe"] },
      );
    }
    const url = `http://127.0.0.1:${port}${basePath}`;
    const server = spawn(BINARY, ["--config", file, "serve"], {
      env,
      stdio: "ignore",
    });
    await expect
      .poll(
        () =>
          fetch(`${url}/healthz`).then(
            (answer) => answer.status,
            () => 0,
          ),
        { message: "llama-lb does not start" },
      )
      .toBe(200);
    await use({
      url,
      mock,
      addStats: () => {
        const db = new DatabaseSync(env.E2E_DB);
        const minute = Math.floor(Date.now() / 60_000) * 60_000 - 5 * 60_000;
        db.prepare(
          `INSERT INTO perf_minute VALUES ('a1', 'model-a', ?, 3, 3, 900.0, 900.0, 3, 40.0, 40.0,
             120.0, 60, 15)`,
        ).run(minute);
        db.close();
      },
      chat: (text = "Hi", model = "model-a") =>
        fetch(`${url}/v1/chat/completions`, {
          method: "POST",
          headers: {
            authorization: `Bearer ${KEY}`,
            "content-type": "application/json",
          },
          body: JSON.stringify({
            model,
            messages: [{ role: "user", content: text }],
          }),
        }),
    });
    const exited = new Promise((done) => server.once("exit", done));
    server.kill();
    await exited;
    await mock.close();
    rmSync(directory, { recursive: true, force: true });
  },
  complaints: [
    async ({ page }, use) => {
      const complaints: string[] = [];
      page.on("pageerror", (error) => complaints.push(error.message));
      page.on("console", (message) => {
        // Failed requests are logged too, and some tests want them to fail.
        if (
          message.type() === "error" &&
          !message.text().startsWith("Failed to load resource")
        ) {
          complaints.push(message.text());
        }
      });
      await use(complaints);
      expect(complaints).toEqual([]);
    },
    { auto: true },
  ],
});

export { expect };

export async function login(page: Page, lb: Lb, username = "root") {
  await page.goto(`${lb.url}/admin/`);
  await page.getByLabel("Username").fill(username);
  await page.getByLabel("Password").fill(PASSWORD);
  await page.getByRole("button", { name: "Log in" }).click();
  await expect(page.getByRole("navigation", { name: "Pages" })).toBeVisible();
}

/** Opens a page through its link, as a user does. */
export async function open(page: Page, title: string) {
  await page
    .getByRole("navigation", { name: "Pages" })
    .getByRole("link", { name: title, exact: true })
    .click();
  await expect(
    page.getByRole("heading", { level: 1, name: title, exact: true }),
  ).toBeVisible();
}

/** The row of a table of entries, by what its first cell says. */
export function row(page: Page, name: string | RegExp) {
  return page
    .getByRole("main")
    .getByRole("row")
    .filter({
      has: page.getByRole("rowheader", { name, exact: true }),
    });
}

/** Presses a button of an entry and answers the question that may come. */
export async function press(
  page: Page,
  button: string | Locator,
  answer?: string,
) {
  const accept = (dialog: Dialog) => void dialog.accept(answer);
  page.once("dialog", accept);
  await (
    typeof button === "string"
      ? page.getByRole("button", { name: button, exact: true })
      : button
  ).click();
  // Without a question, it would answer the next one too.
  page.off("dialog", accept);
}

/** A list of the filters, whose name also has its options. */
export function filter(page: Page, name: string) {
  return page.getByRole("combobox", { name: new RegExp(`^${name}`) });
}
