import assert from "node:assert/strict";
import { test } from "node:test";

import { duration, number, speed } from "../src/lib/format.ts";
import {
  installCommands,
  isPlainHttp,
  serverOrigin,
} from "../src/lib/install.ts";

test("numbers and durations", () => {
  assert.equal(number(null), "–");
  assert.equal(number(1234), "1,234");
  assert.equal(number(12345), "12.3K");
  assert.equal(speed(5.55), "5.6");
  assert.equal(speed(150.4), "150");
  assert.equal(duration(999), "999 ms");
  assert.equal(duration(90_000), "1 min");
  assert.equal(duration(3 * 24 * 3600_000), "3 days");
});

test("install commands point at the server and quote the key", () => {
  const origin = serverOrigin("https://x.example", "/llm/admin/");
  assert.equal(origin, "https://x.example/llm");
  assert.equal(
    installCommands(origin)[0]!.command,
    "curl -fsSL https://x.example/llm/install/opencode | bash",
  );
  assert.match(installCommands(origin, "a'b")[1]!.command, /a'\\''b' /);
  assert.ok(isPlainHttp("http:", "lb.example"));
  assert.ok(!isPlainHttp("http:", "localhost"));
  assert.ok(!isPlainHttp("https:", "lb.example"));
});
