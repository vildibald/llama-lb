import assert from "node:assert/strict";
import { test } from "node:test";

import { placeProblems, read, start, type Field } from "../src/lib/fields.ts";

const field = <T extends Field["type"]>(type: T, more: object = {}): Field =>
  ({ name: "x", label: "X", type, ...more }) as Field;

const round = (of: Field, value: unknown) => read(of, start(of, value));

test("text is trimmed unless spaces count", () => {
  assert.equal(round(field("text"), " a "), "a");
  assert.equal(round(field("text"), undefined), null);
  assert.equal(round(field("text", { exact: true }), " a "), " a ");
  assert.equal(round(field("text", { exact: true }), undefined), "");
});

test("numbers, lists and times", () => {
  assert.equal(round(field("number"), 0), 0);
  assert.equal(round(field("number"), null), null);
  assert.deepEqual(read(field("list"), " a, b,, "), ["a", "b"]);
  const minute = Math.floor(Date.now() / 60_000) * 60_000;
  assert.equal(round(field("datetime"), minute), minute);
});

test("a secret is only sent when typed or removed", () => {
  const secret = field("secret");
  assert.equal(round(secret, "****1234"), undefined);
  assert.equal(read(secret, { text: " k ", remove: false }), "k");
  assert.equal(read(secret, { text: "k", remove: true }), null);
});

test("several choices keep their order or stand for all", () => {
  const several = field("several", { options: ["a", "b"], any: "All" });
  assert.deepEqual(round(several, ["b", "a"]), ["a", "b"]);
  assert.deepEqual(round(several, ["*"]), ["*"]);
});

test("objects are JSON by name, and empty ones are left out", () => {
  const objects = field("objects", {
    options: [
      ["a", "A"],
      ["b", "B"],
    ],
  });
  assert.deepEqual(round(objects, { a: { x: 1 } }), { a: { x: 1 } });
  assert.throws(() => read(objects, { a: "[1]" }), SyntaxError);
});

test("problems go to their field, unless they are about another entry", () => {
  const found = placeProblems(
    ["backends.a1.slots: too small", "backends.b1.slots: too small", "no"],
    ["slots"],
    "a1",
  );
  assert.deepEqual(found, {
    fields: { slots: "too small" },
    rest: ["backends.b1.slots: too small", "no"],
  });
});
