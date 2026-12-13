import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { call, sourceKeyOf, type RemoteSource, type SourceResolver } from "./remote.ts";
import { AArrowDown, AArrowUp, Check, Copy, PanelRightClose, Trash2 } from "lucide-react";
import { TEXT_SCALE_LEVELS } from "./textScale.ts";
import type { DiffLine } from "./diff.ts";
import type { ReviewIdentity } from "./navigation.ts";
import { copyText } from "./clipboard.ts";
import { CommentBody, type CodeRef } from "./markdown.tsx";
import { MarkdownComposer } from "./composer.tsx";
import { CopyButton } from "./ui.tsx";
import { buildCanvasDeepLink } from "./deepLink.ts";
import {
  anchorLabel,
  commentThreads,
  degradedReviewKey,
  draftFromSelection,
  exportThreadsMarkdown,
  filterThreadsByAuthor,
  formatCommentForCopy,
  inlinePlacement,
  quoteExcerpt,
  reviewKeyOf,
  runCommentAction,
  toPatchLines,
  type AnchorStatus,
  type AuthorFilter,
  type CommentDraft,
  type CommentSelection,
  type CommentSeverity,
  type CommentThread,
  type DisplaySide,
  type ReviewComment,
  type ReviewIndexSummary,
  type ReviewKey,
} from "./comments.ts";

// The comment layer attaches to any rendered review identity: one hook at
// the app root owns comment state and drift statuses, and the patch panes
// and stream panels render from it.
export type ComposerState = { kind: "review" } | { kind: "file"; filePath: string } | null;

export type CommentsApi = {
  key: ReviewKey | null;
  identityKey?: string;
  threads: CommentThread[];
  visibleThreads: CommentThread[];
  statuses: Record<number, AnchorStatus>;
  statusesFilePath?: string | null;
  author: AuthorFilter;
  setAuthor(author: AuthorFilter): void;
  composer: ComposerState;
  openComposer(kind: "review"): void;
  openFileComposer(filePath: string): void;
  closeComposer(): void;
  refresh(): Promise<void>;
  create(draft: CommentDraft): Promise<void>;
  reply(parentId: number, body: string): Promise<void>;
  setResolved(commentId: number, resolved: boolean): Promise<void>;
  edit(commentId: number, body: string): Promise<void>;
  remove(commentId: number): Promise<void>;
};

export function useReviewComments(identity: ReviewIdentity | null, index: ReviewIndexSummary | null, file: { path: string; lines: DiffLine[] } | null, reversed: boolean, resolve: SourceResolver = () => ({ kind: "local" }) satisfies RemoteSource): CommentsApi {
  // The resolved key wins once the index lands; until then (or when it
  // never resolves), the identity's recorded refs key the stored
  // conversation, so a review stays readable after its Git surface is gone.
  const key = useMemo(() => (identity ? (index && reviewKeyOf(identity, index)) ?? degradedReviewKey(identity) : null), [identity, index]);
  const [commentsState, setCommentsState] = useState<{ identityKey: string; items: ReviewComment[] }>({ identityKey: "", items: [] });
  const [statusesState, setStatusesState] = useState<{
    key: string;
    filePath: string | null;
    lines: DiffLine[] | null;
    items: Record<number, AnchorStatus>;
  }>({ key: "", filePath: null, lines: null, items: {} });
  const [author, setAuthor] = useState<AuthorFilter>("all");
  const [composer, setComposer] = useState<ComposerState>(null);
  const source = key ? resolve(key.repoPath) : null;
  const sourceKey = sourceKeyOf(source);
  const identityKey = key ? `${sourceKey}\0${key.repoPath}\0${key.baseSha}\0${key.targetKey}\0${key.targetKind}` : "";
  const statusesKey = key && file ? `${identityKey}\0${file.path}\0${reversed}` : "";
  const comments = commentsState.identityKey === identityKey ? commentsState.items : [];
  const statusesReady = Boolean(key && file && statusesState.key === statusesKey && statusesState.filePath === file.path && statusesState.lines === file.lines);
  const statuses = statusesReady ? statusesState.items : {};
  const statusesFilePath = statusesReady ? statusesState.filePath : null;
  const activeIdentityKeyRef = useRef(identityKey);
  const activeSourceRef = useRef<RemoteSource | null>(source);
  const reloadSeqRef = useRef(0);
  useLayoutEffect(() => {
    activeIdentityKeyRef.current = identityKey;
    activeSourceRef.current = source;
  });

  useEffect(() => {
    const expectedKey = identityKey;
    const targetSource = source;
    const seq = ++reloadSeqRef.current;
    if (!key || !targetSource) {
      setCommentsState({ identityKey: "", items: [] });
      setComposer(null);
      return;
    }
    let cancelled = false;
    setCommentsState({ identityKey: expectedKey, items: [] });
    setComposer(null);
    void call<ReviewComment[]>("list_comments", { repoPath: key.repoPath, baseSha: key.baseSha, targetKey: key.targetKey, targetKind: key.targetKind }, targetSource)
      .then((loaded) => { if (!cancelled && reloadSeqRef.current === seq) setCommentsState({ identityKey: expectedKey, items: loaded }); })
      .catch(() => { if (!cancelled && reloadSeqRef.current === seq) setCommentsState({ identityKey: expectedKey, items: [] }); });
    return () => { cancelled = true; };
  }, [identityKey]);

  // One batched match per loaded file: the patch's parsed lines go to the
  // backend matcher, which returns every comment's status in a single call.
  useEffect(() => {
    const expectedKey = statusesKey;
    const targetSource = source;
    if (!key || !targetSource || !file || file.lines.length === 0) {
      setStatusesState({ key: expectedKey, filePath: file?.path ?? null, lines: file?.lines ?? null, items: {} });
      return;
    }
    let cancelled = false;
    setStatusesState((prev) =>
      prev.key === expectedKey && prev.filePath === file.path && prev.lines === file.lines
        ? prev
        : { key: expectedKey, filePath: null, lines: null, items: {} },
    );
    void call<AnchorStatus[]>("match_comment_anchors", {
      repoPath: key.repoPath,
      baseSha: key.baseSha,
      targetKey: key.targetKey,
      targetKind: key.targetKind,
      filePath: file.path,
      lines: toPatchLines(file.lines, reversed),
    }, targetSource)
      .then((matched) => {
        if (!cancelled) {
          setStatusesState({
            key: expectedKey,
            filePath: file.path,
            lines: file.lines,
            items: Object.fromEntries(matched.map((status) => [status.comment_id, status])),
          });
        }
      })
      .catch(() => {
        if (!cancelled) {
          setStatusesState({ key: expectedKey, filePath: file.path, lines: file.lines, items: {} });
        }
      });
    return () => { cancelled = true; };
  }, [identityKey, statusesKey, file?.path, file?.lines, reversed, comments]);

  const reload = useCallback(async (current: ReviewKey, targetSource: RemoteSource, expectedIdentityKey: string) => {
    if (activeIdentityKeyRef.current !== expectedIdentityKey) return;
    const seq = ++reloadSeqRef.current;
    try {
      const loaded = await call<ReviewComment[]>("list_comments", { repoPath: current.repoPath, baseSha: current.baseSha, targetKey: current.targetKey, targetKind: current.targetKind }, targetSource);
      if (activeIdentityKeyRef.current === expectedIdentityKey && reloadSeqRef.current === seq) {
        setCommentsState({ identityKey: expectedIdentityKey, items: loaded });
      }
    } catch { /* keep the last listing; the next navigation reloads */ }
  }, []);
  const threads = useMemo(() => commentThreads(comments), [comments]);
  const openComposer = useCallback((kind: "review") => { setComposer({ kind }); }, []);
  const openFileComposer = useCallback((filePath: string) => { setComposer({ kind: "file", filePath }); }, []);
  const closeComposer = useCallback(() => setComposer(null), []);
  const refresh = useCallback(async () => {
    const targetSource = activeSourceRef.current;
    const expectedKey = activeIdentityKeyRef.current;
    if (!key || !targetSource) return;
    await reload(key, targetSource, expectedKey);
  }, [key, reload]);
  const create = useCallback(async (draft: CommentDraft) => {
    const targetSource = activeSourceRef.current;
    const expectedKey = activeIdentityKeyRef.current;
    if (!key || !targetSource) return;
    await call("create_comment", { repoPath: key.repoPath, baseSha: key.baseSha, targetKey: key.targetKey, targetKind: key.targetKind, draft }, targetSource);
    await reload(key, targetSource, expectedKey);
  }, [key, reload]);
  const reply = useCallback(async (parentId: number, body: string) => {
    const targetSource = activeSourceRef.current;
    const expectedKey = activeIdentityKeyRef.current;
    if (!key || !targetSource) return;
    await call("reply_comment", { parentId, body }, targetSource);
    await reload(key, targetSource, expectedKey);
  }, [key, reload]);
  const setResolved = useCallback(async (commentId: number, resolved: boolean) => {
    const targetSource = activeSourceRef.current;
    const expectedKey = activeIdentityKeyRef.current;
    if (!key || !targetSource) return;
    await call("set_comment_resolved", { commentId, resolved }, targetSource);
    await reload(key, targetSource, expectedKey);
  }, [key, reload]);
  const edit = useCallback(async (commentId: number, body: string) => {
    const targetSource = activeSourceRef.current;
    const expectedKey = activeIdentityKeyRef.current;
    if (!key || !targetSource) return;
    await call("edit_comment", { commentId, body }, targetSource);
    await reload(key, targetSource, expectedKey);
  }, [key, reload]);
  const remove = useCallback(async (commentId: number) => {
    const targetSource = activeSourceRef.current;
    const expectedKey = activeIdentityKeyRef.current;
    if (!key || !targetSource) return;
    await call("delete_comment", { commentId }, targetSource);
    await reload(key, targetSource, expectedKey);
  }, [key, reload]);
  return useMemo(() => ({
    key,
    identityKey,
    threads,
    visibleThreads: filterThreadsByAuthor(threads, author),
    statuses,
    statusesFilePath,
    author,
    setAuthor,
    composer,
    openComposer,
    openFileComposer,
    closeComposer,
    refresh,
    create,
    reply,
    setResolved,
    edit,
    remove,
  }), [key, identityKey, threads, statuses, statusesFilePath, author, setAuthor, composer, openComposer, openFileComposer, closeComposer, refresh, create, reply, setResolved, edit, remove]);
}

function severityLabel(severity: string) {
  return `severity ${severity}`;
}

// Copy feedback shared by the per-card and copy-all buttons; the check
// mark outlives the copy by a beat so the click reads as done.
function useCopied() {
  const [copied, setCopied] = useState(false);
  function copy(text: string) {
    void copyText(text).then((ok) => {
      if (!ok) return;
      setCopied(true);
      setTimeout(() => setCopied(false), 1200);
    });
  }
  return { copied, copy };
}

function CopyMark({ copied }: { copied: boolean }) {
  return copied ? <Check size={12} /> : <Copy size={12} />;
}

function CommentCard({ comment, status, reversed = false, actions, onCodeRef }: { comment: ReviewComment; status: AnchorStatus | null; reversed?: boolean; actions?: ReactNode; onCodeRef?: (ref: CodeRef, raw: string) => void }) {
  const state = comment.parent_id === null ? status?.state ?? null : null;
  const { copied, copy } = useCopied();
  return <article className={`comment-card comment-state-${state ?? "none"} ${comment.resolved_at !== null ? "comment-resolved" : ""}`}>
    <header className="comment-head">
      <span className="comment-author" title={comment.author_name}>{comment.author_name}</span>
      {comment.author_kind === "agent" && <span className="comment-badge">agent</span>}
      {comment.kind && <span className="comment-badge comment-kind-badge">{comment.kind}</span>}
      {comment.author_model && <span className="comment-model" title={comment.author_model}>{comment.author_model}</span>}
      {comment.severity && <span className={`comment-badge comment-severity severity-${comment.severity}`} title={severityLabel(comment.severity)}>{comment.severity}</span>}
      {state === "moved" && <span className="comment-badge comment-state-badge">moved</span>}
      {state === "outdated" && <span className="comment-badge comment-state-badge">outdated</span>}
      {comment.resolved_at !== null && <span className="comment-badge comment-resolved-badge">resolved</span>}
      <button className="comment-copy" type="button" aria-label="Copy comment as markdown" title="Copy as markdown" onClick={() => copy(formatCommentForCopy(comment, reversed))}>{<CopyMark copied={copied} />}</button>
    </header>
    <CommentBody text={comment.body} onCodeRef={onCodeRef} />
    {state === "outdated" && comment.snippet && <pre className="comment-snippet"><code>{comment.snippet}</code></pre>}
    <div className="comment-foot">
      {actions}
      <span className="comment-time" title={new Date(comment.created_at).toLocaleString()}>{new Date(comment.created_at).toLocaleDateString()}</span>
    </div>
  </article>;
}

function MiniComposer({ placeholder, submitLabel, busy, initialBody = "", footerExtra, onSubmit, onCancel }: { placeholder: string; submitLabel: string; busy: boolean; initialBody?: string; footerExtra?: ReactNode; onSubmit: (body: string) => void; onCancel: () => void }) {
  const [body, setBody] = useState(initialBody);
  const cancel = () => { if (!busy) onCancel(); };
  return <div className="comment-composer">
    <MarkdownComposer value={body} onChange={setBody} placeholder={placeholder} autoFocus disabled={busy} onSubmit={() => { if (!busy && body.trim() !== "") onSubmit(body); }} onCancel={cancel} />
    <div className="comment-composer-actions">
      {footerExtra}
      <button className="secondary-button" type="button" disabled={busy} onClick={cancel}>Cancel</button>
      <button className="primary-button" type="button" title={`${submitLabel} (Ctrl+Enter)`} aria-label={submitLabel} aria-keyshortcuts="Control+Enter Meta+Enter" disabled={busy || body.trim() === ""} onClick={() => onSubmit(body)}><kbd>Ctrl</kbd><kbd>↵</kbd></button>
    </div>
  </div>;
}

function severityOptions(): Array<CommentSeverity | ""> {
  return ["", "P0", "P1", "P2", "P3"] as Array<CommentSeverity | "">;
}

export function DraftComposer({ placeholder, submitLabel, initialBody = "", onSubmit, onCancel }: { placeholder: string; submitLabel: string; initialBody?: string; onSubmit: (draft: { body: string; severity: CommentSeverity | null }) => Promise<void> | void; onCancel: () => void }) {
  const [body, setBody] = useState(initialBody);
  const [severity, setSeverity] = useState<CommentSeverity | "">("");
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const [error, setError] = useState("");
  function setBusyState(next: boolean) {
    busyRef.current = next;
    setBusy(next);
  }
  function submit() {
    if (busyRef.current || body.trim() === "") return;
    busyRef.current = true;
    void runCommentAction(
      async () => { await onSubmit({ body, severity: severity === "" ? null : severity }); },
      { setBusy: setBusyState, setError },
    );
  }
  function cancel() {
    if (!busyRef.current) onCancel();
  }
  return <div className="comment-composer">
    <MarkdownComposer value={body} onChange={setBody} placeholder={placeholder} autoFocus disabled={busy} onSubmit={submit} onCancel={cancel} />
    {error && <p className="comment-error" role="status">{error}</p>}
    <div className="comment-composer-actions">
      <select className={`severity-select ${severity === "" ? "" : "set"}`} aria-label="Comment priority" title="Priority" disabled={busy} value={severity} onChange={(event) => setSeverity(event.currentTarget.value as CommentSeverity | "")}>
        {severityOptions().map((option) => <option key={option || "none"} value={option}>{option === "" ? "Priority" : option}</option>)}
      </select>
      <button className="secondary-button" type="button" disabled={busy} onClick={cancel}>Cancel</button>
      <button className="primary-button" type="button" title={`${submitLabel} (Ctrl+Enter)`} aria-label={submitLabel} aria-keyshortcuts="Control+Enter Meta+Enter" disabled={busy || body.trim() === ""} onClick={submit}><kbd>Ctrl</kbd><kbd>↵</kbd></button>
    </div>
  </div>;
}

// A thread with its actions: resolve/reopen on the root only, flat replies,
// an inline reply composer, and last-write-wins editing. Exported for the
// inline cards the patch panes render at anchored rows. An open-anchor
// handler turns the root's anchor label into a jump-to-diff button; inline
// cards omit it because they already sit in the diff.
export function CommentThreadView({ thread, status, comments, reversed = false, onOpenAnchor, onCodeRef }: { thread: CommentThread; status: AnchorStatus | null; comments: CommentsApi; reversed?: boolean; onOpenAnchor?: (comment: ReviewComment) => void; onCodeRef?: (ref: CodeRef, raw: string) => void }) {
  const [replying, setReplying] = useState(false);
  const [editing, setEditing] = useState<number | null>(null);
  const [busy, setBusy] = useState(false);
  const busyRef = useRef(false);
  const [error, setError] = useState("");
  const root = thread.comment;
  const resolved = root.resolved_at !== null;
  function setBusyState(next: boolean) {
    busyRef.current = next;
    setBusy(next);
  }
  function run(action: () => Promise<void>, onSuccess?: () => void) {
    if (busyRef.current) return;
    busyRef.current = true;
    void runCommentAction(action, { setBusy: setBusyState, setError, onSuccess });
  }
  const editControls = (comment: ReviewComment) => editing === comment.id
    ? <MiniComposer
      placeholder="Edit comment"
      submitLabel="Save"
      busy={busy}
      initialBody={comment.body}
      footerExtra={<button className="danger-button" type="button" disabled={busy} onClick={() => run(() => comments.remove(comment.id), () => setEditing((cur) => (cur === comment.id ? null : cur)))}><Trash2 size={12} /> Delete</button>}
      onSubmit={(body) => run(() => comments.edit(comment.id, body), () => setEditing((cur) => (cur === comment.id ? null : cur)))}
      onCancel={() => { if (busyRef.current) return; setError(""); setEditing((cur) => (cur === comment.id ? null : cur)); }}
    />
    : <div className="comment-actions">
      <button type="button" disabled={busy} onClick={() => { if (busyRef.current) return; setError(""); setEditing(comment.id); }}>Edit</button>
    </div>;
  const anchor = <code>{anchorLabel(root, reversed)}</code>;
  return <div className="comment-thread" data-comment-id={root.id}>
    <CommentCard comment={root} status={status} reversed={reversed} actions={<>
      <div className="comment-actions">
        {root.file_path !== null && (onOpenAnchor
          ? <button className="comment-anchor" type="button" title={`Open ${anchorLabel(root, reversed)} in the diff`} onClick={() => onOpenAnchor(root)}>{anchor}</button>
          : <span className="comment-anchor" title={`${root.side === "LEFT" ? "Old" : "New"} side of ${root.file_path}`}>{anchor}</span>)}
        <button type="button" disabled={busy} onClick={() => run(() => comments.setResolved(root.id, !resolved))}>{resolved ? "Reopen" : "Resolve"}</button>
        <button type="button" disabled={busy} onClick={() => { if (busyRef.current) return; setError(""); setReplying(!replying); }}>{replying ? "Cancel" : "Reply"}</button>
      </div>
      {editControls(root)}
    </>} onCodeRef={onCodeRef} />
    {thread.replies.length > 0 && <div className="reply-block">
      {thread.replies.map((reply) => <CommentCard key={reply.id} comment={reply} status={null} reversed={reversed} actions={editControls(reply)} onCodeRef={onCodeRef} />)}
    </div>}
    {replying && <MiniComposer placeholder="Reply" submitLabel="Reply" busy={busy} onSubmit={(body) => run(() => comments.reply(root.id, body), () => setReplying(false))} onCancel={() => { if (busyRef.current) return; setError(""); setReplying(false); }} />}
    {error && <p className="comment-error" role="status">{error}</p>}
  </div>;
}

// A canvas document is a kind-marked root comment plus the review identity
// it was posted against (a head-pinned snapshot by convention), so its
// code references resolve against the exact revision it explains.
export type CanvasDocRow = {
  repo_path: string;
  base_sha: string;
  target_key: string;
  target_kind: string;
} & ReviewComment;

export type CanvasPaneContext = {
  docs: CanvasDocRow[];
  onCodeRef(doc: CanvasDocRow, ref: CodeRef, raw: string): void;
  resolve: SourceResolver;
  selectedDocId?: number | null;
  selectedDocNonce?: number;
  serverLabel?: string | null;
  canCopyLink?: boolean;
};

export type PaneTab = "comments" | "canvas";

export function canvasDocIdentity(doc: CanvasDocRow): ReviewIdentity {
  return {
    repoPath: doc.repo_path,
    base: doc.base_sha,
    // The recorded key decides the stored conversation, so the stand-in
    // target only has to be well-formed.
    target: { kind: "commit", sha: doc.target_key, parents: [], defaultBaseAncestor: false },
    scope: "committed",
    reversed: false,
    recordedKey: { targetKey: doc.target_key, targetKind: doc.target_kind === "worktree" ? "worktree" : "head" },
  };
}

export function canvasDocTitle(body: string): string {
  const heading = body.split("\n").find((line) => line.startsWith("#"));
  if (heading) return heading.replace(/^#+\s*/, "").trim();
  const first = body.trim().split("\n")[0] ?? "";
  return first.length > 64 ? `${first.slice(0, 64)}…` : first || "Untitled document";
}

// The palette's needle match: titles plus the kind, case-insensitive.
export function canvasDocMatches(doc: { body: string; kind?: string | null }, needle: string): boolean {
  const haystack = `${canvasDocTitle(doc.body)}\n${doc.kind ?? ""}`.toLowerCase();
  return haystack.includes(needle.toLowerCase());
}

function CanvasPane({ canvas, reversed }: { canvas: CanvasPaneContext; reversed: boolean }) {
  const [activeDocId, setActiveDocId] = useState<number | null>(null);
  const appliedNonceRef = useRef(0);
  useEffect(() => {
    if (
      canvas.selectedDocId != null
      && canvas.selectedDocNonce
      && canvas.selectedDocNonce !== appliedNonceRef.current
      && canvas.docs.some((doc) => doc.id === canvas.selectedDocId)
    ) {
      appliedNonceRef.current = canvas.selectedDocNonce;
      setActiveDocId(canvas.selectedDocId);
    }
  }, [canvas.selectedDocId, canvas.selectedDocNonce, canvas.docs]);
  const activeDoc = canvas.docs.find((doc) => doc.id === activeDocId) ?? canvas.docs[0] ?? null;
  const identity = useMemo(() => (activeDoc ? canvasDocIdentity(activeDoc) : null), [activeDoc]);
  const docComments = useReviewComments(identity, null, null, reversed, canvas.resolve);
  const prevDocsRef = useRef(canvas.docs);
  const refreshDocComments = docComments.refresh;
  useEffect(() => {
    if (prevDocsRef.current === canvas.docs) return;
    prevDocsRef.current = canvas.docs;
    void refreshDocComments();
  }, [canvas.docs, refreshDocComments]);
  const thread = activeDoc ? docComments.threads.find((candidate) => candidate.comment.id === activeDoc.id) ?? null : null;
  // The jump handler must keep one identity for the memoized comment body's
  // lifetime, so the click path reads the live doc and context through a ref
  // instead of closing over the render that first mounted the body.
  const liveRef = useRef({ canvas, activeDoc });
  liveRef.current = { canvas, activeDoc };
  const onDocCodeRef = useMemo(() => (ref: CodeRef, raw: string) => {
    const { canvas: liveCanvas, activeDoc: doc } = liveRef.current;
    if (doc) liveCanvas.onCodeRef(doc, ref, raw);
  }, []);
  return <div className="canvas-pane">
    <div className="canvas-library">
      <div className="canvas-library-head">
        <p className="eyebrow">Canvas docs · this repo</p>
        {activeDoc && canvas.canCopyLink !== false && <CopyButton ghost value={buildCanvasDeepLink(activeDoc.id, canvas.serverLabel)} label="Copy link to canvas document" />}
      </div>
      {canvas.docs.map((doc) => (
        <button key={doc.id} type="button" className={`canvas-doc-row ${doc.id === activeDoc?.id ? "active" : ""}`} onClick={() => setActiveDocId(doc.id)}>
          <span className="canvas-doc-title" title={canvasDocTitle(doc.body)}>{canvasDocTitle(doc.body)}</span>
          <span className="comment-badge">{doc.kind}</span>
          <span className="canvas-doc-meta">{doc.target_kind === "head" ? `${doc.target_key.slice(0, 8)} · ` : ""}{new Date(doc.created_at).toLocaleDateString()}</span>
        </button>
      ))}
    </div>
    {activeDoc && (thread
      ? <CommentThreadView thread={thread} status={null} comments={docComments} reversed={reversed} onCodeRef={onDocCodeRef} />
      : <CommentCard comment={activeDoc} status={null} reversed={reversed} onCodeRef={onDocCodeRef} />)}
  </div>;
}

export function CommentStream({ comments, reversed = false, strip, onCollapse, onReset, onOpenAnchor, paneTab, onPaneTab, readingPaneScale, onReadingPaneScale, canvas }: { comments: CommentsApi; reversed?: boolean; strip?: ReactNode; onCollapse?: () => void; onReset?: () => void; onOpenAnchor?: (comment: ReviewComment) => void; paneTab?: PaneTab; onPaneTab?: (tab: PaneTab) => void; readingPaneScale?: number; onReadingPaneScale?: (direction: 1 | -1) => void; canvas?: CanvasPaneContext }) {
  const { copied, copy } = useCopied();
  if (!comments.key) return null;
  const docs = canvas?.docs ?? [];
  const showTabs = Boolean(docs.length > 0 && onPaneTab);
  const activeTab: PaneTab = showTabs ? paneTab ?? "comments" : "comments";
  const readingScale = readingPaneScale ?? 1;
  return <aside className="comment-stream" aria-label="Review panel" style={{ "--pane-text-scale": String(readingScale) } as React.CSSProperties}>
    <div className="pane-tabs" role="tablist" aria-label="Panel tabs">
      {showTabs ? <>
        <button className={`pane-tab ${activeTab === "comments" ? "active" : ""}`} role="tab" aria-selected={activeTab === "comments"} type="button" onClick={() => onPaneTab?.("comments")}>Comments <span className="tab-count">{comments.threads.length}</span></button>
        <button className={`pane-tab ${activeTab === "canvas" ? "active" : ""}`} role="tab" aria-selected={activeTab === "canvas"} type="button" onClick={() => onPaneTab?.("canvas")}>Canvas <span className="tab-count">{docs.length}</span></button>
      </> : <span className="pane-tab pane-tab-static">Comments <span className="tab-count">{comments.threads.length}</span></span>}
      <span className="pane-tools">
        {onReadingPaneScale && <>
          <button className="icon-btn" type="button" aria-label="Smaller panel text" title={`Smaller panel text (${Math.round(readingScale * 100)}%)`} disabled={readingScale <= TEXT_SCALE_LEVELS[0]} onClick={() => onReadingPaneScale(-1)}><AArrowDown size={12} /></button>
          <button className="icon-btn" type="button" aria-label="Larger panel text" title={`Larger panel text (${Math.round(readingScale * 100)}%)`} disabled={readingScale >= TEXT_SCALE_LEVELS[TEXT_SCALE_LEVELS.length - 1]} onClick={() => onReadingPaneScale(1)}><AArrowUp size={12} /></button>
        </>}
        {(activeTab === "comments" || !showTabs) && <button className="comment-copy" type="button" aria-label="Copy all comments as markdown" title="Copy all comments as markdown" disabled={comments.visibleThreads.length === 0} onClick={() => copy(exportThreadsMarkdown(comments.visibleThreads, reversed))}>{<CopyMark copied={copied} />}</button>}
        {onCollapse && <button className="icon-btn" type="button" aria-label="Hide Comments" title="Hide Comments" onClick={onCollapse}><PanelRightClose size={12} /></button>}
        {onReset && <button className="icon-btn" type="button" aria-label="Reset pane width" title="Reset pane width" onClick={onReset}>⟲</button>}
      </span>
    </div>
    {showTabs && activeTab === "canvas" && canvas
      ? <CanvasPane canvas={canvas} reversed={reversed} />
      : <div className="comment-stream-body">
          {strip}
          <div className="comment-filter" role="group" aria-label="Filter comments by author">
            {(["all", "human", "agent"] as const).map((option) => <button key={option} type="button" className={comments.author === option ? "active" : ""} onClick={() => comments.setAuthor(option)}>{option}</button>)}
          </div>
          {comments.composer?.kind === "review" && <div className="comment-composer-panel">
            <p className="eyebrow">New review comment</p>
            <DraftComposer placeholder="Summary, question, or finding…" submitLabel="Comment" onSubmit={async ({ body, severity }) => { await comments.create({ body, severity, file_path: null, side: null, start_line: null, end_line: null, lines: [] }); comments.closeComposer(); }} onCancel={comments.closeComposer} />
          </div>}
          {comments.visibleThreads.length === 0
            ? <div className="comment-empty">No comments{comments.author === "all" ? " yet" : ` from ${comments.author} authors`}. Click a diff line to comment; shift-click or drag the line numbers for a range.</div>
            : comments.visibleThreads.map((thread) => <CommentThreadView key={thread.comment.id} thread={thread} status={comments.statuses[thread.comment.id] ?? null} comments={comments} reversed={reversed} onOpenAnchor={onOpenAnchor} />)}
        </div>}
  </aside>;
}

// Selection-driven inline composer: rendered by the patch panes right under
// the selected row and converted to a logical-side draft on submit. A text
// selection captured when the composer opened rides along as a quoted
// excerpt pre-filled above the comment body.
export function InlineCommentComposer({ selection, filePath, lines, reversed, comments, onDone }: { selection: CommentSelection; filePath: string; lines: DiffLine[]; reversed: boolean; comments: CommentsApi; onDone: () => void }) {
  const range = selection.start === selection.end ? `line ${selection.start}` : `lines ${selection.start}-${selection.end}`;
  return <div className="comment-composer-panel inline">
    <p className="eyebrow">Comment on {filePath} {range}</p>
    <DraftComposer
      placeholder="Add comment"
      submitLabel="Comment"
      initialBody={quoteExcerpt(selection.excerpt ?? "")}
      onSubmit={async ({ body, severity }) => {
        const draft = draftFromSelection(selection, lines, reversed, filePath);
        if (!draft) throw new Error("Those diff lines are no longer available to anchor a comment.");
        await comments.create({ ...draft, body, severity });
        comments.closeComposer();
        onDone();
      }}
      onCancel={() => { comments.closeComposer(); onDone(); }}
    />
  </div>;
}

// Unified diff rows select their marker's side: deletions are display LEFT,
// everything else (additions and context) is display RIGHT; metadata rows
// are not selectable.
export function selectableRow(line: DiffLine): { side: DisplaySide; number: number } | null {
  if (line.text.startsWith("-") && line.oldLine !== null) return { side: "LEFT", number: line.oldLine };
  if (line.newLine !== null) return { side: "RIGHT", number: line.newLine };
  if (line.oldLine !== null) return { side: "LEFT", number: line.oldLine };
  return null;
}

// Inline comment cards for one rendered file, keyed by display side and
// line: current comments render at the anchor's last line, moved comments
// at their re-anchored position, and outdated ones only in the stream.
export function inlineCards(comments: CommentsApi, filePath: string, reversed: boolean): Map<string, Array<{ thread: CommentThread; state: "current" | "moved" }>> {
  const cards = new Map<string, Array<{ thread: CommentThread; state: "current" | "moved" }>>();
  if (!comments.key) return cards;
  for (const thread of comments.threads) {
    if (thread.comment.file_path !== filePath) continue;
    const place = inlinePlacement(thread.comment, comments.statuses[thread.comment.id] ?? null, reversed);
    if (!place) continue;
    const key = `${place.side}:${place.line}`;
    const existing = cards.get(key) ?? [];
    existing.push({ thread, state: place.state });
    cards.set(key, existing);
  }
  return cards;
}
