import { useCallback, useMemo } from "react";
import { MessageSquare } from "lucide-react";
import { CommentStream, type CanvasPaneContext, type CommentsApi, type PaneTab } from "./comments.tsx";
import { useCommitSummary, CommitRow, reviewBodyClass, FileIndexPane, PatchPane, PaneHandle, PaneRail, RefPicker, useAnchorJump, type AnchorJump, type DiffPreferences, type FileContent, type FilePatch, type ReviewIndex } from "./review";
import { compactAge, shortAuthor, shortToken } from "./format";
import { useLivePaneWidths, usePaneWidth } from "./ui";
import { capPaneWidths } from "./panes.ts";
import type { ChangedFile, CommitInfo, RefInventory } from "./navigation";
import type { ChangedFilesView } from "./settings";
import type { SourceResolver } from "./remote.ts";

export type CommitPage = { commits: CommitInfo[]; has_more: boolean };
export type HistoryEntry = { repoPath: string; worktreePath?: string; startRef?: string; startPointLabel: string };
export type HistoryState = HistoryEntry & { commits: CommitInfo[]; hasMore: boolean; loading: boolean; error: string; errorCode?: string };


// A pasted commit hash inserts, never searches: the picker keeps listing refs
// only, and a hex-shaped query adds one direct row that resolves to the
// commit's full SHA.
export function HistoryView({ history, historyRefs, index, loading, selectedCommit, selectedFile, patch, patchError, patchLoading, fileView, diffPrefs, diffToggles, comments, content, contentLoading, contentError, imageSrc, imageError, imageLoading, onEnsureContent, onBack, onBasePick, onFileView, onFile, panes, onPaneVisibility, branchAction, paneWidth, onPaneWidthCommit, onPaneReset, filesWidth, onFilesWidthCommit, onFilesReset, paneTab, onPaneTab, readingPaneScale, onReadingPaneScale, canvas, externalJump, osOpenRepoKey, osOpenBlocked, onOsOpenFailure, readOnly, resolveSource }: { history: HistoryState; historyRefs: RefInventory; index: ReviewIndex | null; loading: boolean; selectedCommit: CommitInfo | null; selectedFile: ChangedFile | null; patch: FilePatch | null; patchError: string; patchLoading: boolean; fileView: ChangedFilesView; diffPrefs: DiffPreferences; diffToggles: React.ReactNode; comments: CommentsApi; content: FileContent | null; contentLoading: boolean; contentError: string; imageSrc: string | null; imageError: string; imageLoading: boolean; onEnsureContent: () => void; onBack: () => void; onBasePick: (base: string) => void; onFileView: (view: ChangedFilesView) => void; onFile: (file: ChangedFile) => void; panes: { files: boolean; comments: boolean }; onPaneVisibility: (next: { files: boolean; comments: boolean }) => void; branchAction?: { ref: string; busy: boolean; run: () => void } | null; paneWidth: number; onPaneWidthCommit: (width: number) => void; onPaneReset: () => void; filesWidth: number; onFilesWidthCommit: (width: number) => void; onFilesReset: () => void; paneTab: PaneTab; onPaneTab: (tab: PaneTab) => void; readingPaneScale: number; onReadingPaneScale: (direction: 1 | -1) => void; canvas?: CanvasPaneContext; externalJump?: { filePath: string; line: number; nonce: number; view?: "diff" | "file" } | null; osOpenRepoKey?: string | null; osOpenBlocked?: boolean; onOsOpenFailure?: () => void; readOnly?: boolean; resolveSource?: SourceResolver }) {
  const selected = selectedCommit;
  // Side widths are display-capped against the measured body so both panes
  // plus a readable patch always fit (same rule as the review surface).
  const [bodyRef, bodyWidth] = usePaneWidth<HTMLDivElement>();
  const [effFilesWidth, effPaneWidth] = capPaneWidths(bodyWidth, filesWidth, paneWidth, panes.files, panes.comments);
  const { liveRef, dragWidth } = useLivePaneWidths(bodyRef, effFilesWidth, effPaneWidth, panes);
  const [shownFilesWidth, shownPaneWidth] = liveRef.current ?? [effFilesWidth, effPaneWidth];
  const allRefs = [...historyRefs.heads, ...historyRefs.remotes, ...historyRefs.tags];
  const summary = useCommitSummary(history.repoPath, selected?.sha ?? null, resolveSource ?? (() => ({ kind: "local" })));
  // The quick look's diff is never reversed; stream anchors jump like the
  // review surface's.
  const files = index?.files ?? [];
  const { anchorJump, openCommentAnchor } = useAnchorJump(false, selectedFile, files, onFile, comments);
  // Identities held for the memoized panes: an unrelated app update
  // reaches FileIndexPane and PatchPane with equal props and skips them.
  const collapseFiles = useCallback(() => onPaneVisibility({ files: false, comments: panes.comments }), [onPaneVisibility, panes.comments]);
  const patchAnchorJump = useMemo<AnchorJump | null>(() => anchorJump ?? (externalJump && selectedFile?.path === externalJump.filePath ? { filePath: externalJump.filePath, side: "RIGHT", line: externalJump.line, nonce: externalJump.nonce, view: externalJump.view } : null), [anchorJump, externalJump, selectedFile?.path]);
  if (!selected) {
    return <section className="review-view" aria-label="Commit history">
      <header className="review-header">
        <div className="review-bar"><button className="crumb-link" type="button" onClick={onBack} title="Open the project overview">Overview</button><span className="crumb-sep">/</span><span className="crumb-leaf">{history.startPointLabel}</span><span className="bar-grow" /><span className="review-counts"><code>Select a commit in the sidebar to inspect its own changes.</code></span></div>
      </header>
    </section>;
  }
  const quickBase = selected.parents[0] ?? "empty-tree";
  const escalationDefault = historyRefs.default_base && !selected.default_base_ancestor ? historyRefs.default_base : quickBase;
  return <section className="review-view" aria-label="Commit history">
    <header className="review-header">
      <div className="review-bar"><button className="crumb-link" type="button" onClick={onBack} title="Open the project overview">Overview</button><span className="crumb-sep">/</span><span className="crumb-leaf" title={history.startPointLabel}>{history.startPointLabel}</span><span className="bar-grow" />{comments.key && <button className="secondary-button" type="button" aria-label="Comment on review" title="Comment on review" onClick={() => comments.openComposer("review")}><MessageSquare size={13} /> Review</button>}</div>
      <CommitRow key={selected.sha} title={summary?.subject ?? selected.subject}>
        <div className="sha-row"><span title={selected.author}>{shortAuthor(selected.author)}</span><span>{compactAge(selected.date)}</span>{selected.refs.map((ref) => <code key={ref} title={ref}>{shortToken(ref)}</code>)}</div>
        {summary?.body && <p className="commit-body">{summary.body}</p>}
      </CommitRow>
      <div className="review-subbar"><span className="review-counts"><code>Quick look: this commit's own changes vs {shortToken(quickBase)}; pick a base to open the full review.</code></span><span className="bar-grow" /><RefPicker id="history-base" label="Base" repoPath={history.repoPath} refs={allRefs} value={escalationDefault} exclude={[selected.sha]} onChange={onBasePick} />{diffToggles}</div>
    </header>
    <div ref={bodyRef} className={reviewBodyClass(panes)} style={{ ...(panes.files ? { "--files-col": `${shownFilesWidth}px` } : {}), ...(panes.comments ? { "--comments-col": `${shownPaneWidth}px` } : {}) } as React.CSSProperties}>
      {panes.files ? <FileIndexPane base={quickBase} index={index} loading={loading} selectedFile={selectedFile} view={fileView} onView={onFileView} onFile={onFile} onCollapse={collapseFiles} branchAction={branchAction} onReset={onFilesReset} /> : <PaneRail side="left" label="Changed files" onOpen={() => onPaneVisibility({ files: true, comments: panes.comments })} />}
      {panes.files && <PaneHandle side="left" label="Resize the changed files pane" onWidth={(width) => dragWidth("left", width)} onCommit={onFilesWidthCommit} />}
      <PatchPane selectedFile={selectedFile} patch={patch} patchError={patchError} patchLoading={patchLoading} diffPrefs={diffPrefs} reversed={false} comments={comments} onDiskWorktree={readOnly ? null : history.worktreePath ?? history.repoPath} content={content} contentLoading={contentLoading} contentError={contentError} imageSrc={imageSrc} imageError={imageError} imageLoading={imageLoading} onEnsureContent={onEnsureContent} anchorJump={patchAnchorJump} osOpenRepoKey={osOpenRepoKey} osOpenBlocked={osOpenBlocked} onOsOpenFailure={onOsOpenFailure} />
      {panes.comments && <PaneHandle side="right" label="Resize the comments pane" onWidth={(width) => dragWidth("right", width)} onCommit={onPaneWidthCommit} />}
      {panes.comments ? <CommentStream comments={comments} onCollapse={() => onPaneVisibility({ files: panes.files, comments: false })} onReset={onPaneReset} onOpenAnchor={openCommentAnchor} paneTab={paneTab} onPaneTab={onPaneTab} readingPaneScale={readingPaneScale} onReadingPaneScale={onReadingPaneScale} canvas={canvas} /> : <PaneRail side="right" label="Comments" onOpen={() => onPaneVisibility({ files: panes.files, comments: true })} />}
    </div>
  </section>;
}

