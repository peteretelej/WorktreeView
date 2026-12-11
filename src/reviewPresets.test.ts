import { test } from "node:test";
import assert from "node:assert/strict";
import { autoReviewBase, workingChangesBase } from "./reviewPresets.ts";
import type { RefInventory, ReviewTarget } from "./navigation.ts";

function refs(overrides: Partial<RefInventory> = {}): RefInventory {
  return { heads: [], remotes: [], tags: [], default_base: null, ...overrides };
}

function worktreeTarget(branch: string): ReviewTarget {
  return { kind: "worktree", worktree: { path: "/tmp/wt", branch, head: "abc1234567890" } };
}

test("worktree reviews prefer a unique matching upstream over the default base", () => {
  const inventory = refs({
    remotes: ["refs/remotes/origin/feature", "refs/remotes/origin/main"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/feature"), inventory), "refs/remotes/origin/feature");
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/main"), inventory), "refs/remotes/origin/main");
});

test("worktree reviews fall back to the default base without a unique upstream", () => {
  const inventory = refs({
    remotes: ["refs/remotes/upstream/main", "refs/remotes/origin/main"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/main"), inventory), "refs/heads/main");
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/main"), refs()), "");
});

test("worktree reviews require an exact remote-tracking branch match, not a suffix match", () => {
  const suffixOnly = refs({
    remotes: ["refs/remotes/origin/team/feature"],
    remote_names: ["origin"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/feature"), suffixOnly), "refs/heads/main");

  const withExact = refs({
    remotes: ["refs/remotes/origin/feature", "refs/remotes/origin/team/feature"],
    remote_names: ["origin"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/feature"), withExact), "refs/remotes/origin/feature");

  const slashedBranch = refs({
    remotes: ["refs/remotes/origin/team/feature", "refs/remotes/origin/org/team/feature"],
    remote_names: ["origin"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/team/feature"), slashedBranch), "refs/remotes/origin/team/feature");
});

test("worktree reviews match slashed remote names when remote_names are present", () => {
  const inventory = refs({
    remotes: ["refs/remotes/team/origin/feature"],
    remote_names: ["team/origin"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/feature"), inventory), "refs/remotes/team/origin/feature");
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/origin/feature"), inventory), "refs/heads/main");

  const overlapping = refs({
    remotes: ["refs/remotes/team/origin/feature", "refs/remotes/upstream/x/origin/feature"],
    remote_names: ["team", "team/origin", "upstream"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/feature"), overlapping), "refs/remotes/team/origin/feature");
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/origin/feature"), overlapping), "refs/heads/main");
});

test("worktree reviews fall back to bareBranchName when remote_names are omitted", () => {
  const suffixOnly = refs({
    remotes: ["refs/remotes/origin/team/feature", "refs/remotes/origin/HEAD"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/feature"), suffixOnly), "refs/heads/main");
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/HEAD"), suffixOnly), "refs/heads/main");

  const withExact = refs({
    remotes: ["refs/remotes/origin/feature", "refs/remotes/origin/team/feature"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/feature"), withExact), "refs/remotes/origin/feature");
});

test("worktree reviews exclude bare HEAD while matching nested foo/HEAD in both paths", () => {
  const withRemotes = refs({
    remotes: ["refs/remotes/origin/HEAD", "refs/remotes/origin/foo/HEAD"],
    remote_names: ["origin"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/HEAD"), withRemotes), "refs/heads/main");
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/foo/HEAD"), withRemotes), "refs/remotes/origin/foo/HEAD");

  const withoutRemotes = refs({
    remotes: ["refs/remotes/origin/HEAD", "refs/remotes/origin/foo/HEAD"],
    default_base: "refs/heads/main",
  });
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/HEAD"), withoutRemotes), "refs/heads/main");
  assert.equal(autoReviewBase(worktreeTarget("refs/heads/foo/HEAD"), withoutRemotes), "refs/remotes/origin/foo/HEAD");
});

test("detached worktrees have no automatic base and pin working changes to HEAD", () => {
  const inventory = refs({
    remotes: ["refs/remotes/origin/detached"],
    remote_names: ["origin"],
    default_base: null,
  });
  assert.equal(autoReviewBase(worktreeTarget("detached"), inventory), "");
  assert.equal(workingChangesBase({ path: "/tmp/wt", branch: "detached", head: "abc1234567890" }), "abc1234567890");
});

test("ref targets skip the default base when it is the target itself", () => {
  const inventory = refs({ default_base: "refs/heads/main" });
  assert.equal(autoReviewBase({ kind: "ref", name: "refs/heads/main" }, inventory), "");
  assert.equal(autoReviewBase({ kind: "ref", name: "refs/heads/feature" }, inventory), "refs/heads/main");
});

test("commit targets use the default base unless the commit is already its ancestor", () => {
  const inventory = refs({ default_base: "refs/heads/main" });
  const fresh: ReviewTarget = { kind: "commit", sha: "aaa", parents: ["ppp"], defaultBaseAncestor: false };
  const merged: ReviewTarget = { kind: "commit", sha: "aaa", parents: ["ppp"], defaultBaseAncestor: true };
  const parentless: ReviewTarget = { kind: "commit", sha: "aaa", parents: [], defaultBaseAncestor: true };
  assert.equal(autoReviewBase(fresh, inventory), "refs/heads/main");
  assert.equal(autoReviewBase(merged, inventory), "ppp");
  assert.equal(autoReviewBase(merged, refs()), "ppp");
  assert.equal(autoReviewBase(parentless, refs()), "empty-tree");
});

test("working changes pin the branch tip, or the HEAD sha when detached", () => {
  assert.equal(workingChangesBase({ path: "/tmp/wt", branch: "refs/heads/feature", head: "abc" }), "refs/heads/feature");
  assert.equal(workingChangesBase({ path: "/tmp/wt", branch: "", head: "abc1234" }), "abc1234");
});
