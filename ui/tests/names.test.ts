import assert from "node:assert/strict";
import { test } from "node:test";

import { nameOf, namer } from "../src/lib/names.ts";

test("entries are called by their display name, or else by their id", () => {
  assert.equal(nameOf({ id: "a1", display_name: "GPU box" }), "GPU box");
  assert.equal(nameOf({ id: "a1", display_name: null }), "a1");
  assert.equal(nameOf({ name: "model-a" }), "model-a");
});

test("ids of old data get names", () => {
  const name = namer([{ id: "a1", display_name: "GPU box" }, { id: "a2" }]);
  assert.equal(name("a1"), "GPU box");
  assert.equal(name("a2"), "a2");
  assert.equal(name("gone"), "gone");
  // A deleted backend had the id that is a display name now.
  assert.equal(name("GPU box"), "GPU box (deleted)");
});
