import { test } from "node:test";
import assert from "node:assert/strict";
import { inventoryRowKey, inventoryRows, initialOverview, matchInventory, scopeInventory, searchOverview, pinnedSurfaces, reviewFileRoot, surfaceRows, worktreeKey, type SurfaceRow } from "./surfaces.ts";
import type { ChangedFile, GoneSurface, ReviewTarget } from "./navigation.ts";

function goneSurface(overrides: Partial<GoneSurface> & { identity_key: string }): GoneSurface {
  return { kind: "branch", label: "", detail: "", head_sha: "sha", last_seen_at: 1, pinned_at: null, ...overrides };
}

function changedFile(status: string): ChangedFile {
  return { path: "src/app.ts", status, untracked: false };
}

const worktreeTarget: ReviewTarget = { kind: "worktree", worktree: { path: "/wt/demo", branch: "refs/heads/demo", head: "sha" } };
const refTarget: ReviewTarget = { kind: "ref", name: "refs/remotes/origin/demo" };
const commitTarget: ReviewTarget = { kind: "commit", sha: "abc123", parents: [], defaultBaseAncestor: false };

function row(overrides: Partial<SurfaceRow> & { kind: "worktree" | "branch"; identityKey: string }): SurfaceRow {
  return { label: overrides.identityKey, startRef: null, worktreePath: null, pinnedAt: null, gone: false, ...overrides };
}

test("Last commit keeps the subject and hash together when worktree and branch refreshes differ", () => {
  const tree = { path: "/demo", branch: "refs/heads/main", head: "old" };
  const branch = { ref_name: tree.branch, head: "new", author: "Ada", subject: "new subject", commit_date: 1, upstream: null, ahead: null, behind: null, merged: false };
  const [row] = inventoryRows([tree], { branches: [branch], remote_branches: [], remote_branch_count: 0, origin_url: null, default_branch: tree.branch });
  assert.equal(row.head, branch.head);
  assert.equal(row.worktree?.head, "old");
  assert.equal(inventoryRows([tree])[0].head, "old");
});

test("project search keeps same-named targets distinct and ranks exact names before suffixes and metadata", () => {
  const branch = (ref_name: string) => ({ ref_name, head: "abc", author: "Ada", subject: "fix demo", commit_date: 1, upstream: null, ahead: null, behind: null, merged: false });
  const rows = inventoryRows([{ path: "D:/demo", head: "abc", branch: "refs/heads/demo" }], {
    branches: ["other", "demo-2", "feature/demo", "demo"].map(name => branch("refs/heads/" + name)),
    remote_branches: [branch("refs/remotes/origin/demo")], remote_branch_count: 1, origin_url: null, default_branch: null,
  }, { gone: [goneSurface({ identity_key: "refs/heads/demo-old" })], pinned: [{ kind: "worktree", identity_key: "D:\\demo", pinned_at: 1 }] });
  const matches = matchInventory(rows, " DEMO ");
  const state = searchOverview(initialOverview, "demo");
  const { items, counts } = scopeInventory(matches, state);
  assert.deepEqual(items.map(row => row.identity), ["D:/demo", "refs/heads/demo", "refs/remotes/origin/demo", "refs/heads/feature/demo", "refs/heads/demo-2", "refs/heads/other"]);
  assert.deepEqual(counts, { results: 6, archived: 1, branches: 4, remote: 1, worktrees: 1 });
  assert.deepEqual(scopeInventory(matches, { ...state, pinned: true }).items, [items[0]]);
  assert.deepEqual(scopeInventory(matches, { ...state, tab: "remote" }).items, [items[2]]);
  assert.equal(scopeInventory(matches, { ...state, includeArchived: true }).items.length, 7);
  assert.equal(scopeInventory(matches, { ...state, tab: "archived" }).items[0].gone?.identity_key, "refs/heads/demo-old");
  assert.equal(matchInventory(rows, "ada").length, 6);
  assert.equal(matchInventory(rows, "abc").length, 6);
});

test("search starts across all live tabs, keeps explicit narrowing, then restores browsing", () => {
  for (const tab of ["worktrees", "branches", "remote", "archived"] as const) {
    const start = { ...initialOverview, tab, page: 3, pinned: tab !== "archived" };
    const first = searchOverview(start, "dem");
    assert.equal(first.pinned, false);
    assert.equal(first.tab, tab === "archived" ? tab : "results");
    assert.equal(first.page, 0);
    const next = searchOverview({ ...first, tab: "branches", pinned: false, includeArchived: true }, "demo");
    assert.equal(next.tab, "branches");
    assert.deepEqual(searchOverview(next, ""), { ...start, origin: undefined });
  }
});

test("archived search filters gone surfaces by label and detail", () => {
  const surfaces = [
    goneSurface({ identity_key: "refs/heads/feature", label: "feature", detail: "refs/heads/feature" }),
    goneSurface({ identity_key: "refs/heads/fix/auth", label: "fix/auth", detail: "refs/heads/fix/auth" }),
    goneSurface({ kind: "worktree", identity_key: "/tmp/experiment", label: "experiment", detail: "/tmp/experiment" }),
  ];
  const rows = inventoryRows([], null, { gone: surfaces, pinned: [] });
  assert.equal(matchInventory(rows, "").length, 3);
  assert.equal(matchInventory(rows, "   ").length, 3);
  assert.deepEqual(
    matchInventory(rows, "FIX").map((row) => row.name),
    ["fix/auth"],
  );
  assert.deepEqual(
    matchInventory(rows, "/TMP/").map((row) => row.name),
    ["experiment"],
  );
  assert.deepEqual(matchInventory(rows, "nomatch"), []);
});

test("a keyboard target survives ranking changes without falling back to another row", () => {
  const tree = { path: "/checkout", branch: "refs/heads/feature/search", head: "abc" };
  const original = inventoryRows([tree])[0];
  const key = inventoryRowKey(original);
  const refreshed = inventoryRows([{ ...tree, head: "def" }], {
    default_branch: null, origin_url: null, remote_branch_count: 0, remote_branches: [],
    branches: [{ ref_name: "refs/heads/search", head: "abc", author: "", subject: "", commit_date: 1, upstream: null, ahead: null, behind: null, merged: false }],
  });
  const matches = matchInventory(refreshed, "search");
  assert.equal(matches.findIndex(row => inventoryRowKey(row) === key), 1);
  assert.notEqual(inventoryRowKey(matches[0]), key);
  assert.notEqual(inventoryRowKey(inventoryRows([{ ...tree, branch: "refs/heads/search" }])[0]), key);
});

test("pinned surfaces sort by pinned_at and unpinned rows stay out", () => {
  const rows = [
    row({ kind: "branch", identityKey: "refs/heads/plain" }),
    row({ kind: "branch", identityKey: "refs/heads/gone-unpinned", gone: true, startRef: "sha" }),
    row({ kind: "worktree", identityKey: "/tmp/b", label: "b", pinnedAt: 5 }),
    row({ kind: "worktree", identityKey: "/tmp/a", label: "a", pinnedAt: 9 }),
    row({ kind: "branch", identityKey: "refs/heads/gone-pinned", gone: true, startRef: "sha", pinnedAt: 1 }),
  ];
  assert.deepEqual(
    pinnedSurfaces(rows).map((surface) => surface.label),
    ["a", "b", "refs/heads/gone-pinned"],
  );
});

test("surface rows carry pin state from the pin index and gone rows keep their own", () => {
  const rows = surfaceRows(
    [
      { path: "C:/repos/demo-wt", branch: "refs/heads/demo-wt", head: "sha" },
      { path: "/tmp/plain", branch: "refs/heads/plain", head: "sha" },
    ],
    ["refs/heads/pinned-branch", "refs/heads/loose"],
    [goneSurface({ identity_key: "/tmp/gone-wt", kind: "worktree", label: "", pinned_at: 3 })],
    [
      { kind: "worktree", identity_key: "C:\\repos\\demo-wt", pinned_at: 7 },
      { kind: "branch", identity_key: "refs/heads/pinned-branch", pinned_at: 2 },
    ],
  );
  const byIdentity = new Map(rows.map((surface) => [surface.identityKey, surface]));
  assert.equal(byIdentity.get("C:/repos/demo-wt")?.pinnedAt, 7);
  assert.equal(byIdentity.get("/tmp/plain")?.pinnedAt, null);
  assert.equal(byIdentity.get("refs/heads/pinned-branch")?.pinnedAt, 2);
  assert.equal(byIdentity.get("refs/heads/loose")?.pinnedAt, null);
  const goneRow = byIdentity.get("/tmp/gone-wt");
  assert.equal(goneRow?.pinnedAt, 3);
  assert.equal(goneRow?.gone, true);
  // A gone worktree reads as its worktree folder name even when the
  // recorded label is the branch name.
  assert.equal(goneRow?.label, "gone-wt");
});

test("remote branch rows read as origin/name and gone labels stay short", () => {
  const rows = surfaceRows([], ["refs/remotes/origin/feature"], [], []);
  assert.equal(rows[0].label, "origin/feature");
  const goneRemote = surfaceRows([], [], [
    goneSurface({ identity_key: "refs/remotes/origin/old", label: "refs/remotes/origin/old" }),
  ], [])[0];
  assert.equal(goneRemote.label, "origin/old");
});

test("worktree keys normalize Windows separators while keeping POSIX backslashes distinct", () => {
  assert.equal(worktreeKey("C:\\repos\\demo"), worktreeKey("C:/repos/demo"));
  assert.equal(worktreeKey("\\\\?\\C:\\repos\\demo"), worktreeKey("C:/repos/demo"));
  assert.equal(worktreeKey("\\\\server\\share\\demo"), "//server/share/demo");
  assert.equal(worktreeKey("\\\\server\\share\\demo"), worktreeKey("//server/share/demo"));
  assert.equal(worktreeKey("/tmp/repo"), "/tmp/repo");
  assert.equal(worktreeKey("/tmp/a\\b"), "/tmp/a\\b");
  assert.notEqual(worktreeKey("/tmp/a\\b"), worktreeKey("/tmp/a/b"));
});

test("open-on-disk root prefers the owning checkout and falls back to the repo", () => {
  const worktrees = [worktreeTarget.worktree, { path: "/wt/other", branch: "refs/heads/other", head: "sha" }];
  assert.equal(reviewFileRoot(worktreeTarget, changedFile("M"), worktrees, "/repo"), "/wt/demo");
  assert.equal(reviewFileRoot(worktreeTarget, changedFile("D"), worktrees, "/repo"), "/wt/demo");
  assert.equal(reviewFileRoot(refTarget, changedFile("M"), worktrees, "/repo"), "/repo");
  const checkedOutRef: ReviewTarget = { kind: "ref", name: "refs/heads/demo" };
  assert.equal(reviewFileRoot(checkedOutRef, changedFile("M"), worktrees, "/repo"), "/wt/demo");
  assert.equal(reviewFileRoot(commitTarget, changedFile("M"), worktrees, "/repo"), "/repo");
  assert.equal(reviewFileRoot(worktreeTarget, null, worktrees, "/repo"), null);
});
