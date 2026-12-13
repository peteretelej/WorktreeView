import type { DiffLine } from "./diff.ts";
import { errorMessage } from "./format.ts";
import type { ReviewIdentity } from "./navigation.ts";

// Mirrors of the serde types behind the comment IPC commands. Anchors are
// logical (unreversed): LEFT is the old side of the unreversed diff, and
// line numbers refer to that unreversed numbering regardless of layout.
export type CommentSide = "LEFT" | "RIGHT";
export type DisplaySide = CommentSide;
export type CommentSeverity = "P0" | "P1" | "P2" | "P3";
export type ReviewComment = {
  id: number;
  review_id: number;
  parent_id: number | null;
  author_kind: "human" | "agent";
  author_name: string;
  author_model: string | null;
  body: string;
  file_path: string | null;
  side: CommentSide | null;
  start_line: number | null;
  end_line: number | null;
  anchor_hash: string | null;
  snippet: string | null;
  severity: CommentSeverity | null;
  submission_id: number | null;
  resolved_at: number | null;
  edited_at: number | null;
  created_at: number;
  // Canvas documents carry a kind slug ("walkthrough", "notes"); plain
  // conversation comments leave it absent.
  kind?: string | null;
};
export type CommentDraft = {
  body: string;
  severity: CommentSeverity | null;
  file_path: string | null;
  side: CommentSide | null;
  start_line: number | null;
  end_line: number | null;
  lines: string[];
};
// A stream-card anchor click, a portal-thread focus, or an external jump
// (deep link or Canvas code reference) lands the patch pane on one row;
// distinct nonces let repeated jumps to the same row retrigger.
export type AnchorJump = { filePath: string; side: DisplaySide; line: number; nonce: number; view?: "diff" | "file" };
export type ExternalAnchorJump = { filePath: string; line: number; nonce: number; view?: "diff" | "file" };
export type CommentAnchorJump = { jump: AnchorJump; externalNonce: number | null };
export type PendingCommentAnchor = { comment: ReviewComment; nonce: number; externalNonce: number | null };

// Comment-anchor jumps take strictly decreasing negative nonces so they never
// collide with positive external jump nonces in PatchPane's consumedAnchorRef.
export function nextCommentAnchorNonce(previous: number): number {
  return previous < 0 ? previous - 1 : -1;
}

// Resolves which jump source owns the patch pane on a given render. A comment
// anchor wins only while no newer external jump has arrived since it was
// triggered; any external jump with a new nonce supersedes it immediately.
export function resolvePatchAnchorJump(
  commentAnchor: CommentAnchorJump | null,
  externalJump: ExternalAnchorJump | null | undefined,
  selectedFilePath: string | null | undefined,
): AnchorJump | null {
  const externalNonce = externalJump?.nonce ?? null;
  if (commentAnchor && (externalNonce === null || commentAnchor.externalNonce === externalNonce)) {
    return commentAnchor.jump;
  }
  if (!externalJump || selectedFilePath !== externalJump.filePath) return null;
  return {
    filePath: externalJump.filePath,
    side: "RIGHT",
    line: externalJump.line,
    nonce: externalJump.nonce,
    view: externalJump.view,
  };
}

// Resolves a pending comment jump once the target file and its anchor statuses
// have settled, without replaying an older external jump while waiting.
export function resolvePendingCommentJump(
  pending: PendingCommentAnchor | null,
  statuses: Record<number, AnchorStatus>,
  statusesFilePath: string | null | undefined,
  externalJump: ExternalAnchorJump | null | undefined,
  selectedFilePath: string | null | undefined,
  reversed: boolean,
): AnchorJump | null {
  const externalNonce = externalJump?.nonce ?? null;
  if (pending !== null && (externalNonce === null || pending.externalNonce === externalNonce)) {
    if (pending.comment.file_path === null || selectedFilePath !== pending.comment.file_path) return null;
    if (statusesFilePath !== undefined && statusesFilePath !== pending.comment.file_path) return null;
    const target = commentJumpTarget(pending.comment, statuses[pending.comment.id] ?? null, reversed);
    if (!target) return null;
    return { filePath: pending.comment.file_path, side: target.side, line: target.line, nonce: pending.nonce };
  }
  return resolvePatchAnchorJump(null, externalJump, selectedFilePath);
}

export function reviewKeyId(key: ReviewKey | null, sourceKey?: string): string {
  if (!key) return "";
  return sourceKey !== undefined
    ? `${sourceKey}\0${key.repoPath}\0${key.baseSha}\0${key.targetKey}\0${key.targetKind}`
    : `${key.repoPath}\0${key.baseSha}\0${key.targetKey}\0${key.targetKind}`;
}

export function commentFocusKey(reviewScopeKey: string, focusedCommentId: number | null): string | null {
  return focusedCommentId === null ? null : `${reviewScopeKey}\0${focusedCommentId}`;
}

// A pending cross-file comment anchor is canceled if the active review changes
// or the user navigates to a different file after the anchor was armed.
export function shouldClearPendingComment(
  pending: PendingCommentAnchor | null,
  previousReviewKey: string,
  currentReviewKey: string,
  previousFilePath: string | null,
  currentFilePath: string | null,
): boolean {
  if (!pending) return false;
  if (previousReviewKey !== currentReviewKey) return true;
  if (previousFilePath !== currentFilePath && currentFilePath !== pending.comment.file_path) return true;
  return false;
}

export type PendingAnchorState = {
  pending: AnchorJump | null;
  consumedNonce: number;
  scopeKey: string;
};

// Reconciles PatchPane's latched pending anchor with the producer's current
// anchorJump, active file, review scope, and anchor-status readiness. Preserves
// a pending anchor across the transient match_comment_anchors load window on
// the same file (where statusesFilePath briefly becomes null), and clears it
// when the review changes, the user navigates away, or the producer cancels
// the jump once statuses settle.
export function reconcilePatchPendingAnchor(
  state: PendingAnchorState,
  anchorJump: AnchorJump | null | undefined,
  selectedFilePath: string | null,
  reviewScopeKey: string,
  statusesFilePath: string | null | undefined,
): { state: PendingAnchorState; activated: AnchorJump | null } {
  const scopeChanged = state.scopeKey !== reviewScopeKey;
  let pending = scopeChanged ? null : state.pending;

  if (pending && selectedFilePath !== pending.filePath) {
    pending = null;
  }

  if (!anchorJump || anchorJump.filePath !== selectedFilePath) {
    const awaitingStatuses = selectedFilePath !== null
      && statusesFilePath !== undefined
      && statusesFilePath !== selectedFilePath;
    if (!awaitingStatuses) {
      pending = null;
    }
    return {
      state: { pending, consumedNonce: state.consumedNonce, scopeKey: reviewScopeKey },
      activated: null,
    };
  }

  if (state.consumedNonce !== anchorJump.nonce) {
    return {
      state: { pending: anchorJump, consumedNonce: anchorJump.nonce, scopeKey: reviewScopeKey },
      activated: anchorJump,
    };
  }

  if (
    pending
    && pending.nonce === anchorJump.nonce
    && (pending.line !== anchorJump.line || pending.side !== anchorJump.side || pending.view !== anchorJump.view)
  ) {
    return {
      state: { pending: anchorJump, consumedNonce: state.consumedNonce, scopeKey: reviewScopeKey },
      activated: null,
    };
  }

  return {
    state: { pending, consumedNonce: state.consumedNonce, scopeKey: reviewScopeKey },
    activated: null,
  };
}
export type AnchorState = "current" | "moved" | "outdated";
export type AnchorStatus = { comment_id: number; state: AnchorState; moved_line: number | null };
// Marker-free patch line with logical line numbers, as match_comment_anchors
// expects: LEFT matches old_line, RIGHT matches new_line.
export type PatchLine = { text: string; old_line: number | null; new_line: number | null };
export type ReviewKey = { repoPath: string; baseSha: string; targetKey: string; targetKind: "worktree" | "head" };
export type ReviewIndexSummary = { base_sha: string; target_sha: string };
export type RowSelection = { displaySide: DisplaySide; start: number; end: number };
export type AuthorFilter = "all" | "human" | "agent";
export type CommentThread = { comment: ReviewComment; replies: ReviewComment[] };

// A code reference is a file-like path (dot or slash in the path part) plus
// line numbers, optionally pinned to another revision; bare host:port
// strings never match because the path must look like a path.
const CODE_REF_PATTERN = /^([\w./\\-]*(?:[./][\w./\\-]+)?):(\d+)(?:-(\d+))?(?:@([0-9a-fA-F]{7,40}))?$/;

export type CodeRef = { path: string; start: number; end: number | null; sha: string | null };

export function parseCodeRef(text: string): CodeRef | null {
  const match = CODE_REF_PATTERN.exec(text.trim());
  if (!match) return null;
  const path = match[1];
  if (!/[./]/.test(path) || path.endsWith(".")) return null;
  return { path, start: parseInt(match[2], 10), end: match[3] ? parseInt(match[3], 10) : null, sha: match[4] ?? null };
}

// The comment session keys on resolved SHAs from the loaded index, never
// the symbolic base: a moved branch starts a new session by construction.
// A stand-in target (recordedKey set) sessions on the stored identity it
// reopens instead, so its conversation survives the swap.
export function reviewKeyOf(identity: ReviewIdentity, index: ReviewIndexSummary): ReviewKey | null {
  if (!index.base_sha || !index.target_sha) return null;
  if (identity.recordedKey) return { repoPath: identity.repoPath, baseSha: index.base_sha, ...identity.recordedKey };
  const target = identity.target;
  if (target.kind === "worktree") return { repoPath: identity.repoPath, baseSha: index.base_sha, targetKey: target.worktree.path, targetKind: "worktree" };
  return { repoPath: identity.repoPath, baseSha: index.base_sha, targetKey: index.target_sha, targetKind: "head" };
}

// The store keys the reserved literal; the loaded index and event payloads
// can still carry a computed empty-tree hash (the index reports resolved
// SHAs). Both spellings must compare equal so live refreshes and doc
// surfaces match all-files reviews; the fold is case-insensitive, mirroring
// the Rust canonicalizer, so an uppercase echo lands on the same surface.
export function canonicalBaseSha(base: string): string {
  const folded = base.toLowerCase();
  return folded === "4b825dc642cb6eb9a060e54bf8d69288fbee4904" || folded === "6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321" ? "empty-tree" : base;
}

// When the index cannot resolve (moved project, gone surface), a review
// opened from stored rows still carries its recorded refs: a full-SHA base
// is its own resolution, the reserved literal keys its stored row directly,
// worktree targets key by path, and head targets by the recorded sha.
// Symbolic ref targets have no stored key.
export function degradedReviewKey(identity: ReviewIdentity): ReviewKey | null {
  const target = identity.target;
  const resolvableBase = identity.base === "empty-tree" || /^[0-9a-f]{40}$/i.test(identity.base);
  if (target.kind === "ref" || !resolvableBase) return null;
  if (identity.recordedKey) return { repoPath: identity.repoPath, baseSha: identity.base, ...identity.recordedKey };
  if (target.kind === "worktree") return { repoPath: identity.repoPath, baseSha: identity.base, targetKey: target.worktree.path, targetKind: "worktree" };
  return /^[0-9a-f]{40}$/i.test(target.sha) ? { repoPath: identity.repoPath, baseSha: identity.base, targetKey: target.sha, targetKind: "head" } : null;
}

// Unified-diff lines carry a one-character marker (+, -, or space) that
// flips under reversal; anchors hash and store the marker-free content.
export function lineContent(text: string): string {
  return text.startsWith("+") || text.startsWith("-") || text.startsWith(" ") ? text.slice(1) : text;
}

// DiffLine rows are display rows; PatchLines are logical. Reversal swaps
// the fields, which keeps the logical numbering reversal-invariant.
export function toPatchLines(lines: DiffLine[], reversed: boolean): PatchLine[] {
  return lines.map((line) => reversed
    ? { text: lineContent(line.text), old_line: line.newLine, new_line: line.oldLine }
    : { text: lineContent(line.text), old_line: line.oldLine, new_line: line.newLine });
}

export function logicalSide(displaySide: DisplaySide, reversed: boolean): CommentSide {
  if (!reversed) return displaySide;
  return displaySide === "LEFT" ? "RIGHT" : "LEFT";
}

// Display gutters under reversal already number the swapped logical side,
// so a selection keeps its line numbers and only its side label flips.
export function draftFromSelection(selection: RowSelection, lines: DiffLine[], reversed: boolean, filePath: string): CommentDraft | null {
  const start = Math.min(selection.start, selection.end);
  const end = Math.max(selection.start, selection.end);
  const selected: string[] = [];
  for (const line of lines) {
    const number = selection.displaySide === "LEFT" ? line.oldLine : line.newLine;
    if (number === null || number < start || number > end) continue;
    if (/^[+-\s]/.test(line.text) && line.text !== "") selected.push(lineContent(line.text));
  }
  if (selected.length === 0) return null;
  return { body: "", severity: null, file_path: filePath, side: logicalSide(selection.displaySide, reversed), start_line: start, end_line: end, lines: selected };
}

// A row selection as the composer carries it: the raw range plus an
// optional text-selection excerpt captured when the composer opened.
export type CommentSelection = RowSelection & { excerpt?: string };

// Selected diff text becomes a blockquote pre-filled above the comment; an
// empty or whitespace-only selection quotes nothing.
export function quoteExcerpt(text: string): string {
  const lines = text.replace(/\r\n?/g, "\n").split("\n").map((line) => line.trimEnd());
  while (lines.length > 0 && lines[lines.length - 1] === "") lines.pop();
  if (lines.length === 0) return "";
  return lines.map((line) => (line === "" ? ">" : `> ${line}`)).join("\n") + "\n\n";
}

// Compact anchor label for cards and exports; the side letter follows the
// display side so a reversed layout labels rows as the user sees them.
export function anchorLabel(comment: Pick<ReviewComment, "file_path" | "side" | "start_line" | "end_line">, reversed = false): string {
  if (comment.file_path === null) return "review";
  if (comment.side === null || comment.start_line === null) return comment.file_path;
  const side = logicalSide(comment.side, reversed) === "LEFT" ? "L" : "R";
  const range = comment.end_line !== null && comment.end_line !== comment.start_line ? `-${comment.end_line}` : "";
  return `${comment.file_path} ${side}${comment.start_line}${range}`;
}

function authorLabel(comment: ReviewComment): string {
  return comment.author_kind === "agent" && comment.author_model ? `${comment.author_name} (${comment.author_model})` : comment.author_name;
}

function commentHeader(comment: ReviewComment, reversed: boolean): string {
  const severity = comment.severity ? ` (${comment.severity})` : "";
  return `**${authorLabel(comment)}**${severity} on ${anchorLabel(comment, reversed)}:`;
}

// One comment as markdown with its author and anchor context, ready to
// paste where the reader has no access to the review.
export function formatCommentForCopy(comment: ReviewComment, reversed = false): string {
  return `${commentHeader(comment, reversed)}\n\n${comment.body.trim()}\n`;
}

function quoteReply(comment: ReviewComment): string {
  const severity = comment.severity ? ` (${comment.severity})` : "";
  const body = comment.body.trim().split("\n").map((line) => (line === "" ? ">" : `> ${line}`)).join("\n");
  return `> **${authorLabel(comment)}**${severity}:\n> \n${body}\n`;
}

export function formatThreadForCopy(thread: CommentThread, reversed = false): string {
  const parts = [formatCommentForCopy(thread.comment, reversed)];
  for (const reply of thread.replies) parts.push(quoteReply(reply));
  return parts.join("\n");
}

// The stream's copy-all export: every visible thread with anchor, state,
// severity, and quoted replies, numbered for easy reference in a reply.
export function exportThreadsMarkdown(threads: CommentThread[], reversed = false): string {
  if (threads.length === 0) return "No comments.\n";
  const open = threads.filter((thread) => thread.comment.resolved_at === null).length;
  const blocks = threads.map((thread, index) => {
    const comment = thread.comment;
    const state = comment.resolved_at !== null ? "resolved" : "open";
    const severity = comment.severity ? `, ${comment.severity}` : "";
    const head = `### ${index + 1}. ${anchorLabel(comment, reversed)}, ${state}${severity}`;
    const date = new Date(comment.created_at).toISOString().slice(0, 10);
    return `${head}\n${commentHeader(comment, reversed)} ${date}\n\n${comment.body.trim()}\n${thread.replies.map((reply) => `\n${quoteReply(reply)}`).join("")}`;
  });
  return `## Review comments: ${threads.length} thread${threads.length === 1 ? "" : "s"}, ${open} open\n\n${blocks.join("\n")}`;
}

// Roots in post order with their flat replies; replies stay attached to
// their root even when the author filter would hide them.
export function commentThreads(comments: ReviewComment[]): CommentThread[] {
  const roots = comments.filter((comment) => comment.parent_id === null)
    .sort((left, right) => left.created_at - right.created_at || left.id - right.id);
  return roots.map((comment) => ({
    comment,
    replies: comments.filter((reply) => reply.parent_id === comment.id)
      .sort((left, right) => left.created_at - right.created_at || left.id - right.id),
  }));
}

export function filterThreadsByAuthor(threads: CommentThread[], author: AuthorFilter): CommentThread[] {
  if (author === "all") return threads;
  return threads.filter((thread) => thread.comment.author_kind === author);
}

// Where a comment renders inline: current at the anchor's last line, moved
// at its new position (side flipped for a reversed layout), and null for
// outdated comments, which render only in the stream with their snippet.
export function inlinePlacement(comment: ReviewComment, status: AnchorStatus | null, reversed: boolean): { side: DisplaySide; line: number; state: "current" | "moved" } | null {
  if (comment.file_path === null || comment.side === null || comment.start_line === null) return null;
  const state = status?.state ?? "current";
  if (state === "outdated") return null;
  const line = state === "moved" ? status?.moved_line ?? comment.start_line : comment.end_line ?? comment.start_line;
  const side = reversed ? (comment.side === "LEFT" ? "RIGHT" : "LEFT") : comment.side;
  return { side, line, state };
}

// Where opening an anchor should land in the rendered patch: current and
// moved comments take their display placement, while an outdated one falls
// back to its recorded row; the caller scrolls only if that row renders.
export function commentJumpTarget(comment: ReviewComment, status: AnchorStatus | null, reversed: boolean): { side: DisplaySide; line: number } | null {
  if (comment.file_path === null || comment.side === null || comment.start_line === null) return null;
  const placed = inlinePlacement(comment, status, reversed);
  if (placed) return { side: placed.side, line: placed.line };
  return { side: logicalSide(comment.side, reversed), line: comment.end_line ?? comment.start_line };
}

// Runs an async comment mutation with inline feedback: clears any prior
// error before starting, runs onSuccess only when the promise resolves, and
// surfaces the formatted error on rejection so open drafts stay intact.
export async function runCommentAction(
  action: () => Promise<void>,
  hooks: {
    setBusy: (busy: boolean) => void;
    setError: (message: string) => void;
    onSuccess?: () => void;
  },
): Promise<boolean> {
  hooks.setBusy(true);
  hooks.setError("");
  try {
    await action();
    hooks.onSuccess?.();
    return true;
  } catch (caught) {
    hooks.setError(errorMessage(caught));
    return false;
  } finally {
    hooks.setBusy(false);
  }
}
