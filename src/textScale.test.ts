import { test } from "node:test";
import assert from "node:assert/strict";
import { DEFAULT_TEXT_SCALE, TEXT_SCALE_LEVELS, snapTextScale, stepTextScale } from "./textScale.ts";

test("snapTextScale keeps supported levels", () => {
  for (const level of TEXT_SCALE_LEVELS) assert.equal(snapTextScale(level), level);
});

test("snapTextScale maps arbitrary values to the nearest level", () => {
  assert.equal(snapTextScale(1.04), 1);
  assert.equal(snapTextScale(1.06), 1.1);
  assert.equal(snapTextScale(0.8), 0.85);
});

test("snapTextScale falls back to the default for non-finite values", () => {
  assert.equal(snapTextScale(Number.NaN), DEFAULT_TEXT_SCALE);
  assert.equal(snapTextScale(Number.POSITIVE_INFINITY), DEFAULT_TEXT_SCALE);
});

test("stepTextScale steps through the levels and clamps at the ends", () => {
  assert.equal(stepTextScale(1, 1), 1.1);
  assert.equal(stepTextScale(1, -1), 0.85);
  assert.equal(stepTextScale(1.5, 1), 1.5);
  assert.equal(stepTextScale(0.85, -1), 0.85);
});

test("stepTextScale recovers off-level values before stepping", () => {
  assert.equal(stepTextScale(1.04, 1), 1.1);
  assert.equal(stepTextScale(1.04, -1), 0.85);
});
