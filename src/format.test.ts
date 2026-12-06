import { test } from "node:test";
import assert from "node:assert/strict";
import { baseRefLabel, bareBranchName, errorCodeOf, groupBaseRefs, errorMessage, isDefaultRow, isMainBranchRow, isUnavailableProjectCode } from "./format.ts";

test("base picker labels local branches apart from their remote copies", () => {
  assert.equal(baseRefLabel("refs/heads/develop"), "local/develop");
  assert.equal(baseRefLabel("refs/heads/release/4.1"), "local/release/4.1");
  assert.equal(baseRefLabel("refs/remotes/origin/develop"), "origin/develop");
});

test("bare branch names compare across the refs hierarchy", () => {
  assert.equal(bareBranchName("refs/heads/main"), "main");
  assert.equal(bareBranchName("refs/remotes/origin/main"), "main");
  assert.equal(bareBranchName("main"), "main");
  assert.equal(bareBranchName("refs/remotes/upstream/release/4.1"), "release/4.1");
  assert.equal(bareBranchName("refs/heads/release/4.1"), "release/4.1");
});

test("the default's own rows are the default and its local or remote twin", () => {
  const remoteDefault = "refs/remotes/origin/main";
  assert.equal(isDefaultRow(remoteDefault, remoteDefault), true);
  assert.equal(isDefaultRow("refs/heads/main", remoteDefault), true);
  // A same-named branch of another remote is an ordinary row.
  assert.equal(isDefaultRow("refs/remotes/upstream/main", remoteDefault), false);
  assert.equal(isDefaultRow("refs/heads/develop", remoteDefault), false);
  // The same rule under a local default, and with no default at all.
  assert.equal(isDefaultRow("refs/remotes/origin/main", "refs/heads/main"), true);
  assert.equal(isDefaultRow("refs/heads/main", "refs/heads/main"), true);
  assert.equal(isDefaultRow("refs/heads/main", undefined), false);
  assert.equal(isDefaultRow("refs/heads/main", null), false);
});

test("the main badge sits on the default row and on the local branch behind a remote default", () => {
  const remoteDefault = "refs/remotes/origin/main";
  assert.equal(isMainBranchRow(remoteDefault, remoteDefault), true);
  assert.equal(isMainBranchRow("refs/heads/main", remoteDefault), true);
  // Remote rows of other remotes never carry the badge.
  assert.equal(isMainBranchRow("refs/remotes/upstream/main", remoteDefault), false);
  // Under a local default only that local row carries it.
  assert.equal(isMainBranchRow("refs/heads/main", "refs/heads/main"), true);
  assert.equal(isMainBranchRow("refs/remotes/origin/main", "refs/heads/main"), false);
  assert.equal(isMainBranchRow("refs/heads/main", undefined), false);
  assert.equal(isMainBranchRow("refs/heads/main", null), false);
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
