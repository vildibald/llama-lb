import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

const css = readFileSync(
  new URL("../src/colors.css", import.meta.url),
  "utf8",
).replace(/\/\*.*?\*\//gs, "");

test("extensions that darken pages can read the colors", () => {
  assert.doesNotMatch(css, /light-dark\(/);
});

test("both color schemes have the same colors", () => {
  const [light, dark, ...rest] = css
    .split("@media (prefers-color-scheme: dark)")
    .map((part) => part.match(/--[\w-]+(?=:)/g));
  assert.ok(light);
  assert.deepEqual(dark, light);
  assert.deepEqual(rest, []);
});
