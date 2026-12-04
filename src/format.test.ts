import { test } from "node:test";
import assert from "node:assert/strict";
import { baseRefLabel, errorCodeOf, groupBaseRefs, errorMessage, isUnavailableProjectCode } from "./format.ts";

test("base picker labels local branches apart from their remote copies", () => {
  assert.equal(baseRefLabel("refs/heads/develop"), "local/develop");
  assert.equal(baseRefLabel("refs/heads/release/4.1"), "local/release/4.1");
  assert.equal(baseRefLabel("refs/remotes/origin/develop"), "origin/develop");
});

const pickerRefs = [
  "refs/remotes/origin/main",
  "refs/remotes/origin/HEAD",
  "refs/remotes/upstream/develop",
  "refs/heads/main",
  "refs/remotes/origin/develop",
  "refs/tags/v1",
  "refs/heads/develop",
];

test("base picker groups branches into Local and Remote", () => {
  assert.deepEqual(groupBaseRefs(pickerRefs, "").map((group) => [group.label, group.refs.map((item) => item.name)]), [
    ["Local", ["develop", "main"]],
    ["Remote", ["origin/develop", "origin/main", "upstream/develop"]],
  ]);
  assert.deepEqual(groupBaseRefs(["refs/remotes/origin/main"], "").map((group) => group.label), ["Local", "Remote"]);
});

test("base picker search keeps every copy of a name and narrows by prefix", () => {
  assert.deepEqual(groupBaseRefs(pickerRefs, "DEVELOP").map((group) => group.refs.map((item) => item.ref)), [
    ["refs/heads/develop"],
    ["refs/remotes/origin/develop", "refs/remotes/upstream/develop"],
  ]);
  assert.deepEqual(groupBaseRefs(pickerRefs, "origin/dev").map((group) => [group.label, group.refs.map((item) => item.name)]), [["Remote", ["origin/develop"]]]);
  assert.deepEqual(groupBaseRefs(pickerRefs, "local/ma").map((group) => [group.label, group.refs.map((item) => item.name)]), [["Local", ["main"]]]);
  assert.deepEqual(groupBaseRefs(pickerRefs, "nothing"), []);
});

test("unavailable-project codes cover a deleted or de-git'd folder", () => {
  assert.equal(isUnavailableProjectCode("project_missing"), true);
  assert.equal(isUnavailableProjectCode("not_git_repository"), true);
  assert.equal(isUnavailableProjectCode("git_execution"), false);
  assert.equal(isUnavailableProjectCode(""), false);
});

test("unavailable-project errors carry the backend's explanation through", () => {
  const error = { code: "project_missing", message: "The folder C:\\tmp\\demo no longer exists on disk. It may have been deleted or moved." };
  assert.equal(errorMessage(error), error.message);
  assert.equal(errorCodeOf(error), "project_missing");
  assert.equal(isUnavailableProjectCode(errorCodeOf(error)), true);
});
