import { test } from "node:test";
import assert from "node:assert/strict";
import type { DiffLine } from "./diff.ts";
import type { ReviewIdentity } from "./navigation.ts";
import {
  anchorLabel,
  canonicalBaseSha,
  commentFocusKey,
  commentJumpTarget,
  commentThreads,
  degradedReviewKey,
  draftFromSelection,
  exportThreadsMarkdown,
  filterThreadsByAuthor,
  formatCommentForCopy,
  formatThreadForCopy,
  inlinePlacement,
  lineContent,
  logicalSide,
  nextCommentAnchorNonce,
  quoteExcerpt,
  reconcilePatchPendingAnchor,
  resolvePatchAnchorJump,
  resolvePendingCommentJump,
  reviewKeyId,
  reviewKeyOf,
  runCommentAction,
  shouldClearPendingComment,
  toPatchLines,
  type ReviewComment,
} from "./comments.ts";

function line(text: string, oldLine: number | null = null, newLine: number | null = null): DiffLine {
  return { text, oldLine, newLine };
}

function comment(overrides: Partial<ReviewComment> & { id: number; parent_id: number | null }): ReviewComment {
  return {
    review_id: 1,
    author_kind: "human",
    author_name: "you",
    author_model: null,
    body: "body",
    file_path: null,
    side: null,
    start_line: null,
    end_line: null,
    anchor_hash: null,
    snippet: null,
    severity: null,
    submission_id: null,
    resolved_at: null,
    edited_at: null,
    created_at: 1,
    ...overrides,
  };
}

const identity: ReviewIdentity = {
  repoPath: "/repo",
  base: "refs/heads/main",
  target: { kind: "worktree", worktree: { path: "/repo-wt", branch: "refs/heads/feature", head: "sha" } },
  scope: "all",
  reversed: false,
};

test("line content strips the unified diff marker", () => {
  assert.equal(lineContent("+added"), "added");
  assert.equal(lineContent("-removed"), "removed");
  assert.equal(lineContent(" kept"), "kept");
  assert.equal(lineContent("\\ No newline at end of file"), "\\ No newline at end of file");
});

test("patch line conversion strips markers and keeps logical numbers", () => {
  const lines = [line(" context", 3, 7), line("-gone", 4, null), line("+new", null, 8)];
  assert.deepEqual(toPatchLines(lines, false), [
    { text: "context", old_line: 3, new_line: 7 },
    { text: "gone", old_line: 4, new_line: null },
    { text: "new", old_line: null, new_line: 8 },
  ]);
});

test("patch line conversion swaps old and new fields when reversed", () => {
  const lines = [line("-gone", 4, null), line("+new", null, 8), line(" context", 3, 7)];
  assert.deepEqual(toPatchLines(lines, true), [
    { text: "gone", old_line: null, new_line: 4 },
    { text: "new", old_line: 8, new_line: null },
    { text: "context", old_line: 7, new_line: 3 },
  ]);
});

test("review keys use resolved shas and the worktree path for targets", () => {
  const index = { base_sha: "b".repeat(40), target_sha: "t".repeat(40) };
  assert.deepEqual(reviewKeyOf(identity, index), { repoPath: "/repo", baseSha: index.base_sha, targetKey: "/repo-wt", targetKind: "worktree" });
  const commit = { ...identity, target: { kind: "commit", sha: "c".repeat(40), parents: [], defaultBaseAncestor: false } as ReviewIdentity["target"] };
  assert.deepEqual(reviewKeyOf(commit, index), { repoPath: "/repo", baseSha: index.base_sha, targetKey: index.target_sha, targetKind: "head" });
  assert.equal(reviewKeyOf(identity, { base_sha: "", target_sha: "" }), null);
  // A stand-in target sessions on the stored identity it reopens.
  const standIn = { ...commit, recordedKey: { targetKey: "/repo-wt", targetKind: "worktree" as const } };
  assert.deepEqual(reviewKeyOf(standIn, index), { repoPath: "/repo", baseSha: index.base_sha, targetKey: "/repo-wt", targetKind: "worktree" });
});

test("canonical base collapses the empty-tree spellings in any case", () => {
  assert.equal(canonicalBaseSha("empty-tree"), "empty-tree");
  assert.equal(canonicalBaseSha("4b825dc642cb6eb9a060e54bf8d69288fbee4904"), "empty-tree");
  assert.equal(canonicalBaseSha("6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321"), "empty-tree");
  // Uppercase echoes collapse too, mirroring the Rust canonicalizer.
  assert.equal(canonicalBaseSha("4B825DC642CB6EB9A060E54BF8D69288FBEE4904"), "empty-tree");
  assert.equal(canonicalBaseSha("6EF19B41225C5369F1C104D45D8D85EFA9B057B53B14B4B9B939DD74DECC5321"), "empty-tree");
  // Everything else passes through untouched.
  assert.equal(canonicalBaseSha("main"), "main");
  assert.equal(canonicalBaseSha("ABCDEF0"), "ABCDEF0");
});

test("degraded keys come from the identity's recorded refs", () => {
  const recordedBase = "b".repeat(40);
  // A worktree target keys by path, whatever its recorded head is.
  assert.deepEqual(degradedReviewKey({ ...identity, base: recordedBase }), { repoPath: "/repo", baseSha: recordedBase, targetKey: "/repo-wt", targetKind: "worktree" });
  const commit = { ...identity, base: recordedBase, target: { kind: "commit", sha: "c".repeat(40), parents: [], defaultBaseAncestor: false } as ReviewIdentity["target"] };
  assert.deepEqual(degradedReviewKey(commit), { repoPath: "/repo", baseSha: recordedBase, targetKey: "c".repeat(40), targetKind: "head" });
  // A stand-in target keys by its stored identity.
  assert.deepEqual(degradedReviewKey({ ...commit, recordedKey: { targetKey: "/repo-wt", targetKind: "worktree" } }), { repoPath: "/repo", baseSha: recordedBase, targetKey: "/repo-wt", targetKind: "worktree" });
  // Symbolic bases and abbreviated shas have no stored key; ref targets never do.
  assert.equal(degradedReviewKey(identity), null);
  assert.equal(degradedReviewKey({ ...identity, base: "abc123" }), null);
  assert.equal(degradedReviewKey({ ...identity, base: recordedBase, target: { kind: "commit", sha: "abc123", parents: [], defaultBaseAncestor: false } as ReviewIdentity["target"] }), null);
  assert.equal(degradedReviewKey({ ...identity, base: recordedBase, target: { kind: "ref", name: "refs/remotes/origin/feature" } }), null);
});

test("degraded keys come from the identity's recorded refs", () => {
  const recordedBase = "b".repeat(40);
  // A worktree target keys by path, whatever its recorded head is.
  assert.deepEqual(degradedReviewKey({ ...identity, base: recordedBase }), { repoPath: "/repo", baseSha: recordedBase, targetKey: "/repo-wt", targetKind: "worktree" });
  const commit = { ...identity, base: recordedBase, target: { kind: "commit", sha: "c".repeat(40), parents: [], defaultBaseAncestor: false } as ReviewIdentity["target"] };
  assert.deepEqual(degradedReviewKey(commit), { repoPath: "/repo", baseSha: recordedBase, targetKey: "c".repeat(40), targetKind: "head" });
  // Symbolic bases and abbreviated shas have no stored key; ref targets never do.
  assert.equal(degradedReviewKey(identity), null);
  assert.equal(degradedReviewKey({ ...identity, base: "abc123" }), null);
  assert.equal(degradedReviewKey({ ...identity, base: recordedBase, target: { kind: "commit", sha: "abc123", parents: [], defaultBaseAncestor: false } as ReviewIdentity["target"] }), null);
  assert.equal(degradedReviewKey({ ...identity, base: recordedBase, target: { kind: "ref", name: "refs/remotes/origin/feature" } }), null);
});

test("degraded keys accept the empty-tree spellings for all-files surfaces", () => {
  // Canvas documents pin at the reserved literal; the stored row keys on it
  // directly, and a computed hash spelling lands on the same row.
  const allFiles = { ...identity, base: "empty-tree", target: { kind: "commit", sha: "c".repeat(40), parents: [], defaultBaseAncestor: false } as ReviewIdentity["target"], recordedKey: { targetKey: "c".repeat(40), targetKind: "head" as const } };
  assert.deepEqual(degradedReviewKey(allFiles), { repoPath: "/repo", baseSha: "empty-tree", targetKey: "c".repeat(40), targetKind: "head" });
  const byHash = degradedReviewKey({ ...allFiles, base: "4b825dc642cb6eb9a060e54bf8d69288fbee4904" });
  assert.equal(byHash?.baseSha, "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
});

test("logical side flips only under reversal", () => {
  assert.equal(logicalSide("LEFT", false), "LEFT");
  assert.equal(logicalSide("RIGHT", false), "RIGHT");
  assert.equal(logicalSide("LEFT", true), "RIGHT");
  assert.equal(logicalSide("RIGHT", true), "LEFT");
});

test("drafts come from a row selection with markers stripped", () => {
  const lines = [line(" one", 1, 1), line("-two", 2, null), line("+deux", null, 2), line(" three", 3, 3)];
  const draft = draftFromSelection({ displaySide: "LEFT", start: 2, end: 3 }, lines, false, "file.txt");
  assert.deepEqual(draft, {
    body: "",
    severity: null,
    file_path: "file.txt",
    side: "LEFT",
    start_line: 2,
    end_line: 3,
    lines: ["two", "three"],
  });
});

test("draft selection normalizes inverted ranges and ignores other sides", () => {
  const lines = [line("+a", null, 1), line("+b", null, 2), line("+c", null, 3)];
  const draft = draftFromSelection({ displaySide: "RIGHT", start: 3, end: 1 }, lines, false, "f");
  assert.equal(draft?.side, "RIGHT");
  assert.equal(draft?.start_line, 1);
  assert.equal(draft?.end_line, 3);
  assert.deepEqual(draft?.lines, ["a", "b", "c"]);
});

test("reversed drafts flip the side but keep the selection numbers", () => {
  // Under reversal the display row parsed as (old 4, new 1) carries logical
  // numbers 1 (new side); the draft flips LEFT to RIGHT and keeps numbers.
  const lines = [line("-two", 4, null)];
  const draft = draftFromSelection({ displaySide: "LEFT", start: 4, end: 4 }, lines, true, "f");
  assert.equal(draft?.side, "RIGHT");
  assert.deepEqual(draft?.lines, ["two"]);
  assert.equal(draft?.start_line, 4);
});

test("drafts without selectable rows are null", () => {
  const lines = [line("\\ No newline at end of file")];
  assert.equal(draftFromSelection({ displaySide: "LEFT", start: 1, end: 2 }, lines, false, "f"), null);
});

test("threads pair roots with flat replies in post order", () => {
  const root = comment({ id: 2, parent_id: null, created_at: 5 });
  const lateRoot = comment({ id: 1, parent_id: null, created_at: 9 });
  const reply = comment({ id: 3, parent_id: 2, created_at: 6 });
  const nested = comment({ id: 4, parent_id: 3, created_at: 7 });
  const threads = commentThreads([nested, reply, lateRoot, root]);
  assert.deepEqual(threads.map((thread) => thread.comment.id), [2, 1]);
  assert.deepEqual(threads[0].replies.map((reply) => reply.id), [3]);
  // A reply of a reply is orphaned in the flat model, never nested.
  assert.deepEqual(threads[1].replies, []);
});

test("author filters keep whole threads of matching roots", () => {
  const human = comment({ id: 1, parent_id: null, author_kind: "human" });
  const agent = comment({ id: 2, parent_id: null, author_kind: "agent" });
  const agentReply = comment({ id: 3, parent_id: 2, author_kind: "agent" });
  const threads = commentThreads([human, agent, agentReply]);
  assert.equal(filterThreadsByAuthor(threads, "all").length, 2);
  assert.deepEqual(filterThreadsByAuthor(threads, "human").map((thread) => thread.comment.id), [1]);
  const agentThreads = filterThreadsByAuthor(threads, "agent");
  assert.deepEqual(agentThreads.map((thread) => thread.comment.id), [2]);
  assert.deepEqual(agentThreads[0].replies.map((reply) => reply.id), [3]);
});

test("inline placement follows statuses and flips under reversal", () => {
  const anchored = comment({ id: 1, parent_id: null, file_path: "f", side: "LEFT", start_line: 4, end_line: 6 });
  assert.deepEqual(inlinePlacement(anchored, null, false), { side: "LEFT", line: 6, state: "current" });
  assert.deepEqual(inlinePlacement(anchored, { comment_id: 1, state: "current", moved_line: null }, true), { side: "RIGHT", line: 6, state: "current" });
  assert.deepEqual(inlinePlacement(anchored, { comment_id: 1, state: "moved", moved_line: 9 }, false), { side: "LEFT", line: 9, state: "moved" });
  assert.equal(inlinePlacement(anchored, { comment_id: 1, state: "outdated", moved_line: null }, false), null);
  const reviewLevel = comment({ id: 2, parent_id: null });
  assert.equal(inlinePlacement(reviewLevel, null, false), null);
  const fileLevel = comment({ id: 3, parent_id: null, file_path: "f" });
  assert.equal(inlinePlacement(fileLevel, null, false), null);
});

test("jump targets follow placements and fall back for outdated anchors", () => {
  const anchored = comment({ id: 1, parent_id: null, file_path: "f", side: "LEFT", start_line: 4, end_line: 6 });
  assert.deepEqual(commentJumpTarget(anchored, null, false), { side: "LEFT", line: 6 });
  assert.deepEqual(commentJumpTarget(anchored, { comment_id: 1, state: "current", moved_line: null }, true), { side: "RIGHT", line: 6 });
  assert.deepEqual(commentJumpTarget(anchored, { comment_id: 1, state: "moved", moved_line: 9 }, false), { side: "LEFT", line: 9 });
  // An outdated anchor aims at its recorded row; whether it still renders
  // is the pane's call.
  assert.deepEqual(commentJumpTarget(anchored, { comment_id: 1, state: "outdated", moved_line: null }, false), { side: "LEFT", line: 6 });
  const single = comment({ id: 2, parent_id: null, file_path: "f", side: "RIGHT", start_line: 12, end_line: null });
  assert.deepEqual(commentJumpTarget(single, null, false), { side: "RIGHT", line: 12 });
  assert.equal(commentJumpTarget(comment({ id: 3, parent_id: null }), null, false), null);
  assert.equal(commentJumpTarget(comment({ id: 4, parent_id: null, file_path: "f" }), null, false), null);
});

test("quoteExcerpt block-quotes selected text and drops trailing blanks", () => {
  assert.equal(quoteExcerpt("part of a line"), "> part of a line\n\n");
  assert.equal(quoteExcerpt("two\nlines\r\n\n"), "> two\n> lines\n\n");
  assert.equal(quoteExcerpt(""), "");
  assert.equal(quoteExcerpt("  \n"), "");
});

test("anchor labels use display sides and collapse single-line ranges", () => {
  assert.equal(anchorLabel({ file_path: "f", side: "LEFT", start_line: 3, end_line: 3 }), "f L3");
  assert.equal(anchorLabel({ file_path: "f", side: "RIGHT", start_line: 3, end_line: 5 }), "f R3-5");
  assert.equal(anchorLabel({ file_path: "f", side: "LEFT", start_line: 3, end_line: 5 }, true), "f R3-5");
  assert.equal(anchorLabel({ file_path: "f", side: null, start_line: null, end_line: null }), "f");
  assert.equal(anchorLabel({ file_path: null, side: null, start_line: null, end_line: null }), "review");
});

test("comment copy keeps author, severity, anchor, and body context", () => {
  const body = formatCommentForCopy(comment({ id: 1, parent_id: null, author_name: "you", severity: "P1", file_path: "f.ts", side: "RIGHT", start_line: 3, end_line: 5, body: "line **one**\nline two" }));
  assert.equal(body, "**you** (P1) on f.ts R3-5:\n\nline **one**\nline two\n");
  const agent = formatCommentForCopy(comment({ id: 2, parent_id: null, author_kind: "agent", author_name: "agent-x", author_model: "model-1", body: "hi" }));
  assert.equal(agent, "**agent-x (model-1)** on review:\n\nhi\n");
});

test("thread copy quotes replies under the root", () => {
  const root = comment({ id: 1, parent_id: null, body: "root" });
  const reply = comment({ id: 2, parent_id: 1, author_name: "agent", body: "first\nsecond" });
  assert.equal(formatThreadForCopy({ comment: root, replies: [reply] }), "**you** on review:\n\nroot\n\n> **agent**:\n> \n> first\n> second\n");
});

test("export numbers threads and counts open ones", () => {
  const open = comment({ id: 1, parent_id: null, file_path: "a.ts", side: "RIGHT", start_line: 2, severity: "P0", created_at: 1000, body: "first" });
  const resolved = comment({ id: 2, parent_id: null, resolved_at: 2000, created_at: 1500, body: "done" });
  const text = exportThreadsMarkdown([{ comment: open, replies: [] }, { comment: resolved, replies: [] }]);
  assert.ok(text.startsWith("## Review comments: 2 threads, 1 open\n"));
  assert.ok(text.includes("### 1. a.ts R2, open, P0"));
  assert.ok(text.includes("### 2. review, resolved"));
  assert.equal(exportThreadsMarkdown([]), "No comments.\n");
});

test("runCommentAction toggles busy, clears errors, and runs onSuccess on resolve", async () => {
  const busyStates: boolean[] = [];
  const errors: string[] = [];
  let succeeded = 0;
  const ok = await runCommentAction(async () => {}, {
    setBusy: (busy) => busyStates.push(busy),
    setError: (message) => errors.push(message),
    onSuccess: () => { succeeded += 1; },
  });
  assert.equal(ok, true);
  assert.equal(succeeded, 1);
  assert.deepEqual(busyStates, [true, false]);
  assert.deepEqual(errors, [""]);
});

test("runCommentAction surfaces formatted errors and skips onSuccess on rejection", async () => {
  const busyStates: boolean[] = [];
  const errors: string[] = [];
  let succeeded = 0;
  const ok = await runCommentAction(
    async () => { throw { code: "persistence", message: "db locked" }; },
    {
      setBusy: (busy) => busyStates.push(busy),
      setError: (message) => errors.push(message),
      onSuccess: () => { succeeded += 1; },
    },
  );
  assert.equal(ok, false);
  assert.equal(succeeded, 0);
  assert.deepEqual(busyStates, [true, false]);
  assert.deepEqual(errors, ["", "Repository storage is unavailable."]);
});

test("resolvePatchAnchorJump lets newer external jumps supersede comment anchors without nonce collision", () => {
  const commentNonce1 = nextCommentAnchorNonce(0);
  const commentNonce2 = nextCommentAnchorNonce(commentNonce1);
  assert.equal(commentNonce1, -1);
  assert.equal(commentNonce2, -2);

  // Initial comment anchor wins when no external jump exists.
  const commentJump1 = {
    jump: { filePath: "src/a.ts", side: "RIGHT" as const, line: 10, nonce: commentNonce1 },
    externalNonce: null,
  };
  assert.deepEqual(resolvePatchAnchorJump(commentJump1, null, "src/a.ts"), commentJump1.jump);

  // A subsequent deep-link or Canvas external jump supersedes the prior comment
  // anchor immediately, even before any effect clears comment state.
  const deepLinkJump = { filePath: "src/b.ts", line: 42, view: "file" as const, nonce: 1001 };
  // Before selectedFile switches to src/b.ts, stale comment anchor must not shadow it.
  assert.equal(resolvePatchAnchorJump(commentJump1, deepLinkJump, "src/a.ts"), null);
  // Once src/b.ts is selected, the deep-link jump lands with view="file".
  assert.deepEqual(resolvePatchAnchorJump(commentJump1, deepLinkJump, "src/b.ts"), {
    filePath: "src/b.ts",
    side: "RIGHT",
    line: 42,
    view: "file",
    nonce: 1001,
  });

  // A later comment anchor click while deepLinkJump (nonce 1001) is still held
  // wins over that older external jump and uses a distinct negative nonce.
  const commentJump2 = {
    jump: { filePath: "src/a.ts", side: "LEFT" as const, line: 7, nonce: commentNonce2 },
    externalNonce: deepLinkJump.nonce,
  };
  assert.deepEqual(resolvePatchAnchorJump(commentJump2, deepLinkJump, "src/a.ts"), commentJump2.jump);
  assert.notEqual(commentJump2.jump.nonce, deepLinkJump.nonce);

  // Another external jump with a newer nonce supersedes commentJump2 again.
  const canvasJump = { filePath: "src/a.ts", line: 99, nonce: 1002 };
  assert.deepEqual(resolvePatchAnchorJump(commentJump2, canvasJump, "src/a.ts"), {
    filePath: "src/a.ts",
    side: "RIGHT",
    line: 99,
    view: undefined,
    nonce: 1002,
  });
});

test("resolvePendingCommentJump waits for target file statuses and jumps to moved_line", () => {
  const targetComment = comment({
    id: 10,
    parent_id: null,
    file_path: "src/b.ts",
    side: "RIGHT",
    start_line: 5,
    end_line: 5,
  });
  const pending = { comment: targetComment, nonce: -1, externalNonce: null };
  const movedStatuses = { 10: { comment_id: 10, state: "moved" as const, moved_line: 27 } };

  // Still on previous file.
  assert.equal(resolvePendingCommentJump(pending, {}, "src/a.ts", null, "src/a.ts", false), null);
  // Switched to target file, but anchor matching is still in flight or holds previous file.
  assert.equal(resolvePendingCommentJump(pending, {}, null, null, "src/b.ts", false), null);
  assert.equal(resolvePendingCommentJump(pending, {}, "src/a.ts", null, "src/b.ts", false), null);

  // Target file statuses settled with moved_line.
  assert.deepEqual(resolvePendingCommentJump(pending, movedStatuses, "src/b.ts", null, "src/b.ts", false), {
    filePath: "src/b.ts",
    side: "RIGHT",
    line: 27,
    nonce: -1,
  });

  // Reversed layout flips display side while keeping moved_line.
  assert.deepEqual(resolvePendingCommentJump(pending, movedStatuses, "src/b.ts", null, "src/b.ts", true), {
    filePath: "src/b.ts",
    side: "LEFT",
    line: 27,
    nonce: -1,
  });

  // Settled with empty statuses (e.g. match error or empty patch) falls back to recorded line.
  assert.deepEqual(resolvePendingCommentJump(pending, {}, "src/b.ts", null, "src/b.ts", false), {
    filePath: "src/b.ts",
    side: "RIGHT",
    line: 5,
    nonce: -1,
  });

  // Callers without live anchor matching (statusesFilePath === undefined) resolve immediately.
  assert.deepEqual(resolvePendingCommentJump(pending, {}, undefined, null, "src/b.ts", false), {
    filePath: "src/b.ts",
    side: "RIGHT",
    line: 5,
    nonce: -1,
  });
});

test("resolvePendingCommentJump never replays superseded external jumps while waiting and yields to newer ones", () => {
  const targetComment = comment({
    id: 11,
    parent_id: null,
    file_path: "src/b.ts",
    side: "LEFT",
    start_line: 8,
    end_line: 8,
  });
  const olderExternal = { filePath: "src/a.ts", line: 12, nonce: 1001 };
  const pending = { comment: targetComment, nonce: -2, externalNonce: olderExternal.nonce };

  // While still on src/a.ts or waiting for src/b.ts statuses, never replay olderExternal.
  assert.equal(resolvePendingCommentJump(pending, {}, "src/a.ts", olderExternal, "src/a.ts", false), null);
  assert.equal(resolvePendingCommentJump(pending, {}, null, olderExternal, "src/b.ts", false), null);

  // Once src/b.ts settles, the pending comment jump lands.
  assert.deepEqual(resolvePendingCommentJump(pending, {}, "src/b.ts", olderExternal, "src/b.ts", false), {
    filePath: "src/b.ts",
    side: "LEFT",
    line: 8,
    nonce: -2,
  });

  // A newer external jump supersedes the waiting comment anchor immediately.
  const newerExternal = { filePath: "src/c.ts", line: 88, view: "file" as const, nonce: 1002 };
  assert.equal(resolvePendingCommentJump(pending, {}, null, newerExternal, "src/b.ts", false), null);
  assert.deepEqual(resolvePendingCommentJump(pending, {}, null, newerExternal, "src/c.ts", false), {
    filePath: "src/c.ts",
    side: "RIGHT",
    line: 88,
    view: "file",
    nonce: 1002,
  });
});

test("shouldClearPendingComment cancels pending anchors on review switches and manual navigation away", () => {
  const pending = {
    comment: comment({ id: 20, parent_id: null, file_path: "src/b.ts", side: "RIGHT", start_line: 12 }),
    nonce: -1,
    externalNonce: null,
  };
  const keyA = reviewKeyId({ repoPath: "/repo", baseSha: "aaa", targetKey: "/wt-a", targetKind: "worktree" }, "local");
  const keyB = reviewKeyId({ repoPath: "/repo", baseSha: "bbb", targetKey: "/wt-b", targetKind: "worktree" }, "local");

  // Switching to the pending anchor's target file keeps the jump armed.
  assert.equal(shouldClearPendingComment(pending, keyA, keyA, "src/a.ts", "src/b.ts"), false);
  // Staying on the same file and review keeps the jump armed.
  assert.equal(shouldClearPendingComment(pending, keyA, keyA, "src/b.ts", "src/b.ts"), false);
  // Manually selecting another file cancels the pending jump so it never replays later.
  assert.equal(shouldClearPendingComment(pending, keyA, keyA, "src/b.ts", "src/c.ts"), true);
  assert.equal(shouldClearPendingComment(pending, keyA, keyA, "src/a.ts", "src/c.ts"), true);
  assert.equal(shouldClearPendingComment(pending, keyA, keyA, "src/b.ts", null), true);
  // Switching reviews cancels any pending jump even if the file path matches.
  assert.equal(shouldClearPendingComment(pending, keyA, keyB, "src/b.ts", "src/b.ts"), true);
  assert.equal(shouldClearPendingComment(null, keyA, keyB, "src/a.ts", "src/c.ts"), false);
});

test("commentFocusKey isolates identical numeric focusedCommentId values across reviews and sources", () => {
  const localReview = reviewKeyId({ repoPath: "/repo", baseSha: "aaa", targetKey: "/wt", targetKind: "worktree" }, "local");
  const remoteReview = reviewKeyId({ repoPath: "/repo", baseSha: "aaa", targetKey: "/wt", targetKind: "worktree" }, "remote:1");
  const otherBranch = reviewKeyId({ repoPath: "/repo", baseSha: "bbb", targetKey: "/wt-2", targetKind: "worktree" }, "local");

  assert.equal(commentFocusKey(localReview, null), null);
  assert.notEqual(commentFocusKey(localReview, 5), commentFocusKey(remoteReview, 5));
  assert.notEqual(commentFocusKey(localReview, 5), commentFocusKey(otherBranch, 5));
  assert.equal(commentFocusKey(localReview, 5), commentFocusKey(localReview, 5));
});

test("draftFromSelection returns null when a selection no longer matches a changed or reversed patch", () => {
  const reversedOrChangedLines = [line("-removed", 10, null), line("+added", null, 2)];
  assert.equal(draftFromSelection({ displaySide: "RIGHT", start: 10, end: 12 }, reversedOrChangedLines, true, "f.ts"), null);
});

test("reconcilePatchPendingAnchor preserves a pending anchor across transient patch-load status handoff and refreshes moved lines", () => {
  const keyA = reviewKeyId({ repoPath: "/repo", baseSha: "aaa", targetKey: "/wt-a", targetKind: "worktree" }, "local");
  const initialJump = { filePath: "src/b.ts", side: "RIGHT" as const, line: 5, nonce: -1 };
  const movedJump = { filePath: "src/b.ts", side: "RIGHT" as const, line: 27, nonce: -1 };

  // Cross-file jump arrives while patch lines are still empty (statusesFilePath = "src/b.ts").
  const latched = reconcilePatchPendingAnchor(
    { pending: null, consumedNonce: 0, scopeKey: keyA },
    initialJump,
    "src/b.ts",
    keyA,
    "src/b.ts",
  );
  assert.deepEqual(latched.activated, initialJump);
  assert.deepEqual(latched.state, { pending: initialJump, consumedNonce: -1, scopeKey: keyA });

  // Patch finishes loading and match_comment_anchors transiently sets statusesFilePath = null,
  // flipping anchorJump to null on the same file and review. Pending anchor must survive.
  const duringMatch = reconcilePatchPendingAnchor(
    latched.state,
    null,
    "src/b.ts",
    keyA,
    null,
  );
  assert.equal(duringMatch.activated, null);
  assert.deepEqual(duringMatch.state, { pending: initialJump, consumedNonce: -1, scopeKey: keyA });

  // Anchor matching settles with moved_line: 27 under the same nonce; pending target updates
  // without re-activating the view switch.
  const settled = reconcilePatchPendingAnchor(
    duringMatch.state,
    movedJump,
    "src/b.ts",
    keyA,
    "src/b.ts",
  );
  assert.equal(settled.activated, null);
  assert.deepEqual(settled.state, { pending: movedJump, consumedNonce: -1, scopeKey: keyA });

  // Once the pane scrolls and clears pending to null, the same nonce must never re-arm.
  const afterScroll = reconcilePatchPendingAnchor(
    { ...settled.state, pending: null },
    movedJump,
    "src/b.ts",
    keyA,
    "src/b.ts",
  );
  assert.equal(afterScroll.activated, null);
  assert.equal(afterScroll.state.pending, null);
});

test("reconcilePatchPendingAnchor clears latched anchors on file navigation, review switch, and producer cancellation", () => {
  const keyA = reviewKeyId({ repoPath: "/repo", baseSha: "aaa", targetKey: "/wt-a", targetKind: "worktree" }, "local");
  const keyB = reviewKeyId({ repoPath: "/repo", baseSha: "bbb", targetKey: "/wt-b", targetKind: "worktree" }, "local");
  const leftAnchor = { filePath: "src/b.ts", side: "LEFT" as const, line: 15, nonce: -1 };

  const latched = reconcilePatchPendingAnchor(
    { pending: null, consumedNonce: 0, scopeKey: keyA },
    leftAnchor,
    "src/b.ts",
    keyA,
    "src/b.ts",
  );
  assert.deepEqual(latched.state.pending, leftAnchor);

  // Navigating away to another file clears the latched anchor immediately, even while the
  // new file's statuses are still loading (statusesFilePath = null).
  const navigatedAway = reconcilePatchPendingAnchor(
    latched.state,
    null,
    "src/c.ts",
    keyA,
    null,
  );
  assert.equal(navigatedAway.state.pending, null);
  assert.equal(navigatedAway.state.consumedNonce, -1);

  // Returning to src/b.ts later must keep pending cleared so expanding a gap cannot replay it.
  const returnedToB = reconcilePatchPendingAnchor(
    navigatedAway.state,
    null,
    "src/b.ts",
    keyA,
    "src/b.ts",
  );
  assert.equal(returnedToB.state.pending, null);

  // Switching reviews clears the latched anchor even when the same file path stays selected
  // and the new review's statuses are still loading.
  const switchedReview = reconcilePatchPendingAnchor(
    latched.state,
    null,
    "src/b.ts",
    keyB,
    null,
  );
  assert.equal(switchedReview.state.pending, null);
  assert.equal(switchedReview.state.scopeKey, keyB);

  // Producer cancellation on the same file once statuses are settled (or unused) also clears it.
  const canceledSettled = reconcilePatchPendingAnchor(
    latched.state,
    null,
    "src/b.ts",
    keyA,
    "src/b.ts",
  );
  assert.equal(canceledSettled.state.pending, null);

  const canceledNoStatuses = reconcilePatchPendingAnchor(
    latched.state,
    null,
    "src/b.ts",
    keyA,
    undefined,
  );
  assert.equal(canceledNoStatuses.state.pending, null);

  // A subsequent fresh click with a new nonce still activates normally.
  const freshClick = { filePath: "src/b.ts", side: "LEFT" as const, line: 15, nonce: -2 };
  const reactivated = reconcilePatchPendingAnchor(
    returnedToB.state,
    freshClick,
    "src/b.ts",
    keyA,
    "src/b.ts",
  );
  assert.deepEqual(reactivated.activated, freshClick);
  assert.deepEqual(reactivated.state.pending, freshClick);
  assert.equal(reactivated.state.consumedNonce, -2);
});
