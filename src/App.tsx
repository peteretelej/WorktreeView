import { Fragment, useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore, type KeyboardEvent as ReactKeyboardEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { open } from "@tauri-apps/plugin-dialog";
import { isPermissionGranted, requestPermission, sendNotification } from "@tauri-apps/plugin-notification";
import { Blocks, ChevronsLeft, Clock, Download, FileCheck, FolderGit2, MessageSquare, ChevronDown, ChevronRight, CircleDot, Copy, CornerUpLeft, GitBranch, GitCommitHorizontal, HardDrive, Inbox, LoaderCircle, MessagesSquare, MoreVertical, Pin, PinOff, Plus, Search, Server, Settings as SettingsIcon, Trash2, X } from "lucide-react";
import { createNavigationHistory, DEFAULT_PORTAL_FILTERS, sameReviewTarget, type AppLocation, type BranchInventory, type BranchSummary, type ChangedFile, type CommitDetail, type CommitInfo, type GoneSurface, type RecordedKey, type RefInventory, type ReviewIdentity, type ReviewScope, type ReviewTarget, type ReviewsStateFilter, type SurfaceListing, type ThreadsStateFilter, type ThreadsVoiceFilter, type Worktree } from "./navigation";
import { autoReviewBase, workingChangesBase, type WorktreeReviewPreset } from "./reviewPresets";
import { arrivalChangeLabel, arrivalProjectLabel, arrivalSentenceBody, canDeliverArrival, olderArrivalsSuffix, type SettingsLoadState } from "./arrivals";
import { call, connectEventStream, connectionLabel, connectionSources, fallbackActiveRepo, mergeAttention, mergePortalActivity, mergePortalReviews, mergePortalThreadGroups, mergeSearchMatches, parseRepoStateKey, repoNameFromPath, repoStateKey, resolveSource, sourceForConnection, withoutServerProject, type RemoteSource, type ServerConnectionRow, type SourceResolver } from "./remote";
import { SettingsPage, addServerProject, applyTextScale, applyTheme, defaultSettings, getSettings, installSkillTarget, listServerConnections, listSkillTargets, persistSettings, removeServerProject, setServerProjectPinned, setSkillPrompt, MAX_PANE_WIDTH, MIN_PANE_WIDTH, type ChangedFilesView, type Settings } from "./settings";
import { skillPromptOf, type SkillTarget } from "./skillTargets";
import { DEFAULT_ZOOM, snapZoom, stepZoom, zoomShortcut } from "./zoom";
import { snapTextScale, stepTextScale } from "./textScale";
import { imageMimeForPath } from "./stream";
import { filterGoneSurfaces, goneSurfaceLabel, pinnedSurfaces, surfacePinIndex, surfaceRows, worktreeKey, type SurfaceRow } from "./surfaces";
import { ATTENTION_TABS, attentionAge, attentionPreview, attentionRows, attentionStatus, attentionTabCounts, groupedChangeLabel, isNarrowAttention, requestStatusLabel, reviewsBackLabel, rowsForAttentionTab, type AttentionCategory, type AttentionQueue, type AttentionRow, type RequestChange, type ReviewRequestRow } from "./requests.ts";
import { normalizeReviewsSearch, normalizeThreadsText, threadIdentityRef, type PortalActivityEvent, type PortalReviewRow, type PortalSearchMatches, type PortalThreadDetail as PortalThreadRecord, type PortalThreadGroup, type ReviewIdentityRef } from "./portal.ts";
import { PortalActivityTab, PortalReviewsTab, PortalThreadDetail, PortalThreadsTab, useNow, usePaneWidth, type PortalActivityPayload, type PortalReviewsPayload, type PortalThreadPayload, type PortalThreadsPayload } from "./portal.tsx";
import { useReviewComments, canvasDocMatches, canvasDocTitle, type CanvasDocRow, type CanvasPaneContext, type PaneTab } from "./comments.tsx";
import { canonicalBaseSha } from "./comments.ts";
import { DeepLinkProvider, type CodeRef } from "./markdown.tsx";
import { buildReviewDeepLink, portalFiltersFromDeepLink, qualifyRemoteWorktreePath, serverQueryValue, shouldProcessDeepLinkEvent, type DeepLinkEvent, type ResolvedDeepLink } from "./deepLink.ts";
import { copyText } from "./clipboard";
import { BrandMark, CopyButton, Empty, Pager, TopBar, UpdatedStamp } from "./ui";
import { BaseBranchSelect, BRANCH_PAGE_SIZE, parseHunks, patchIdentityOf, sameReview, DiffToggles, ReviewView, type DiffPreferences, type FileContent, type FilePatch, type ReviewIndex } from "./review";
import { HistoryView, type CommitPage, type HistoryEntry, type HistoryState } from "./history";
import "./App.css";

import { authorInitials, changesLabel, compactAge, errorCodeOf, errorMessage, isDefaultRow, isMainBranchRow, isUnavailableProjectCode, originSlug, relativeTime, shortToken, STALE_AFTER_SECONDS, type CommandError } from "./format";
import { unwrapLoad, type RemoteLoad, type RemoteLoadState } from "./remoteLoads";
type Repo = { path: string; name: string; worktrees: Worktree[]; pinned_at: number | null; connectionId?: number | null };
type SearchResult = { repo: Repo; worktree?: Worktree };
// One project's last read failure: the code separates an unavailable
// project (recovery actions on the project page) from other failures.
type RepoError = { message: string; code: string };
// One remote project's health, from the phase-2 load envelope: badges
// render from this recorded state and never from inferred errors.
type RemoteHealth = { state: RemoteLoadState; message: string | null };
// One palette row: the in-memory repo/worktree search or a store-search
// match; sections render as labels between the rows of one paged list.
type PaletteRow = { section: "repos"; result: SearchResult } | { section: "comments"; match: PortalSearchMatches["comments"][number] } | { section: "requests"; match: PortalSearchMatches["requests"][number] } | { section: "commits"; match: PortalSearchMatches["commits"][number] } | { section: "docs"; doc: CanvasDocRow; connectionId: number | null };
const PALETTE_SECTION_LABELS: Record<PaletteRow["section"], string> = { repos: "Repositories and worktrees", comments: "Threads and comments", requests: "Requests", commits: "Commits", docs: "Canvas docs (opened repos)" };
type WorktreeStatus = { path: string; changes: number | null };
type OverviewTab = "worktrees" | "branches" | "remote" | "archived";
// Mirrors the payload of the Rust `submission-received` event.
type SubmissionArrival = { repo_path: string; base_sha: string; target_key: string; target_kind: "worktree" | "head"; submission_id: number; agent_name: string };
// One arrival-cue entry: a delivered submission or an announce moment;
// both carry the review identity the cue's open action lands on.
type ArrivalEntry = { moment: "delivery" | "announce"; repo_path: string; base_sha: string; target_key: string; target_kind: "worktree" | "head"; actor: string; connectionId?: number | null };
// Mirrors the payload of the Rust `comment-changed` event.
type CommentChange = { repo_path: string; base_sha: string; target_key: string; target_kind: "worktree" | "head"; comment_id: number; action: "created" | "replied" | "resolved" | "unresolved" | "edited" | "deleted"; agent_name: string };
// Mirrors the payload of the Rust `project-refreshed` event.
type ProjectRefresh = { repo_path: string };

const WORKTREE_PAGE_SIZE = 100;
const SEARCH_PAGE_SIZE = 50;
const COMMIT_PAGE_SIZE = 100;
const PATCH_CACHE_LIMIT = 32;
// File content serves both context expansion and the full-file view; kept
// smaller than the patch cache since whole files outweigh patches.
const FILE_CONTENT_CACHE_LIMIT = 8;
// Jump targets land just below the stream's top padding.
// The file view tokenizes in bounded chunks so a huge file swaps tokens in
// progressively instead of waiting on one oversized worker round trip.
// Sidebar children stay scannable: pinned surfaces plus the most recently
// committed worktrees; everything else lives on the project overview.
const OVERVIEW_TABS: Array<{ id: OverviewTab; label: string; filter: string; pager: string; pageSize: number }> = [
  { id: "worktrees", label: "Worktrees", filter: "Filter worktrees", pager: "Worktree pages", pageSize: WORKTREE_PAGE_SIZE },
  { id: "branches", label: "Branches", filter: "Filter branches", pager: "Branch pages", pageSize: BRANCH_PAGE_SIZE },
  { id: "remote", label: "Remote", filter: "Filter remote branches", pager: "Remote branch pages", pageSize: BRANCH_PAGE_SIZE },
  { id: "archived", label: "Archived", filter: "Filter archived", pager: "Archived pages", pageSize: BRANCH_PAGE_SIZE },
];

// Cadence of the overview's quiet local re-read; focus reloads immediately.
const OVERVIEW_RELOAD_INTERVAL_MS = 20000;

function normalizeSettings(loaded: Settings): Settings {
  return {
    ...loaded,
    zoom: snapZoom(loaded.zoom),
    text_scale: snapTextScale(loaded.text_scale),
    reading_pane_scale: snapTextScale(loaded.reading_pane_scale),
  };
}

// Zoom is applied to the whole webview; a failure (browser preview, refused
// call) keeps the current scale, so the call is best-effort.
async function applyZoom(zoom: number) {
  try { await getCurrentWebview().setZoom(zoom); } catch { /* keep the current zoom */ }
}


function findRepo(list: Repo[], repoPath: string, connectionId?: number | null): Repo | undefined {
  if (connectionId === null) {
    return list.find((item) => item.path === repoPath && (item.connectionId ?? null) === null);
  }
  if (connectionId !== undefined) {
    return list.find((item) => item.path === repoPath && item.connectionId === connectionId);
  }
  return list.find((item) => item.path === repoPath && (item.connectionId ?? null) === null)
    ?? list.find((item) => item.path === repoPath);
}

function commitTargetOf(commit: CommitInfo): ReviewTarget { return { kind: "commit", sha: commit.sha, parents: commit.parents, defaultBaseAncestor: commit.default_base_ancestor }; }
// The commits bar follows the active ref: the history surface's start point,
// the reviewed worktree or branch, or the selected inbox worktree. A commit
// review holds whatever ref the commit was reached from, so the bar keeps
// showing that ref's history instead of narrowing to the commit's ancestors.
function historyAnchorOf(location: AppLocation, activeRepo: Repo | undefined, selectedWorktreePath: string): HistoryEntry | null {
  if (location.kind === "commit-history") return { repoPath: location.repoPath, startPointLabel: location.startPointLabel, worktreePath: location.worktreePath ?? undefined, startRef: location.startRef ?? undefined, connectionId: location.connectionId ?? null };
  if (location.kind === "review") {
    const target = location.identity.target;
    if (target.kind === "worktree") return { repoPath: location.identity.repoPath, startPointLabel: shortToken(target.worktree.branch), worktreePath: target.worktree.path, connectionId: location.identity.connectionId ?? null };
    if (target.kind === "ref") return { repoPath: location.identity.repoPath, startPointLabel: shortToken(target.name), startRef: target.name, connectionId: location.identity.connectionId ?? null };
    return null;
  }
  if ((location.kind === "inbox" || location.kind === "portal") && activeRepo) {
    const worktree = activeRepo.worktrees.find((item) => item.path === selectedWorktreePath) ?? activeRepo.worktrees[0];
    return worktree ? { repoPath: activeRepo.path, startPointLabel: shortToken(worktree.branch), worktreePath: worktree.path, connectionId: activeRepo.connectionId ?? null } : null;
  }
  return null;
}
function historyKeyOf(entry: { repoPath: string; startPointLabel: string; worktreePath?: string; startRef?: string; connectionId?: number | null } | null) { return entry ? `${entry.connectionId ?? ""}\0${entry.repoPath}\0${entry.startPointLabel}\0${entry.worktreePath ?? ""}\0${entry.startRef ?? ""}` : ""; }
function refsScopeKey(identity: ReviewIdentity): string {
  const repoKey = repoStateKey(identity.repoPath, identity.connectionId ?? null);
  const target = identity.target;
  const targetPart = target.kind === "worktree"
    ? `worktree:${worktreeKey(target.worktree.path)}:${target.worktree.branch}`
    : target.kind === "ref"
      ? `ref:${target.name}`
      : `commit:${target.sha}`;
  return `${repoKey}\0${targetPart}`;
}

// Tags merged rows with the owning connection (null for the local
// backend): the field rides along structurally and id-keyed detail opens
// read it to pick the source.
function tagGroups(groups: PortalThreadGroup[], source: RemoteSource): PortalThreadGroup[] {
  const connectionId = source.kind === "server" ? source.connectionId : null;
  return groups.map((group) => ({ ...group, connection_id: connectionId, threads: group.threads.map((thread) => ({ ...thread, connection_id: connectionId })) }));
}
function tagEvents(events: PortalActivityEvent[], source: RemoteSource): PortalActivityEvent[] {
  const connectionId = source.kind === "server" ? source.connectionId : null;
  return events.map((event) => ({ ...event, connection_id: connectionId }));
}
function tagReviews(rows: PortalReviewRow[], source: RemoteSource): PortalReviewRow[] {
  const connectionId = source.kind === "server" ? source.connectionId : null;
  return rows.map((row) => ({ ...row, connection_id: connectionId }));
}
function tagAttention(queue: AttentionQueue, source: RemoteSource): AttentionQueue {
  const connectionId = source.kind === "server" ? source.connectionId : null;
  return {
    repos: queue.repos.map((group) => ({
      ...group,
      connection_id: connectionId,
      rows: group.rows.map((row) => ({ ...row, connection_id: connectionId })),
    })),
  };
}

function App() {
  const [repos, setRepos] = useState<Repo[]>([]); const [activeRepoPath, setActiveRepoPath] = useState(""); const [activeRepoConnectionId, setActiveRepoConnectionId] = useState<number | null>(null); const [selectedWorktreePath, setSelectedWorktreePath] = useState("");
  const activeRepoPathRef = useRef(activeRepoPath);
  const activeRepoConnectionIdRef = useRef(activeRepoConnectionId);
  function selectActiveRepo(repoPath: string, connectionId: number | null = null) {
    activeRepoPathRef.current = repoPath;
    activeRepoConnectionIdRef.current = connectionId;
    setActiveRepoPath(repoPath);
    setActiveRepoConnectionId(connectionId);
  }
  const [loading, setLoading] = useState(true); const [opening, setOpening] = useState(false); const [loadError, setLoadError] = useState(""); const [operationError, setOperationError] = useState(""); const [repoErrors, setRepoErrors] = useState<Record<string, RepoError>>({}); const [hydratingRepos, setHydratingRepos] = useState<Record<string, number>>({});
  const [collapsed, setCollapsed] = useState(false); const [paletteOpen, setPaletteOpen] = useState(false); const [query, setQuery] = useState(""); const [searchPage, setSearchPage] = useState(0);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const narrowNav = useMemo(() => window.matchMedia("(max-width: 960px)"), []);
  function toggleNavigator() {
    if (narrowNav.matches) setDrawerOpen((value) => !value);
    else setCollapsed((value) => !value);
  }
  useEffect(() => {
    function close() { setDrawerOpen(false); }
    function escape(event: KeyboardEvent) { if (event.key === "Escape") close(); }
    narrowNav.addEventListener("change", close);
    window.addEventListener("keydown", escape);
    return () => {
      narrowNav.removeEventListener("change", close);
      window.removeEventListener("keydown", escape);
    };
  }, [narrowNav]);
  const [refs, setRefs] = useState<RefInventory>({ heads: [], remotes: [], tags: [], default_base: null }); const [reviewIndex, setReviewIndex] = useState<ReviewIndex | null>(null); const [reviewLoading, setReviewLoading] = useState(false); const [patch, setPatch] = useState<FilePatch | null>(null); const [patchError, setPatchError] = useState(""); const [patchLoading, setPatchLoading] = useState(false); const [fetchingBranchObjects, setFetchingBranchObjects] = useState(false);
  const [fileContent, setFileContent] = useState<FileContent | null>(null); const [fileContentError, setFileContentError] = useState(""); const [fileContentLoading, setFileContentLoading] = useState(false); const [fileImageSrc, setFileImageSrc] = useState<string | null>(null); const [fileImageError, setFileImageError] = useState(""); const [fileImageLoading, setFileImageLoading] = useState(false);
  const fileImageSrcRef = useRef<string | null>(null);
  function setFileImage(next: string | null) {
    // Blob URLs are hand-managed: revoke the one being replaced or cleared.
    if (fileImageSrcRef.current) URL.revokeObjectURL(fileImageSrcRef.current);
    fileImageSrcRef.current = next;
    setFileImageSrc(next);
  }
  const isImageFile = (file: ChangedFile) => imageMimeForPath(file.path) !== null;
  const [expandedRepos, setExpandedRepos] = useState<Record<string, boolean>>({}); const [surfaces, setSurfaces] = useState<Record<string, SurfaceListing>>({}); const [overviewTab, setOverviewTab] = useState<OverviewTab>("worktrees"); const [overviewQuery, setOverviewQuery] = useState(""); const [overviewPage, setOverviewPage] = useState(0); const [fetchingRepos, setFetchingRepos] = useState<Record<string, boolean>>({});
  // Remote projects' health keyed by their stored identity string, and the
  // projects whose OS-open action hid after a typed copy-to-temp failure.
  const [remoteHealth, setRemoteHealth] = useState<Record<string, RemoteHealth>>({}); const [osOpenUnavailable, setOsOpenUnavailable] = useState<Record<string, boolean>>({});
  // The add-project remote form: host, optional user and port, POSIX path.
  const [addRemoteOpen, setAddRemoteOpen] = useState(false); const [addingRemote, setAddingRemote] = useState(false); const [addRemoteError, setAddRemoteError] = useState(""); const [addRemoteForm, setAddRemoteForm] = useState({ host: "", user: "", port: "", path: "" }); const addRemoteRef = useRef<HTMLDialogElement>(null);
  const [history, setHistory] = useState<HistoryState | null>(null); const [historyRefs, setHistoryRefs] = useState<RefInventory>({ heads: [], remotes: [], tags: [], default_base: null }); const [worktreeStatuses, setWorktreeStatuses] = useState<Record<string, WorktreeStatus[] | null>>({}); const [statusNonce, setStatusNonce] = useState(0);
  const [inventories, setInventories] = useState<Record<string, BranchInventory | null>>({}); const [menuOpen, setMenuOpen] = useState(false); const [removeTarget, setRemoveTarget] = useState<Repo | null>(null); const [removing, setRemoving] = useState(false);
  const [settings, setSettings] = useState<Settings>(defaultSettings); const [settingsSaveError, setSettingsSaveError] = useState("");
  // Mirrors the latest settings including optimistic in-flight writes: field
  // writes compose against this rather than the render snapshot, so two
  // writes landing inside one persistence round-trip cannot revert each
  // other (the webview is the only settings writer).
  const settingsRef = useRef<Settings>(defaultSettings);
  const confirmedSettingsRef = useRef<Settings>(defaultSettings);
  const settingsSaveTailRef = useRef<Promise<void>>(Promise.resolve());
  const settingsWriteGenRef = useRef(0);
  // Arrivals wait for startup settings to settle before reading the master
  // toggle, and fail closed if the initial load fails until a save succeeds.
  const [settingsLoadState, setSettingsLoadState] = useState<SettingsLoadState>("pending");
  const settingsLoadStateRef = useRef<SettingsLoadState>("pending");
  const settingsReadyRef = useRef<Promise<void>>(Promise.resolve());
  const mountedRef = useRef(true);
  const [skillTargets, setSkillTargets] = useState<SkillTarget[]>([]);
  const [skillInstalling, setSkillInstalling] = useState(false);
  const [skillInstallError, setSkillInstallError] = useState(false);
  useEffect(() => { let mounted = true; listSkillTargets().then((loaded) => { if (mounted) setSkillTargets(loaded); }).catch(() => { if (mounted) setSkillTargets([]); }); return () => { mounted = false; }; }, []);
  // The arrival cue holds deliveries and announces until opened or
  // dismissed, so it also records what happened while the window was
  // covered.
  const [arrivals, setArrivals] = useState<ArrivalEntry[]>([]);
  // Bumped when a submission arrives for the review identity the user is
  // reading: the open review's comment stream and submissions strip reload
  // from it without navigating away and back. The request twin does the
  // same for the header's request strip when a server streams a
  // review-request change for the open review.
  const [reviewRefreshTick, setReviewRefreshTick] = useState(0);
  const [requestRefreshTick, setRequestRefreshTick] = useState(0);
  // One landing for opening a canvas document's pinned surface: resolve the
  // live worktree when the doc pins one, else open the pinned head as a
  // recorded identity; optionally focus the document's own comment.
  function openCanvasDoc(
    doc: CanvasDocRow,
    focusedCommentId: number | null = null,
    reference?: CodeRef,
    connectionId: number | null = null,
    prefetchedWorktrees?: Worktree[],
    fallbackHeadSha?: string | null,
  ): boolean {
    const preset = { base: doc.base_sha, scope: "committed" as ReviewScope, recordedKey: { targetKey: doc.target_key, targetKind: doc.target_kind === "worktree" ? ("worktree" as const) : ("head" as const) }, connectionId };
    if (doc.target_kind === "worktree") {
      const repo = findRepo(reposRef.current, doc.repo_path, connectionId) ?? findRepo(allRepos, doc.repo_path, connectionId);
      const worktree = (prefetchedWorktrees ?? repo?.worktrees)?.find((item) => worktreeKey(item.path) === worktreeKey(doc.target_key));
      if (worktree) {
        // The opened surface lands the reference jump itself (the effect below
        // keys the recorded identity, which covers both worktree and head pins).
        if (reference) setCanvasJump({ filePath: reference.path, line: reference.start, sha: doc.target_key, doc, nonce: nextDeepLinkNonce(), connectionId });
        void openReview({ kind: "worktree", worktree }, doc.repo_path, { ...preset, recordedKey: { targetKey: doc.target_key, targetKind: "worktree" } }, undefined, focusedCommentId);
        return true;
      }
      // The pinned worktree is gone; open its recorded head when one was
      // stored, else surface an error rather than failing silently.
      const fallback = [fallbackHeadSha, doc.target_key].find((candidate): candidate is string => Boolean(candidate && /^[0-9a-f]{40}$/i.test(candidate)));
      if (!fallback) {
        setOperationError("The canvas document's pinned worktree is no longer available.");
        return false;
      }
      if (reference) setCanvasJump({ filePath: reference.path, line: reference.start, sha: doc.target_key, doc, nonce: nextDeepLinkNonce(), connectionId });
      void openReview({ kind: "commit", sha: fallback, parents: [], defaultBaseAncestor: false }, doc.repo_path, { base: doc.base_sha, scope: "committed", recordedKey: { targetKey: doc.target_key, targetKind: "worktree" }, connectionId }, undefined, focusedCommentId);
      return true;
    }
    if (reference) setCanvasJump({ filePath: reference.path, line: reference.start, sha: doc.target_key, doc, nonce: nextDeepLinkNonce(), connectionId });
    void openReview({ kind: "commit", sha: doc.target_key, parents: [], defaultBaseAncestor: false }, doc.repo_path, preset, undefined, focusedCommentId);
    return true;
  }
  // Does the open review surface carry the document's pinned revision?
  function reviewIsDocSurface(doc: CanvasDocRow, connectionId: number | null = null): boolean {
    if (!reviewLocation || reviewLocation.identity.repoPath !== doc.repo_path || (reviewLocation.identity.connectionId ?? null) !== connectionId || !reviewIndex || reviewIndex.error) return false;
    if (canonicalBaseSha(reviewIndex.base_sha) !== canonicalBaseSha(doc.base_sha)) return false;
    const target = reviewLocation.identity.target;
    if (doc.target_kind === "worktree") return target.kind === "worktree" && target.worktree.path === doc.target_key;
    return target.kind === "commit" && target.sha === doc.target_key;
  }
  // A canvas document's code reference resolves against the document's
  // pinned revision: jump in place when this surface carries it, open the
  // cited revision for a cross-commit reference, else open the pinned
  // surface first and land the jump there.
  function openCanvasCodeRef(doc: CanvasDocRow, reference: CodeRef, connectionId: number | null = null) {
    if (reference.sha) {
      setCanvasJump({ filePath: reference.path, line: reference.start, sha: reference.sha, doc, nonce: nextDeepLinkNonce(), connectionId });
      void openReview({ kind: "commit", sha: reference.sha, parents: [], defaultBaseAncestor: false }, doc.repo_path, { base: "empty-tree", scope: "committed", recordedKey: { targetKey: reference.sha, targetKind: "head" }, connectionId });
      return;
    }
    if (reviewIsDocSurface(doc, connectionId)) {
      const identity = reviewLocation!.identity;
      if (selectedFile?.path !== reference.path) {
        nav.replace({ ...reviewLocation!, selectedFile: { path: reference.path, status: "added", untracked: false } });
        void selectFile({ path: reference.path, status: "added", untracked: false }, identity);
      }
      setCanvasAnchorJump({ filePath: reference.path, line: reference.start, nonce: nextDeepLinkNonce() });
      return;
    }
    openCanvasDoc(doc, null, reference, connectionId);
  }
  const [paneTab, setPaneTab] = useState<PaneTab>("comments");
  // Canvas documents per repo, and an in-flight reference jump: opening one
  // navigates to the document's pinned surface, selects the cited file, and
  // hands the line to the patch pane's anchor consumer.
  const [canvasDocs, setCanvasDocs] = useState<Record<string, CanvasDocRow[]>>({});
  const [canvasJump, setCanvasJump] = useState<{ doc: CanvasDocRow; filePath: string; line: number; sha: string | null; nonce: number; connectionId: number | null } | null>(null);
  // Once the pinned surface is open and the cited file selected, the jump
  // hands its line to the patch pane's anchor consumer and clears itself,
  // so later manual file selections are never fought by the effect.
  const [canvasAnchorJump, setCanvasAnchorJump] = useState<{ filePath: string; line: number; view?: "diff" | "file"; nonce: number } | null>(null);
  const [targetedCanvasDoc, setTargetedCanvasDoc] = useState<{ id: number; repoPath: string; connectionId: number | null; nonce: number } | null>(null);
  const [pendingReviewJump, setPendingReviewJump] = useState<{ session: number; repoPath: string; connectionId: number | null; file: string; line: number; view: "diff" | "file"; nonce: number } | null>(null);
  const [pendingHistorySelect, setPendingHistorySelect] = useState<{ id: number; repoPath: string; connectionId: number | null; startPointLabel: string; startRef: string | null; worktreePath: string | null; commit: string | null; selectedCommitSha: string | null; file: string | null; rawUrl: string; phase: "select_commit" | "resolving_commit" | "select_file" } | null>(null);
  const [pendingDeepLinkConfirm, setPendingDeepLinkConfirm] = useState<{ id: number; path: string; rawUrl: string; targetSummary: string; busy: boolean } | null>(null);
  const [pendingDeepLinkFetch, setPendingDeepLinkFetch] = useState<{ id: number; repoPath: string; connectionId: number | null; missingRef: string; rawUrl: string; targetSummary: string; busy: boolean } | null>(null);
  const startupHydratedRef = useRef<Promise<void>>(Promise.resolve());
  const lastDeepLinkIdRef = useRef(0);
  const deepLinkDispatchGenRef = useRef(0);
  const deepLinkNavDepthRef = useRef(0);
  const deepLinkNonceRef = useRef(0);
  const attentionGenerationRef = useRef(0);
  const reviewSessionRef = useRef(0);
  const reviewIndexSessionRef = useRef(0);
  const pendingHistorySelectIdRef = useRef(0);
  const pendingDeepLinkConfirmIdRef = useRef(0);
  const pendingDeepLinkFetchIdRef = useRef(0);
  const deepLinkEventHandlerRef = useRef<(event: DeepLinkEvent) => Promise<void>>(async () => undefined);
  const deepLinkUrlHandlerRef = useRef<(url: string) => Promise<void>>(async () => undefined);
  const activeDeepLinkReviewRef = useRef<{ session: number; rawUrl: string; repoPath: string; connectionId: number | null; missingRefHint: string; targetSummary: string } | null>(null);
  const activeDeepLinkHistoryRef = useRef<{ rawUrl: string; repoPath: string; connectionId: number | null; startPointLabel: string; missingRefHint: string; targetSummary: string } | null>(null);
  function updatePendingHistorySelect(next: { id: number; repoPath: string; connectionId: number | null; startPointLabel: string; startRef: string | null; worktreePath: string | null; commit: string | null; selectedCommitSha: string | null; file: string | null; rawUrl: string; phase: "select_commit" | "resolving_commit" | "select_file" } | null) {
    pendingHistorySelectIdRef.current = next?.id ?? 0;
    setPendingHistorySelect(next);
  }
  function updatePendingDeepLinkConfirm(next: { id: number; path: string; rawUrl: string; targetSummary: string; busy: boolean } | null) {
    pendingDeepLinkConfirmIdRef.current = next?.id ?? 0;
    setPendingDeepLinkConfirm(next);
  }
  function updatePendingDeepLinkFetch(next: { id: number; repoPath: string; connectionId: number | null; missingRef: string; rawUrl: string; targetSummary: string; busy: boolean } | null) {
    pendingDeepLinkFetchIdRef.current = next?.id ?? 0;
    setPendingDeepLinkFetch(next);
  }
  function invalidateDeepLinkDispatch() {
    if (deepLinkNavDepthRef.current === 0) ++deepLinkDispatchGenRef.current;
  }
  function runDeepLinkNav<T>(fn: () => T): T {
    deepLinkNavDepthRef.current += 1;
    try {
      return fn();
    } finally {
      deepLinkNavDepthRef.current -= 1;
    }
  }
  const canvasDocsNonce = useRef(0);
  // When each project's local overview data was last re-read, in epoch
  // milliseconds: the header's freshness stamp reads from this.
  const [refreshedAt, setRefreshedAt] = useState<Record<string, number>>({});
  const [attention, setAttention] = useState<AttentionQueue | null>(null);
  const [portalReviews, setPortalReviews] = useState<(PortalReviewsPayload & { scopeKey: string }) | null>(null);
  const [portalThreads, setPortalThreads] = useState<(PortalThreadsPayload & { scopeKey: string }) | null>(null);
  const [portalActivity, setPortalActivity] = useState<(PortalActivityPayload & { scopeKey: string }) | null>(null);
  const [markingSeen, setMarkingSeen] = useState(false);
  const [portalThread, setPortalThread] = useState<PortalThreadPayload>({ connectionId: null, detail: null, loading: false, error: "" });
  const [portalSearch, setPortalSearch] = useState<PortalSearchMatches | null>(null);
  const [threadsNonce, setThreadsNonce] = useState(0);
  const [connections, setConnections] = useState<ServerConnectionRow[]>([]);
  const [remoteWorktrees, setRemoteWorktrees] = useState<Record<string, Worktree[]>>({});
  const [addingFor, setAddingFor] = useState<number | null>(null);
  const [addPath, setAddPath] = useState("");
  const [addingProject, setAddingProject] = useState(false);
  const paletteRef = useRef<HTMLDialogElement>(null); const paletteOpenerRef = useRef<HTMLElement | null>(null);
  const menuAnchorRef = useRef<HTMLDivElement | null>(null); const confirmRef = useRef<HTMLDialogElement>(null);
  const indexGenerationRef = useRef(0); const patchGenerationRef = useRef(0); const reviewIdentityRef = useRef<ReviewIdentity | null>(null); const patchIdentityRef = useRef(""); const patchCacheRef = useRef(new Map<string, FilePatch>()); const contentCacheRef = useRef(new Map<string, FileContent>()); const contentGenerationRef = useRef(0); const contentIdentityRef = useRef(""); const contentInFlightRef = useRef(false); const historyGenerationRef = useRef(0); const lastBaseRef = useRef<{ repoPath: string; connectionId: number | null; base: string } | null>(null); const refsScopeRef = useRef<{ key: string; repoKey: string; status: "loading" } | { key: string; repoKey: string; status: "loaded"; refs: RefInventory } | null>(null); const refsGenerationRef = useRef(0); const navigateRef = useRef<(delta: number) => void>(() => undefined); const zoomActionsRef = useRef<{ step: (direction: 1 | -1) => void; reset: () => void }>({ step: () => undefined, reset: () => undefined });
  const paneToggleRef = useRef<() => void>(() => undefined);
  const imageGenerationRef = useRef(0);
  const imageIdentityRef = useRef("");
  const imageInFlightRef = useRef(false);
  const [nav] = useState(createNavigationHistory);
  const location = useSyncExternalStore(nav.subscribe, nav.current);
  useEffect(() => { setDrawerOpen(false); }, [location, activeRepoPath, activeRepoConnectionId]);
  const reviewLocation = location.kind === "review" ? location : null;
  const historyLocation = location.kind === "commit-history" ? location : null;
  const portalLocation = location.kind === "portal" ? location : null;
  const threadLocation = location.kind === "thread" ? location : null;
  const settingsLocation = location.kind === "settings" ? location : null;
  const reviewTarget = reviewLocation?.identity.target ?? null;
  const base = reviewLocation?.identity.base ?? "";
  const scope = reviewLocation?.identity.scope ?? "all";
  const reversed = reviewLocation?.identity.reversed ?? false;
  // Opening or retargeting a review pushes its location before list_refs
  // resolves the base; holding the review's previous base keeps the base
  // picker and swap control from flashing "No base selected" in between.
  const displayBase = base || (reviewLoading && lastBaseRef.current?.repoPath === reviewLocation?.identity.repoPath && lastBaseRef.current?.connectionId === (reviewLocation?.identity.connectionId ?? null) ? lastBaseRef.current?.base ?? "" : "");
  const selectedFile = reviewLocation?.selectedFile ?? historyLocation?.selectedFile ?? null;
  const allRepos = useMemo(() => [...repos, ...connections.flatMap((connection) => connection.projects.map((project): Repo => ({ path: project.repo_path, name: repoNameFromPath(project.repo_path), worktrees: remoteWorktrees[repoStateKey(project.repo_path, connection.id)] ?? [], pinned_at: project.pinned ? 1 : null, connectionId: connection.id })))], [repos, connections, remoteWorktrees]);
  const connectionsRef = useRef(connections); const localPathsRef = useRef(repos.map((repo) => repo.path));
  function resolveRepoSourceFor(repoPath: string, connectionId?: number | null): RemoteSource {
    return resolveSource(repoPath, localPathsRef.current, connectionsRef.current, connectionId);
  }
  function sourceResolverFor(connectionId?: number | null): SourceResolver {
    return (repoPath: string) => resolveRepoSourceFor(repoPath, connectionId);
  }
  const activeRepo = findRepo(allRepos, activeRepoPath, activeRepoConnectionId); const activeRepoEffectiveConnectionId = activeRepo?.connectionId ?? activeRepoConnectionId; const activeRepoKey = repoStateKey(activeRepoPath, activeRepoEffectiveConnectionId); const hydrating = Object.keys(hydratingRepos).length > 0; const activeRepoHydrating = activeRepo && activeRepoEffectiveConnectionId === null ? Boolean(hydratingRepos[activeRepo.path]) : false;
  const activeRepoError = activeRepo ? repoErrors[activeRepoKey] : undefined; const activeProjectUnavailable = activeRepoError !== undefined && isUnavailableProjectCode(activeRepoError.code);
  // Display names for cross-project rows; a project removed from the app
  // falls back to its path.
  const repoNames = useMemo(() => new Map(allRepos.map((repo) => [repo.path, repo.name])), [allRepos]);
  // The review page reads repo-scoped props from the reviewed project, not
  // the active one: a row opened for an unregistered project must not
  // inherit another repo's worktrees.
  const reviewRepo = reviewLocation ? findRepo(allRepos, reviewLocation.identity.repoPath, reviewLocation.identity.connectionId) : null;
  const historyAnchor = historyAnchorOf(location, activeRepo, selectedWorktreePath); const historyAnchorKey = historyKeyOf(historyAnchor);
  // The comment layer attaches to whichever review identity is rendered:
  // the review surface's identity, or the commit history quick-look's.
  const commentIdentity: ReviewIdentity | null = reviewLocation?.identity ?? (historyLocation?.selectedCommit ? { repoPath: historyLocation.repoPath, base: historyLocation.selectedCommit.parents[0] ?? "empty-tree", target: commitTargetOf(historyLocation.selectedCommit), scope: "committed", reversed: false, connectionId: historyLocation.connectionId ?? null } : null);
  const commentConnectionIdRef = useRef<number | null>(commentIdentity?.connectionId ?? null);
  commentConnectionIdRef.current = commentIdentity?.connectionId ?? null;
  const commentPatchLines = useMemo(() => (patch && !patch.binary ? parseHunks(patch.text).flatMap((hunk) => hunk.lines) : []), [patch]);
  const commentFile = selectedFile && patch && !patch.binary ? { path: selectedFile.path, lines: commentPatchLines } : null;
  // The right pane: each tab reads its own remembered width; a drag applies
  // its live value directly on the review grid and only settings carry the
  // committed result. Canvas docs are repo-scoped so either surface can
  // list them.
  const paneWidth = paneTab === "canvas" ? settings.canvas_pane_width : settings.comments_pane_width;
  const filesWidth = settings.files_pane_width;
  const reviewCanvasContext = canvasContextFor(reviewLocation?.identity.repoPath, reviewLocation?.identity.connectionId);
  const historyCanvasContext = canvasContextFor(historyLocation?.repoPath, historyLocation?.connectionId);
  const reviewCanvasJump = canvasAnchorJump;
  // A reference jump lands in two steps: open the pinned surface, then
  // select the cited file; the patch pane consumes the line once its rows
  // render.
  useEffect(() => {
    const jump = canvasJump;
    if (!jump) return;
    if (!reviewLocation || reviewLocation.identity.repoPath !== jump.doc.repo_path || (reviewLocation.identity.connectionId ?? null) !== jump.connectionId) {
      setCanvasJump(null);
      return;
    }
    if (reviewLoading || !reviewIndex) return;
    if (reviewIndex.error) {
      setCanvasJump(null);
      return;
    }
    const recorded = reviewLocation.identity.recordedKey;
    if (recorded?.targetKey !== jump.sha) {
      setCanvasJump(null);
      return;
    }
    if (selectedFile?.path !== jump.filePath) {
      // selectFile loads the patch into state; the nav entry carries the
      // selection across reloads, exactly like a manual file click.
      nav.replace({ ...reviewLocation, selectedFile: { path: jump.filePath, status: "added", untracked: false } });
      void selectFile({ path: jump.filePath, status: "added", untracked: false }, reviewLocation.identity);
      return;
    }
    // Landed: hand the line to the patch pane once and release the jump, so
    // the effect never fights a later manual file selection.
    setCanvasAnchorJump({ filePath: jump.filePath, line: jump.line, nonce: jump.nonce });
    setCanvasJump(null);
  }, [canvasJump, reviewLocation, reviewLoading, reviewIndex, selectedFile?.path]);
  // A deep-link file jump mirrors canvasJump in two renders: select the file
  // once the review index settles, then hand line+view to PatchPaneImpl.
  useEffect(() => {
    const jump = pendingReviewJump;
    if (!jump) return;
    if (jump.session !== reviewSessionRef.current || !reviewLocation || reviewLocation.identity.repoPath !== jump.repoPath || (reviewLocation.identity.connectionId ?? null) !== jump.connectionId) {
      setPendingReviewJump(null);
      return;
    }
    if (reviewLoading || !reviewIndex || reviewIndexSessionRef.current !== jump.session) return;
    if (reviewIndex.error) {
      setPendingReviewJump(null);
      return;
    }
    const listed = reviewIndex.files.find((item) => item.path === jump.file);
    if (!listed && jump.view !== "file") {
      setPendingReviewJump(null);
      setOperationError(`File '${jump.file}' is not in this review's changed files.`);
      return;
    }
    const targetFile: ChangedFile = listed ?? { path: jump.file, status: "modified", untracked: false };
    if (selectedFile?.path !== targetFile.path) {
      nav.replace({ ...reviewLocation, selectedFile: targetFile });
      void selectFile(targetFile, reviewLocation.identity);
      return;
    }
    setCanvasAnchorJump({ filePath: targetFile.path, line: jump.line, view: jump.view, nonce: jump.nonce });
    setPendingReviewJump(null);
  }, [pendingReviewJump, reviewLocation, reviewLoading, reviewIndex, selectedFile?.path]);
  useEffect(() => {
    const active = activeDeepLinkReviewRef.current;
    if (!active) return;
    if (active.session !== reviewSessionRef.current) {
      activeDeepLinkReviewRef.current = null;
      return;
    }
    if (reviewLoading || !reviewIndex || reviewIndexSessionRef.current !== active.session) return;
    activeDeepLinkReviewRef.current = null;
    if (reviewIndex.error && reviewIndex.error_code === "unresolvable_ref") {
      setPendingReviewJump(null);
      updatePendingDeepLinkFetch({
        id: nextDeepLinkNonce(),
        repoPath: active.repoPath,
        connectionId: active.connectionId,
        missingRef: active.missingRefHint || "the requested ref",
        rawUrl: active.rawUrl,
        targetSummary: active.targetSummary,
        busy: false,
      });
    }
  }, [reviewIndex, reviewLoading, reviewLocation]);
  useEffect(() => {
    const active = activeDeepLinkHistoryRef.current;
    if (!active) return;
    if (!historyLocation || historyLocation.repoPath !== active.repoPath || (historyLocation.connectionId ?? null) !== active.connectionId || historyLocation.startPointLabel !== active.startPointLabel) {
      activeDeepLinkHistoryRef.current = null;
      return;
    }
    if (!history || history.loading) return;
    if (history.repoPath !== active.repoPath || (history.connectionId ?? null) !== active.connectionId || history.startPointLabel !== active.startPointLabel) return;
    activeDeepLinkHistoryRef.current = null;
    if (history.error && history.errorCode === "unresolvable_ref") {
      updatePendingHistorySelect(null);
      updatePendingDeepLinkFetch({
        id: nextDeepLinkNonce(),
        repoPath: active.repoPath,
        connectionId: active.connectionId,
        missingRef: active.missingRefHint || "the requested ref",
        rawUrl: active.rawUrl,
        targetSummary: active.targetSummary,
        busy: false,
      });
    }
  }, [history, historyLocation]);
  useEffect(() => {
    const pending = pendingHistorySelect;
    if (!pending) return;
    if (
      !historyLocation
      || historyLocation.repoPath !== pending.repoPath
      || (historyLocation.connectionId ?? null) !== pending.connectionId
      || historyLocation.startPointLabel !== pending.startPointLabel
      || (historyLocation.startRef ?? null) !== pending.startRef
      || (historyLocation.worktreePath ?? null) !== pending.worktreePath
    ) {
      updatePendingHistorySelect(null);
      return;
    }
    if (pending.phase === "select_commit") {
      if (!history || history.loading) return;
      if (history.repoPath !== pending.repoPath || (history.connectionId ?? null) !== pending.connectionId || history.startPointLabel !== pending.startPointLabel || (history.startRef ?? null) !== pending.startRef || (history.worktreePath ?? null) !== pending.worktreePath) return;
      if (history.error) {
        updatePendingHistorySelect(null);
        return;
      }
      if (pending.commit) {
        const wanted = pending.commit;
        const found = history.commits.find((item) => item.sha === wanted || item.sha.startsWith(wanted));
        if (found) {
          selectHistoryCommit(found);
          updatePendingHistorySelect(pending.file ? { ...pending, selectedCommitSha: found.sha, phase: "select_file" } : null);
          return;
        }
        const opId = pending.id;
        updatePendingHistorySelect({ ...pending, phase: "resolving_commit" });
        void (async () => {
          const stillOwns = () => {
            if (!mountedRef.current || pendingHistorySelectIdRef.current !== opId) return false;
            const live = nav.current();
            return live.kind === "commit-history"
              && live.repoPath === pending.repoPath
              && (live.connectionId ?? null) === pending.connectionId
              && live.startPointLabel === pending.startPointLabel
              && (live.startRef ?? null) === pending.startRef
              && (live.worktreePath ?? null) === pending.worktreePath;
          };
          try {
            const load = adoptLoad(pending.repoPath, await call<CommitDetail | RemoteLoad<CommitDetail>>("describe_commit", { path: pending.repoPath, rev: wanted }, resolveRepoSourceFor(pending.repoPath, pending.connectionId)));
            if (!stillOwns()) return;
            if (!load.data) {
              updatePendingHistorySelect(null);
              setOperationError(load.failure);
              return;
            }
            const detail = load.data;
            const info: CommitInfo = { sha: detail.sha, subject: detail.subject, author: detail.author, date: detail.date, refs: [], parents: detail.parents, default_base_ancestor: false };
            selectHistoryCommit(info);
            updatePendingHistorySelect(pending.file ? { ...pending, selectedCommitSha: info.sha, phase: "select_file" } : null);
          } catch (error) {
            if (!stillOwns()) return;
            updatePendingHistorySelect(null);
            if (errorCodeOf(error) === "unresolvable_ref") {
              updatePendingDeepLinkFetch({
                id: nextDeepLinkNonce(),
                repoPath: pending.repoPath,
                connectionId: pending.connectionId,
                missingRef: wanted,
                rawUrl: pending.rawUrl,
                targetSummary: `history for ${pending.repoPath}`,
                busy: false,
              });
            } else {
              setOperationError(errorMessage(error));
            }
          }
        })();
        return;
      }
      if (pending.file && history.commits.length > 0) {
        selectHistoryCommit(history.commits[0]);
        updatePendingHistorySelect({ ...pending, selectedCommitSha: history.commits[0].sha, phase: "select_file" });
        return;
      }
      updatePendingHistorySelect(null);
      return;
    }
    if (pending.phase === "select_file") {
      const selected = historyLocation.selectedCommit;
      if (!selected) return;
      if (pending.selectedCommitSha && selected.sha !== pending.selectedCommitSha) {
        updatePendingHistorySelect(null);
        return;
      }
      if (reviewLoading || !reviewIndex) return;
      const expectedIdentity: ReviewIdentity = {
        repoPath: historyLocation.repoPath,
        base: selected.parents[0] ?? "empty-tree",
        target: commitTargetOf(selected),
        scope: "committed",
        reversed: false,
        originRef: historyLocation.startRef ?? undefined,
        connectionId: historyLocation.connectionId ?? null,
      };
      if (!sameReview(reviewIdentityRef.current, expectedIdentity)) return;
      if (reviewIndex.error) {
        updatePendingHistorySelect(null);
        return;
      }
      const listed = pending.file ? reviewIndex.files.find((item) => item.path === pending.file) : undefined;
      if (listed) {
        openHistoryFile(listed);
      } else if (pending.file) {
        setOperationError(`File '${pending.file}' was not changed in that commit.`);
      }
      updatePendingHistorySelect(null);
    }
  }, [pendingHistorySelect, history, historyLocation, reviewLoading, reviewIndex]);
  // Canvas docs load per repo on first open and refresh when a comment
  // event for that repo arrives (documents are comments). Server backends do
  // not expose `list_canvas_docs` over HTTP, so skip it there.
  useEffect(() => {
    const repoPath = reviewLocation?.identity.repoPath ?? historyLocation?.repoPath;
    const connectionId = reviewLocation ? (reviewLocation.identity.connectionId ?? null) : (historyLocation?.connectionId ?? null);
    const stateKey = repoPath ? repoStateKey(repoPath, connectionId) : "";
    const source = repoPath ? resolveRepoSourceFor(repoPath, connectionId) : null;
    if (!repoPath || canvasDocs[stateKey] || !source || source.kind !== "local") return;
    const nonce = ++canvasDocsNonce.current;
    void call<CanvasDocRow[]>("list_canvas_docs", { repoPath }, source)
      .then((docs) => { if (nonce === canvasDocsNonce.current) setCanvasDocs((current) => ({ ...current, [stateKey]: docs })); })
      .catch(() => { if (nonce === canvasDocsNonce.current) setCanvasDocs((current) => ({ ...current, [stateKey]: [] })); });
  }, [reviewLocation?.identity.repoPath, reviewLocation?.identity.connectionId, historyLocation?.repoPath, historyLocation?.connectionId]);
  const comments = useReviewComments(commentIdentity, reviewIndex, commentFile, reversed, sourceResolverFor(commentIdentity?.connectionId));
  // The event listeners read the live comment layer and open repo path
  // through refs, so they subscribe once and never hold stale closures.
  const commentsRef = useRef(comments); const reposRef = useRef(repos);

  useEffect(() => {
    let mounted = true;
    mountedRef.current = true;
    let settleSettings!: () => void;
    settingsReadyRef.current = new Promise<void>((resolve) => { settleSettings = resolve; });
    let settleStartup!: () => void;
    startupHydratedRef.current = new Promise<void>((resolve) => { settleStartup = resolve; });
    const settingsPromise = (async () => {
      try {
        const nextSettings = normalizeSettings(await getSettings());
        if (!mounted || settingsLoadStateRef.current !== "pending") return;
        confirmedSettingsRef.current = nextSettings;
        settingsLoadStateRef.current = "loaded";
        setSettingsLoadState("loaded");
        if (settingsRef.current === defaultSettings) {
          applyTheme(nextSettings.theme);
          settingsRef.current = nextSettings;
          setSettings(nextSettings);
        }
      } catch (error) {
        if (!mounted) return;
        if (settingsLoadStateRef.current === "pending") {
          settingsLoadStateRef.current = "failed";
          setSettingsLoadState("failed");
        }
        setOperationError(errorMessage(error));
      } finally {
        settleSettings();
      }
    })();
    async function load() {
      try {
        const [loaded] = await Promise.all([invoke<Repo[]>("list_repos"), settingsPromise]);
        if (!mounted) return;
        setRepos(loaded);
        setActiveRepoPath((current) => loaded.some((repo) => repo.path === current) ? current : loaded[0]?.path ?? "");
        setHydratingRepos(Object.fromEntries(loaded.map((repo) => [repo.path, 1])));
        let loadedConnections: ServerConnectionRow[] = [];
        try {
          loadedConnections = await listServerConnections();
          if (mounted) setConnections(loadedConnections);
        } catch { /* the app stays local; the Servers page surfaces the failure */ }
        if (!mounted) return;
        // Sync live refs synchronously before releasing startup deep-link
        // drain so cold-start routes never see empty repo or connection state.
        localPathsRef.current = loaded.map((repo) => repo.path);
        connectionsRef.current = loadedConnections;
        reposRef.current = [
          ...loaded,
          ...loadedConnections.flatMap((connection) =>
            connection.projects.map((project): Repo => ({
              path: project.repo_path,
              name: repoNameFromPath(project.repo_path),
              worktrees: [],
              pinned_at: project.pinned ? 1 : null,
              connectionId: connection.id,
            })),
          ),
        ];
        setLoading(false);
        settleStartup();
        try {
          const pending = await invoke<DeepLinkEvent | null>("take_pending_deep_link");
          if (mounted && pending) void deepLinkEventHandlerRef.current(pending);
        } catch { /* ignore outside desktop runtime */ }
        for (let start = 0; start < loaded.length; start += 4) await Promise.all(loaded.slice(start, start + 4).map(async (repo) => { try { const load = adoptLoad(repo.path, await invoke<Worktree[] | RemoteLoad<Worktree[]>>("list_worktrees", { path: repo.path })); if (mounted) setRepos((current) => current.map((item) => item.path === repo.path ? { ...item, worktrees: load.data ?? [] } : item)); let listing: SurfaceListing = { gone: [], pinned: [] }; try { listing = adoptLoad(repo.path, await invoke<SurfaceListing | RemoteLoad<SurfaceListing>>("list_surfaces", { path: repo.path })).data ?? listing; } catch { listing = { gone: [], pinned: [] }; } if (mounted) setSurfaces((current) => ({ ...current, [repo.path]: listing })); } catch (error) { if (mounted) setRepoErrors((current) => ({ ...current, [repo.path]: { message: errorMessage(error), code: errorCodeOf(error) } })); } finally { if (mounted) setHydratingRepos((current) => { const count = current[repo.path] ?? 0; if (count > 1) return { ...current, [repo.path]: count - 1 }; const next = { ...current }; delete next[repo.path]; return next; }); } }));
      } catch (error) {
        await settingsPromise;
        settleStartup();
        if (mounted) { setLoadError(errorMessage(error)); setLoading(false); }
      }
    }
    void load();
    return () => { mounted = false; mountedRef.current = false; settleSettings(); settleStartup(); };
  }, []);
  // Warm-start deep links arrive via Tauri events from single-instance
  // handoff or macOS OpenUrl; gate behind startup hydration and dispatch
  // through the render-updated ref so closures never go stale.
  useEffect(() => {
    let disposed = false;
    const subscription = listen<DeepLinkEvent>("deep-link-received", (event) => {
      if (disposed) return;
      void deepLinkEventHandlerRef.current(event.payload);
    });
    return () => { disposed = true; void subscription.then((unsubscribe) => unsubscribe()); };
  }, []);
  useEffect(() => {
    if (connections.length === 0) return;
    let cancelled = false;
    void (async () => {
      const projects = connections.flatMap((connection) => connection.projects.map((project) => ({ connectionId: connection.id, repoPath: project.repo_path })));
      for (let start = 0; start < projects.length; start += 4) {
        await Promise.all(projects.slice(start, start + 4).map(async (project) => {
          const source = sourceForConnection(project.connectionId, connections);
          const stateKey = repoStateKey(project.repoPath, project.connectionId);
          try {
            const worktrees = await call<Worktree[]>("list_worktrees", { path: project.repoPath }, source);
            if (!cancelled) setRemoteWorktrees((current) => ({ ...current, [stateKey]: worktrees }));
          } catch {
            if (!cancelled) setRemoteWorktrees((current) => ({ ...current, [stateKey]: [] }));
          }
          let listing: SurfaceListing = { gone: [], pinned: [] };
          try { listing = await call<SurfaceListing>("list_surfaces", { path: project.repoPath }, source); } catch { listing = { gone: [], pinned: [] }; }
          if (!cancelled) setSurfaces((current) => ({ ...current, [stateKey]: listing }));
        }));
      }
    })();
    return () => { cancelled = true; };
  }, [connections]);
  useEffect(() => { if (!activeRepo) { setSelectedWorktreePath(""); return; } setSelectedWorktreePath((current) => activeRepo.worktrees.some((worktree) => worktree.path === current) ? current : activeRepo.worktrees[0]?.path ?? ""); }, [activeRepo]);
  // The overview's change badges come from one bounded status probe per
  // worktree; they refresh when the repo activates, its worktree count
  // changes, the project reloads (focus, the quiet interval, or an agent
  // ping), or a fetch asks for a fresh pass. A successful probe also
  // stamps the freshness: the stamp marks the last local read, never the
  // last fetch.
  useEffect(() => {
    const repoPath = activeRepoPath;
    const connectionId = activeRepoEffectiveConnectionId;
    const stateKey = activeRepoKey;
    const worktreeCount = activeRepo?.worktrees.length ?? 0;
    if (!repoPath || worktreeCount === 0) return;
    let cancelled = false;
    void (async () => {
      try {
        const load = adoptLoad(repoPath, await call<WorktreeStatus[] | RemoteLoad<WorktreeStatus[]>>("list_worktree_status", { path: repoPath }, resolveRepoSourceFor(repoPath, connectionId)));
        if (!cancelled) {
          setWorktreeStatuses((current) => ({ ...current, [stateKey]: load.data }));
          // The freshness stamp marks the last local read; an offline remote
          // load carries no data and never counts as one.
          if (load.data) setRefreshedAt((current) => ({ ...current, [stateKey]: Date.now() }));
        }
      } catch {
        if (!cancelled) setWorktreeStatuses((current) => ({ ...current, [stateKey]: null }));
      }
    })();
    return () => { cancelled = true; };
  }, [activeRepoPath, activeRepoEffectiveConnectionId, activeRepoKey, activeRepo?.worktrees.length, statusNonce]);
  // The overview's history and sync columns come from one for-each-ref pass
  // per repo; they share the status probe's refresh triggers.
  useEffect(() => {
    if (!activeRepo) return;
    const repoPath = activeRepo.path;
    const connectionId = activeRepo.connectionId ?? null;
    const stateKey = repoStateKey(repoPath, connectionId);
    let cancelled = false;
    void (async () => {
      try {
        const load = adoptLoad(repoPath, await call<BranchInventory | RemoteLoad<BranchInventory>>("get_branch_inventory", { path: repoPath }, resolveRepoSourceFor(repoPath, connectionId)));
        if (!cancelled) setInventories((current) => ({ ...current, [stateKey]: load.data }));
      } catch {
        if (!cancelled) setInventories((current) => ({ ...current, [stateKey]: null }));
      }
    })();
    return () => { cancelled = true; };
  }, [activeRepo?.path, activeRepo?.connectionId, statusNonce]);
  // Agents edit worktrees and commit while the window is away or idle, so
  // the open project re-reads its local state on focus and on a quiet
  // interval. That pass is read-only Git; the network fetch stays a
  // deliberate action and never runs on this path.
  const relistRef = useRef(relistProject);
  useEffect(() => { relistRef.current = relistProject; });
  useEffect(() => {
    if (!activeRepo) return;
    const repoPath = activeRepo.path;
    const connectionId = activeRepo.connectionId ?? null;
    let inFlight = false;
    async function reloadIfVisible() {
      if (document.hidden || inFlight) return;
      inFlight = true;
      try { await relistRef.current(repoPath, connectionId); } finally { inFlight = false; }
    }
    const reloadSoon = () => { void reloadIfVisible(); };
    window.addEventListener("focus", reloadSoon);
    document.addEventListener("visibilitychange", reloadSoon);
    const timer = window.setInterval(() => void reloadIfVisible(), OVERVIEW_RELOAD_INTERVAL_MS);
    return () => {
      window.removeEventListener("focus", reloadSoon);
      document.removeEventListener("visibilitychange", reloadSoon);
      window.clearInterval(timer);
    };
  }, [activeRepo?.path, activeRepo?.connectionId]);
  useEffect(() => { setOverviewTab("worktrees"); setOverviewQuery(""); setOverviewPage(0); }, [activeRepoPath, activeRepoEffectiveConnectionId]);
  useEffect(() => {
    if (!menuOpen) return;
    function handleDismiss(event: MouseEvent) {
      if (menuAnchorRef.current && event.target instanceof Node && menuAnchorRef.current.contains(event.target)) return;
      setMenuOpen(false);
    }
    function handleKeyDown(event: KeyboardEvent) { if (event.key === "Escape") setMenuOpen(false); }
    document.addEventListener("mousedown", handleDismiss);
    document.addEventListener("keydown", handleKeyDown);
    return () => { document.removeEventListener("mousedown", handleDismiss); document.removeEventListener("keydown", handleKeyDown); };
  }, [menuOpen]);
  useEffect(() => { const dialog = confirmRef.current; if (removeTarget && dialog && !dialog.open) dialog.showModal(); }, [removeTarget]);
  useEffect(() => { const dialog = addRemoteRef.current; if (addRemoteOpen && dialog && !dialog.open) dialog.showModal(); }, [addRemoteOpen]);
  useEffect(() => { navigateRef.current = navigate; zoomActionsRef.current = { step: (direction) => void changeZoom((current) => stepZoom(current, direction)), reset: () => void changeZoom(() => DEFAULT_ZOOM) }; });
  // Applies the zoom whenever the persisted preference changes; startup
  // application happens when the loaded settings replace the defaults.
  useEffect(() => { void applyZoom(settings.zoom); }, [settings.zoom]);
  // The global reading-text scale rides the document root as a CSS custom
  // property; the reading pane multiplies its own bumper on top.
  useEffect(() => { applyTextScale(settings.text_scale); }, [settings.text_scale]);
  // Keeps the root palette on the persisted preference and, while the
  // preference is system, tracks live OS scheme changes. Forced themes
  // detach from the OS entirely.
  useEffect(() => {
    applyTheme(settings.theme);
    if (settings.theme !== "system") return;
    const query = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = () => applyTheme("system");
    query.addEventListener("change", onChange);
    return () => query.removeEventListener("change", onChange);
  }, [settings.theme]);
  useEffect(() => { function handleKeyboard(event: KeyboardEvent) { if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "k") { event.preventDefault(); paletteRef.current?.open ? closePalette() : openPalette(); return; } if ((event.ctrlKey || event.metaKey) && !event.altKey) { const shortcut = zoomShortcut(event.key); if (shortcut) { event.preventDefault(); if (shortcut === "reset") zoomActionsRef.current.reset(); else zoomActionsRef.current.step(shortcut === "in" ? 1 : -1); return; } } if ((event.ctrlKey || event.metaKey) && !event.shiftKey && !event.altKey && event.key.toLowerCase() === "b") { if (!paletteRef.current?.open) { event.preventDefault(); paneToggleRef.current(); } return; } if (!event.altKey || (event.key !== "ArrowLeft" && event.key !== "ArrowRight") || paletteRef.current?.open) return; event.preventDefault(); navigateRef.current(event.key === "ArrowLeft" ? -1 : 1); } window.addEventListener("keydown", handleKeyboard); return () => window.removeEventListener("keydown", handleKeyboard); }, []);
  // Ctrl+wheel steps zoom like a browser; trackpad pinch delivers the same
  // ctrl+wheel events. The accumulator turns smooth deltas into discrete
  // steps and resets after a pause.
  useEffect(() => { let accumulated = 0; let idleAt = 0; function handleWheel(event: WheelEvent) { if (!event.ctrlKey || event.defaultPrevented) return; event.preventDefault(); const now = Date.now(); if (now - idleAt > 400) accumulated = 0; idleAt = now; accumulated += event.deltaY; if (Math.abs(accumulated) >= 100) { zoomActionsRef.current.step(accumulated < 0 ? 1 : -1); accumulated = 0; } } window.addEventListener("wheel", handleWheel, { passive: false }); return () => window.removeEventListener("wheel", handleWheel); }, []);
  useEffect(() => { const dialog = paletteRef.current; if (paletteOpen && dialog && !dialog.open) dialog.showModal(); }, [paletteOpen]);
  // Agent submissions arrive through the loopback endpoint in Rust, which
  // announces each accepted delivery to the webview as an event.
  useEffect(() => {
    let disposed = false;
    const subscription = listen<SubmissionArrival>("submission-received", (event) => {
      if (disposed) return;
      const arrival = event.payload;
      void arrive({ moment: "delivery", repo_path: arrival.repo_path, base_sha: arrival.base_sha, target_key: arrival.target_key, target_kind: arrival.target_kind, actor: arrival.agent_name });
      // A submission moves request statuses, so the queue follows.
      void refreshAttention();
      // A delivery for the review the user is reading refreshes it live:
      // the tick drives the open review's stream and submissions strip.
      const key = commentsRef.current.key;
      if (commentConnectionIdRef.current === null && key && key.repoPath === arrival.repo_path && canonicalBaseSha(key.baseSha) === canonicalBaseSha(arrival.base_sha) && key.targetKey === arrival.target_key && key.targetKind === arrival.target_kind) {
        setReviewRefreshTick((tick) => tick + 1);
      }
    });
    return () => { disposed = true; void subscription.then((unsubscribe) => unsubscribe()); };
  }, []);
  // Every request mutation (agent tool or human command) fires the same
  // event, so the queue and its tab count track without polling. A failed
  // refresh keeps the last payload; the store-backed queue is stale, not
  // gone. The announce moment is the one narrated mutation that also
  // surfaces as an arrival: claims, verdicts, and dedup refreshes carry
  // other event kinds or null and produce no notification.
  useEffect(() => {
    let disposed = false;
    const subscription = listen<RequestChange>("review-request-changed", (event) => {
      if (disposed) return;
      void refreshAttention().then((queue) => {
        const change = event.payload;
        if (disposed || change.event !== "review_announced") return;
        // The announcing agent is the queue row's requester: announce
        // writes the caller's token as the requester on both of its
        // notified paths (fresh row and the caller's own refreshable row).
        const actor = attentionRows(queue).find((row) => (row.connection_id ?? null) === null && row.request_id === change.request_id)?.requester ?? "An agent";
        void arrive({ moment: "announce", repo_path: change.repo_path, base_sha: change.base_sha, target_key: change.target_key, target_kind: change.target_kind, actor });
      });
    });
    return () => { disposed = true; void subscription.then((unsubscribe) => unsubscribe()); };
  }, []);
  useEffect(() => { void refreshAttention(connections); }, [connections]);
  // The Reviews tab's listing loads while the portal is open (not only on
  // its own tab) so the shared tab strip's count stays live: the search
  // needle narrows server-side (debounced while typing), and a refreshed
  // attention payload re-runs it so request events keep the tab live.
  // A failed refresh keeps the last payload only when it belongs to the same scope.
  useEffect(() => {
    if (!portalLocation) return;
    const search = normalizeReviewsSearch(portalLocation.filters.reviewsSearch);
    const scopeKey = portalLocation.connectionId != null ? `server:${portalLocation.connectionId}` : "all";
    const sources = portalLocation.connectionId != null
      ? [sourceForConnection(portalLocation.connectionId, connections)]
      : connectionSources(connections);
    setPortalReviews((current) => (current?.scopeKey === scopeKey ? current : null));
    let cancelled = false;
    const timer = setTimeout(() => {
      void (async () => {
        try {
          const pages = await Promise.all(sources.map((source) => call<PortalReviewRow[]>("list_portal_reviews", { repoPath: null, stateFilter: null, search: search || null }, source).catch(() => null)));
          if (pages.every((page) => page === null)) throw new Error("The reviews listing could not be read.");
          if (!cancelled) setPortalReviews({ scopeKey, rows: mergePortalReviews(pages.map((page, index) => (page === null ? [] : tagReviews(page, sources[index])))), loading: false, error: "" });
        } catch (error) {
          if (!cancelled) setPortalReviews((current) => ({ scopeKey, rows: current?.scopeKey === scopeKey ? current.rows : [], loading: false, error: errorMessage(error) }));
        }
      })();
    }, search ? 250 : 0);
    return () => { cancelled = true; clearTimeout(timer); };
  }, [portalLocation?.tab, portalLocation?.connectionId, portalLocation?.filters.reviewsSearch, attention, connections]);
  // The Threads tab's listing (and the detail view's other-threads column)
  // loads while the portal is open so the tab strip's count stays live: the
  // text needle narrows server-side; the discrete filters stay client-side
  // over the same payload so chip counts keep their meaning. A refreshed
  // attention payload re-runs it so comment-driven activity keeps the tab
  // live; failures keep the last payload only for the same scope.
  useEffect(() => {
    if (!portalLocation && !threadLocation) return;
    const text = normalizeThreadsText(portalLocation?.filters.threadsText ?? "");
    const isLocalThread = !portalLocation && threadLocation !== null && (threadLocation.connectionId ?? null) === null;
    const scopeConnId = portalLocation ? (portalLocation.connectionId ?? null) : (threadLocation?.connectionId ?? null);
    const scopeKey = scopeConnId != null ? `server:${scopeConnId}` : isLocalThread ? "local" : "all";
    const sources = scopeConnId != null
      ? [sourceForConnection(scopeConnId, connections)]
      : isLocalThread
        ? [{ kind: "local" as const }]
        : connectionSources(connections);
    setPortalThreads((current) => (current?.scopeKey === scopeKey ? current : null));
    let cancelled = false;
    const timer = setTimeout(() => {
      void (async () => {
        try {
          const pages = await Promise.all(sources.map((source) => call<PortalThreadGroup[]>("list_portal_threads", { repoPath: null, stateFilter: "all", voice: "all", text: text || null }, source).catch(() => null)));
          if (pages.every((page) => page === null)) throw new Error("The threads listing could not be read.");
          if (!cancelled) setPortalThreads({ scopeKey, groups: mergePortalThreadGroups(pages.map((page, index) => tagGroups(page ?? [], sources[index]))), loading: false, error: "" });
        } catch (error) {
          if (!cancelled) setPortalThreads((current) => ({ scopeKey, groups: current?.scopeKey === scopeKey ? current.groups : [], loading: false, error: errorMessage(error) }));
        }
      })();
    }, text ? 250 : 0);
    return () => { cancelled = true; clearTimeout(timer); };
  }, [portalLocation?.tab, portalLocation?.connectionId, portalLocation?.filters.threadsText, threadLocation?.commentId, threadLocation?.connectionId, attention, threadsNonce, connections]);
  // The thread detail follows the thread location: one store read per open
  // thread; mutations refetch through the nonce below.
  useEffect(() => {
    if (!threadLocation) return;
    const commentId = threadLocation.commentId;
    const connId = threadLocation.connectionId ?? null;
    let cancelled = false;
    setPortalThread((current) => ({
      connectionId: connId,
      detail: current.detail?.root_comment_id === commentId && (current.connectionId ?? null) === connId ? current.detail : null,
      loading: true,
      error: "",
    }));
    call<PortalThreadPayload["detail"]>("get_portal_thread", { rootCommentId: commentId }, sourceForConnection(connId, connections))
      .then((detail) => { if (!cancelled) setPortalThread({ connectionId: connId, detail, loading: false, error: "" }); })
      .catch((error) => { if (!cancelled) setPortalThread({ connectionId: connId, detail: null, loading: false, error: errorMessage(error) }); });
    return () => { cancelled = true; };
  }, [threadLocation?.commentId, threadLocation?.connectionId, threadsNonce, connections]);
  // The Activity tab's feed page carries the seen watermark from the same
  // read, so the divider is frozen as of the load; it moves only when Mark
  // all seen advances the watermark below. The page loads while the portal
  // is open so the tab strip's count stays live; request-driven refreshes
  // re-run the fetch the same way the Reviews and Threads tabs do; failures
  // keep the last page only for the same scope.
  useEffect(() => {
    if (!portalLocation) return;
    const scopeKey = portalLocation.connectionId != null ? `server:${portalLocation.connectionId}` : "all";
    setPortalActivity((current) => (current?.scopeKey === scopeKey ? current : null));
    let cancelled = false;
    void (async () => {
      const sources = portalLocation.connectionId != null
        ? [sourceForConnection(portalLocation.connectionId, connections)]
        : connectionSources(connections);
      try {
        const pages = await Promise.all(sources.map((source) => call<{ events: PortalActivityEvent[]; seen_id: number }>("list_portal_activity", { repoPath: null, limit: null }, source).catch(() => null)));
        if (pages.every((page) => page === null)) throw new Error("The activity feed could not be read.");
        if (!cancelled) {
          const merged = mergePortalActivity(pages.map((page, index) => ({ events: tagEvents(page?.events ?? [], sources[index]), seen_id: page?.seen_id ?? 0 })));
          setPortalActivity({ scopeKey, events: merged.events, seen_id: merged.seen_id, loading: false, error: "" });
        }
      } catch (error) {
        if (!cancelled) setPortalActivity((current) => ({ scopeKey, events: current?.scopeKey === scopeKey ? current.events : [], seen_id: current?.scopeKey === scopeKey ? current.seen_id : 0, loading: false, error: errorMessage(error) }));
      }
    })();
    return () => { cancelled = true; };
  }, [portalLocation?.tab, portalLocation?.connectionId, attention, connections]);
  // The palette's cross-store search rides a short debounce; an empty
  // needle drops the extra sections entirely.
  useEffect(() => {
    const needle = query.trim();
    if (!needle) {
      setPortalSearch(null);
      return;
    }
    let cancelled = false;
    const timer = setTimeout(() => {
      void (async () => {
        const sources = connectionSources(connections);
        const matches = await Promise.all(sources.map((source) => call<PortalSearchMatches>("search_portal", { needle }, source).catch(() => null)));
        if (cancelled) return;
        if (matches.every((match) => match === null)) { setPortalSearch({ comments: [], requests: [], commits: [] }); return; }
        const merged = mergeSearchMatches(matches.map((match, index) => {
          if (match === null) return { comments: [], requests: [], commits: [] };
          const connectionId = sources[index].kind === "server" ? sources[index].connectionId : null;
          return {
            comments: match.comments.map((comment) => ({ ...comment, connection_id: connectionId })),
            requests: match.requests.map((request) => ({ ...request, connection_id: connectionId })),
            commits: match.commits.map((commit) => ({ ...commit, connection_id: connectionId })),
          };
        }));
        setPortalSearch(merged);
      })();
    }, 250);
    return () => { cancelled = true; clearTimeout(timer); };
  }, [query, connections]);
  useEffect(() => { commentsRef.current = comments; activeRepoPathRef.current = activeRepoPath; activeRepoConnectionIdRef.current = activeRepoConnectionId; reposRef.current = allRepos; connectionsRef.current = connections; localPathsRef.current = repos.map((repo) => repo.path); paneToggleRef.current = () => {
    // Ctrl+B means the surface's pane: the files list in a review, the
    // project navigator on the overview; the settings overlay has none.
    const kind = nav.current().kind;
    if (kind === "review" || kind === "commit-history") void updateSettingsPatch({ files_pane_visible: !settingsRef.current.files_pane_visible });
    else if (kind === "inbox") toggleNavigator();
  }; });
  // Agent comment changes arrive through the same endpoint; when one names
  // the loaded review, the comment layer refetches so the stream and inline
  // threads update without a reload. Changes to other reviews are ignored:
  // a review's data is fetched fresh when it opens.
  useEffect(() => {
    let disposed = false;
    const subscription = listen<CommentChange>("comment-changed", (event) => {
      if (disposed) return;
      const key = commentsRef.current.key;
      const change = event.payload;
      // Canvas documents are repo-scoped comments, so any comment change in
      // the open repo also refreshes the document library.
      void refreshCanvasDocs(change.repo_path);
      if (commentConnectionIdRef.current !== null || !key || key.repoPath !== change.repo_path || canonicalBaseSha(key.baseSha) !== canonicalBaseSha(change.base_sha) || key.targetKey !== change.target_key || key.targetKind !== change.target_kind) return;
      void commentsRef.current.refresh();
    });
    return () => { disposed = true; void subscription.then((unsubscribe) => unsubscribe()); };
  }, []);
  // A live arrival for the open review re-reads its comment stream through
  // the comment layer's refresh; the submissions strip follows the same
  // tick passed down to the review surface.
  useEffect(() => {
    if (reviewRefreshTick === 0) return;
    void commentsRef.current.refresh();
  }, [reviewRefreshTick]);
  // A completed refresh ping re-lists the open repository's surfaces, so an
  // agent's push-then-ping becomes visible without a manual refresh. The
  // ping already ran the fetch, so this is only the local re-reads; the
  // user is never navigated anywhere.
  useEffect(() => {
    let disposed = false;
    const subscription = listen<ProjectRefresh>("project-refreshed", (event) => {
      if (disposed) return;
      if (event.payload.repo_path === activeRepoPathRef.current && activeRepoConnectionIdRef.current === null) {
        void relistProject(event.payload.repo_path, null);
        return;
      }
      // An agent's add_repo announces through the same event: pull the new
      // repository into the sidebar without disturbing the current view.
      if (localPathsRef.current.includes(event.payload.repo_path)) return;
      void (async () => {
        try {
          const repo = await invoke<Repo>("open_repo", { path: event.payload.repo_path });
          setRepos((current) => current.some((item) => item.path === repo.path) ? current : [repo, ...current]);
          const load = adoptLoad(repo.path, await invoke<Worktree[] | RemoteLoad<Worktree[]>>("list_worktrees", { path: repo.path }));
          setRepos((current) => current.map((item) => item.path === repo.path ? { ...item, worktrees: load.data ?? [] } : item));
        } catch { /* best-effort follow: the store row exists, so the repo
        // appears on the next app start even if this re-read fails */ }
      })();
    });
    return () => { disposed = true; void subscription.then((unsubscribe) => unsubscribe()); };
  }, []);
  // Server-backed projects live-update through each connection's SSE
  // stream: one fetch-stream reader per connection (bearer header,
  // backoff reconnect per docs/server.md) feeding the same four handler
  // paths the local Tauri events drive, scoped to the connection's
  // projects. Saving or removing a connection tears its stream down with
  // the effect; a failed establishment surfaces once per failed stretch.
  useEffect(() => {
    const closes = connections.map((connection) => connectEventStream(connection.url, connection.token, {
      onEvent: (frame) => {
        const projects = connectionsRef.current.find((entry) => entry.id === connection.id)?.projects ?? [];
        const known = (repoPath: string) => projects.some((project) => project.repo_path === repoPath);
        const openKeyMatches = (repoPath: string, baseSha: string, targetKey: string, targetKind: string) => {
          const key = commentsRef.current.key;
          if (key === null) return false;
          return commentConnectionIdRef.current === connection.id && key.repoPath === repoPath && canonicalBaseSha(key.baseSha) === canonicalBaseSha(baseSha) && key.targetKey === targetKey && key.targetKind === targetKind;
        };
        switch (frame.event) {
          case "submission-received": {
            const arrival = frame.data as SubmissionArrival;
            if (!known(arrival.repo_path)) return;
            void arrive({ moment: "delivery", repo_path: arrival.repo_path, base_sha: arrival.base_sha, target_key: arrival.target_key, target_kind: arrival.target_kind, actor: arrival.agent_name, connectionId: connection.id });
            void refreshAttention();
            if (openKeyMatches(arrival.repo_path, arrival.base_sha, arrival.target_key, arrival.target_kind)) setReviewRefreshTick((tick) => tick + 1);
            return;
          }
          case "comment-changed": {
            const change = frame.data as CommentChange;
            if (openKeyMatches(change.repo_path, change.base_sha, change.target_key, change.target_kind)) void commentsRef.current.refresh();
            return;
          }
          case "project-refreshed": {
            const refresh = frame.data as ProjectRefresh;
            if (known(refresh.repo_path)) void relistRef.current(refresh.repo_path, connection.id);
            return;
          }
          case "review-request-changed": {
            const change = frame.data as RequestChange;
            void refreshAttention().then((queue) => {
              if (change.event !== "review_announced" || !known(change.repo_path)) return;
              const actor = attentionRows(queue).find((row) => (row.connection_id ?? null) === connection.id && row.request_id === change.request_id)?.requester ?? "An agent";
              void arrive({ moment: "announce", repo_path: change.repo_path, base_sha: change.base_sha, target_key: change.target_key, target_kind: change.target_kind, actor, connectionId: connection.id });
            });
            if (openKeyMatches(change.repo_path, change.base_sha, change.target_key, change.target_kind)) setRequestRefreshTick((tick) => tick + 1);
            return;
          }
        }
      },
      onUnestablished: (error) => setOperationError(`${connectionLabel(connection)}: ${errorMessage(error)}`),
    }));
    return () => closes.forEach((close) => close());
  }, [connections]);
  useEffect(() => {
    if (reviewTarget || !historyLocation) return;
    const selected = historyLocation.selectedCommit;
    if (!selected) return;
    const quickBase = selected.parents[0] ?? "empty-tree";
    const identity: ReviewIdentity = { repoPath: historyLocation.repoPath, base: quickBase, target: commitTargetOf(selected), scope: "committed", reversed: false, originRef: historyLocation.startRef ?? undefined, connectionId: historyLocation.connectionId ?? null };
    if (sameReview(reviewIdentityRef.current, identity) && (reviewIndex !== null || reviewLoading)) return;
    void fetchIndex(identity.target, quickBase, "committed", false, historyLocation.repoPath, identity.originRef, identity.connectionId);
  }, [reviewTarget, historyLocation, reviewIndex, reviewLoading]);
  useEffect(() => {
    if (!reviewLocation || !reviewLocation.selectedFile) return;
    if (reviewLoading || reviewIndex === null) return;
    const identity = reviewLocation.identity;
    const file = reviewLocation.selectedFile;
    if (patchIdentityRef.current === patchIdentityOf(identity, file)) return;
    void selectFile(file, identity);
  }, [reviewLocation, reviewLoading, reviewIndex]);
  useEffect(() => {
    if (!historyLocation || !historyLocation.selectedCommit || !historyLocation.selectedFile) return;
    if (reviewLoading || reviewIndex === null) return;
    const selected = historyLocation.selectedCommit;
    const file = historyLocation.selectedFile;
    const identity: ReviewIdentity = { repoPath: historyLocation.repoPath, base: selected.parents[0] ?? "empty-tree", target: commitTargetOf(selected), scope: "committed", reversed: false, originRef: historyLocation.startRef ?? undefined, connectionId: historyLocation.connectionId ?? null };
    if (patchIdentityRef.current === patchIdentityOf(identity, file)) return;
    void selectFile(file, identity);
  }, [historyLocation, reviewLoading, reviewIndex]);
  useEffect(() => {
    if (!reviewLocation || !reviewLocation.identity.base) return;
    const identity = reviewLocation.identity;
    if (sameReview(reviewIdentityRef.current, identity) && (reviewIndex !== null || reviewLoading)) return;
    void fetchIndex(identity.target, identity.base, identity.scope, identity.reversed, identity.repoPath, identity.originRef, identity.connectionId);
  }, [reviewLocation, reviewIndex, reviewLoading]);
  const reviewRefsScopeKey = reviewLocation ? refsScopeKey(reviewLocation.identity) : "";
  const reviewBase = reviewLocation?.identity.base ?? "";
  // Restoring a review via Back/Forward reloads the ref inventory for that
  // target (and finishes base resolution when a prior open was interrupted),
  // decoupled from reviewIndex/reviewLoading churn and detached worktrees.
  useEffect(() => {
    if (!reviewLocation) return;
    const identity = reviewLocation.identity;
    const scopeKey = reviewRefsScopeKey;
    const repoKey = repoStateKey(identity.repoPath, identity.connectionId ?? null);
    if (!identity.base) {
      const currentScope = refsScopeRef.current;
      if (currentScope?.key !== scopeKey) {
        void openReview(
          identity.target,
          identity.repoPath,
          { scope: identity.scope, reversed: identity.reversed, recordedKey: identity.recordedKey, connectionId: identity.connectionId ?? null },
          identity.originRef,
          reviewLocation.focusedCommentId,
        );
      } else if (currentScope.status === "loaded") {
        const nextBase = autoReviewBase(identity.target, currentScope.refs);
        if (nextBase) {
          nav.replace({ ...reviewLocation, identity: { ...identity, base: nextBase } });
        }
      }
      return;
    }
    if (refsScopeRef.current?.key === scopeKey) return;
    if (refsScopeRef.current?.repoKey !== repoKey) {
      setRefs({ heads: [], remotes: [], tags: [], default_base: null });
    }
    const refsGen = ++refsGenerationRef.current;
    refsScopeRef.current = { key: scopeKey, repoKey, status: "loading" };
    const target = identity.target;
    const connectionId = identity.connectionId ?? null;
    void (async () => {
      try {
        const load = adoptLoad(
          identity.repoPath,
          await call<RefInventory | RemoteLoad<RefInventory>>(
            "list_refs",
            { path: identity.repoPath, worktreeBranch: target.kind === "worktree" ? target.worktree.branch : null, targetRef: target.kind === "ref" ? target.name : null },
            resolveRepoSourceFor(identity.repoPath, connectionId),
          ),
        );
        const live = nav.current();
        const ownsScope = mountedRef.current && refsGen === refsGenerationRef.current && live.kind === "review" && refsScopeKey(live.identity) === scopeKey;
        if (!ownsScope) {
          if (refsGen === refsGenerationRef.current && refsScopeRef.current?.key === scopeKey) refsScopeRef.current = null;
          return;
        }
        if (!load.data) {
          if (refsScopeRef.current?.key === scopeKey) refsScopeRef.current = null;
          return;
        }
        setRefs(load.data);
        refsScopeRef.current = { key: scopeKey, repoKey, status: "loaded", refs: load.data };
      } catch {
        if (refsGen === refsGenerationRef.current && refsScopeRef.current?.key === scopeKey) refsScopeRef.current = null;
      }
    })();
  }, [reviewRefsScopeKey, reviewBase]);
  useEffect(() => {
    if (reviewLocation && reviewLocation.identity.base) lastBaseRef.current = { repoPath: reviewLocation.identity.repoPath, connectionId: reviewLocation.identity.connectionId ?? null, base: reviewLocation.identity.base };
  }, [reviewLocation]);
  useEffect(() => {
    if (!historyAnchor) return;
    if (history && history.repoPath === historyAnchor.repoPath && (history.connectionId ?? null) === (historyAnchor.connectionId ?? null) && history.startPointLabel === historyAnchor.startPointLabel && (history.worktreePath ?? null) === (historyAnchor.worktreePath ?? null) && (history.startRef ?? null) === (historyAnchor.startRef ?? null)) return;
    void loadHistorySurface(historyAnchor);
  }, [historyAnchorKey, history]);

  function openPalette(opener?: HTMLElement | null) { paletteOpenerRef.current = opener ?? (document.activeElement instanceof HTMLElement ? document.activeElement : null); setPaletteOpen(true); }
  function closePalette() { if (paletteRef.current?.open) paletteRef.current.close(); else handlePaletteClosed(); }
  function handlePaletteClosed() { setPaletteOpen(false); setQuery(""); setSearchPage(0); paletteOpenerRef.current?.focus(); paletteOpenerRef.current = null; }
  function handlePaletteKeyDown(event: ReactKeyboardEvent<HTMLDialogElement>) { if (event.key !== "Tab") return; const focusable = Array.from(event.currentTarget.querySelectorAll<HTMLElement>('button:not([disabled]), input:not([disabled]), [tabindex]:not([tabindex="-1"])')); const first = focusable[0], last = focusable[focusable.length - 1]; if (!first || !last) return; if (event.shiftKey && document.activeElement === first) { event.preventDefault(); last.focus(); } else if (!event.shiftKey && document.activeElement === last) { event.preventDefault(); first.focus(); } }
  // Remote loads arrive wrapped in the phase-2 health envelope; local loads
  // stay bare JSON. Unwrapping records the project's health so rows and
  // badges render from payload states, never from inferred errors. The
  // failure string is the envelope's actionable message when the data rode
  // back empty.
  function adoptLoad<T>(repoPath: string, payload: T | RemoteLoad<T>): { data: T | null; failure: string } {
    const load = unwrapLoad(payload);
    if (!load.remote) return { data: load.data, failure: "" };
    setRemoteHealth((current) => ({ ...current, [repoPath]: { state: load.state, message: load.message } }));
    return { data: load.data, failure: load.data === null ? load.message ?? "The remote project is currently unreachable." : "" };
  }

  async function openRepository() { if (opening) return; let selected: string | null; try { selected = import.meta.env.MODE === "e2e" && import.meta.env.VITE_E2E_PICKER_PATH === "/tmp/worktreeview-e2e-selection" ? "/tmp/worktreeview-e2e-selection" : await open({ directory: true, multiple: false }); } catch (error) { setOperationError(errorMessage(error)); return; } if (!selected || Array.isArray(selected)) return; setOpening(true); setOperationError(""); try { const repo = await invoke<Repo>("open_repo", { path: selected }); goInbox(); setRepos((current) => [repo, ...current.filter((item) => item.path !== repo.path)]); selectActiveRepo(repo.path, null); setSelectedWorktreePath(""); setRepoErrors((current) => { const next = { ...current }; delete next[repo.path]; return next; }); setHydratingRepos((current) => ({ ...current, [repo.path]: (current[repo.path] ?? 0) + 1 })); try { const load = adoptLoad(repo.path, await invoke<Worktree[] | RemoteLoad<Worktree[]>>("list_worktrees", { path: repo.path })); setRepos((current) => current.map((item) => item.path === repo.path ? { ...item, worktrees: load.data ?? [] } : item)); } catch (error) { setRepoErrors((current) => ({ ...current, [repo.path]: { message: errorMessage(error), code: errorCodeOf(error) } })); } finally { setHydratingRepos((current) => { const count = current[repo.path] ?? 0; if (count > 1) return { ...current, [repo.path]: count - 1 }; const next = { ...current }; delete next[repo.path]; return next; }); } } catch (error) { setOperationError(errorMessage(error)); } finally { setOpening(false); } }

  // The remote half of the add-project flow: typed fields in, the backend
  // owns identity normalization and host-side validation, and the stored
  // repo joins the sidebar exactly like a locally opened one.
  async function openRemoteProject() {
    if (addingRemote) return;
    const host = addRemoteForm.host.trim();
    const targetPath = addRemoteForm.path.trim();
    const port = addRemoteForm.port.trim();
    if (!host || !targetPath) { setAddRemoteError("Enter the host and the repository's path on it."); return; }
    if (port && (!/^\d+$/.test(port) || Number(port) < 1 || Number(port) > 65535)) { setAddRemoteError("The port must be a number between 1 and 65535."); return; }
    setAddingRemote(true);
    setAddRemoteError("");
    try {
      const repo = await invoke<Repo>("open_remote_repo", { host, user: addRemoteForm.user.trim() || null, port: port ? Number(port) : null, path: targetPath });
      setAddRemoteOpen(false);
      setAddRemoteForm({ host: "", user: "", port: "", path: "" });
      goInbox();
      setRepos((current) => [repo, ...current.filter((item) => item.path !== repo.path)]);
      selectActiveRepo(repo.path, null);
      setSelectedWorktreePath("");
      setHydratingRepos((current) => ({ ...current, [repo.path]: (current[repo.path] ?? 0) + 1 }));
      try {
        const load = adoptLoad(repo.path, await invoke<Worktree[] | RemoteLoad<Worktree[]>>("list_worktrees", { path: repo.path }));
        setRepos((current) => current.map((item) => item.path === repo.path ? { ...item, worktrees: load.data ?? [] } : item));
      } finally {
        setHydratingRepos((current) => { const count = current[repo.path] ?? 0; if (count > 1) return { ...current, [repo.path]: count - 1 }; const next = { ...current }; delete next[repo.path]; return next; });
      }
    } catch (error) {
      setAddRemoteError(errorMessage(error));
    } finally {
      setAddingRemote(false);
    }
  }

  function reviewLoadsMatch(identity: ReviewIdentity) {
    const live = nav.current();
    if (live.kind === "review") return sameReview(live.identity, identity);
    if (live.kind === "commit-history") {
      const selected = live.selectedCommit;
      return selected !== null && sameReview({ repoPath: live.repoPath, base: selected.parents[0] ?? "empty-tree", target: commitTargetOf(selected), scope: "committed", reversed: false, connectionId: live.connectionId ?? null }, identity);
    }
    return false;
  }

  function invalidateFileLoads() {
    ++contentGenerationRef.current;
    contentIdentityRef.current = "";
    contentInFlightRef.current = false;
    ++imageGenerationRef.current;
    imageIdentityRef.current = "";
    imageInFlightRef.current = false;
  }

  async function openReview(target: ReviewTarget, repoPath = activeRepoPath, preset?: { base?: string; scope?: ReviewScope; reversed?: boolean; recordedKey?: RecordedKey; connectionId?: number | null }, originRef?: string, focusedCommentId: number | null = null) {
    invalidateDeepLinkDispatch();
    const session = ++reviewSessionRef.current;
    reviewIndexSessionRef.current = 0;
    const nextScope = preset?.scope ?? (target.kind === "worktree" ? scope : "committed");
    const nextReversed = preset?.reversed ?? reversed;
    const nextOriginRef = originRef ?? (target.kind === "ref" && target.name.startsWith("refs/remotes/") ? target.name : undefined);
    const connectionId = preset && "connectionId" in preset
      ? (preset.connectionId ?? null)
      : (repoPath === activeRepoPath ? activeRepoEffectiveConnectionId : null);
    // A preset base rides the pushed location immediately: when list_refs
    // cannot resolve (moved project, gone surface), the review still
    // carries the recorded base its stored conversation keys by.
    const identity: ReviewIdentity = { repoPath, base: preset?.base ?? "", target, scope: nextScope, reversed: nextReversed, originRef: nextOriginRef, recordedKey: preset?.recordedKey, connectionId };
    const generation = ++indexGenerationRef.current;
    const refsGen = ++refsGenerationRef.current;
    const scopeKey = refsScopeKey(identity);
    const repoKey = repoStateKey(repoPath, connectionId);
    refsScopeRef.current = { key: scopeKey, repoKey, status: "loading" };
    ++patchGenerationRef.current;
    reviewIdentityRef.current = identity;
    patchIdentityRef.current = "";
    patchCacheRef.current.clear();
    invalidateFileLoads();
    contentCacheRef.current.clear();
    const entry: AppLocation = { kind: "review", identity, selectedFile: null, focusedCommentId };
    const current = nav.current();
    if (current.kind === "review" && current.identity.repoPath === repoPath && (current.identity.connectionId ?? null) === connectionId && sameReviewTarget(current.identity.target, target)) nav.replace(entry); else nav.push(entry);
    setRefs({ heads: [], remotes: [], tags: [], default_base: null }); setReviewIndex(null); setPatch(null); setPatchError(""); setOperationError(""); setReviewLoading(true); setPatchLoading(false); setFileContent(null); setFileContentError(""); setFileContentLoading(false); setFileImage(null); setFileImageError(""); setFileImageLoading(false);
    try {
      const load = adoptLoad(repoPath, await call<RefInventory | RemoteLoad<RefInventory>>("list_refs", { path: repoPath, worktreeBranch: target.kind === "worktree" ? target.worktree.branch : null, targetRef: target.kind === "ref" ? target.name : null }, resolveRepoSourceFor(repoPath, connectionId)));
      const live = nav.current();
      const ownsRefsScope = mountedRef.current && refsGen === refsGenerationRef.current && live.kind === "review" && refsScopeKey(live.identity) === scopeKey;
      if (ownsRefsScope) {
        if (load.data) {
          setRefs(load.data);
          refsScopeRef.current = { key: scopeKey, repoKey, status: "loaded", refs: load.data };
        } else if (refsScopeRef.current?.key === scopeKey) {
          refsScopeRef.current = null;
        }
      } else if (refsGen === refsGenerationRef.current && refsScopeRef.current?.key === scopeKey) {
        refsScopeRef.current = null;
      }
      if (!mountedRef.current || generation !== indexGenerationRef.current || !reviewLoadsMatch(identity)) {
        return;
      }
      // An offline remote load carries no inventory; the review surface
      // degrades to the envelope's actionable message.
      if (!load.data) {
        reviewIndexSessionRef.current = session;
        setReviewIndex({ files: [], additions: 0, deletions: 0, base_sha: "", target_sha: "", error: load.failure, error_code: "" });
        return;
      }
      const nextBase = preset?.base ?? autoReviewBase(target, load.data);
      if (!nextBase) return;
      nav.replace({ kind: "review", identity: { ...identity, base: nextBase }, selectedFile: null, focusedCommentId });
      await fetchIndex(target, nextBase, nextScope, nextReversed, repoPath, nextOriginRef, connectionId, session);
    } catch (error) {
      if (refsGen === refsGenerationRef.current && refsScopeRef.current?.key === scopeKey && refsScopeRef.current.status === "loading") {
        refsScopeRef.current = null;
      }
      if (mountedRef.current && generation === indexGenerationRef.current && reviewLoadsMatch(identity)) {
        reviewIndexSessionRef.current = session;
        setReviewIndex({ files: [], additions: 0, deletions: 0, base_sha: "", target_sha: "", error: errorMessage(error), error_code: errorCodeOf(error) });
      }
    } finally {
      // Clear the loading flag for the newest generation regardless of the
      // live location; only the result above is position-sensitive. A
      // position-gated reset would wedge a review restored via history on
      // its loading skeleton forever, with no in-surface recovery.
      if (mountedRef.current && generation === indexGenerationRef.current) setReviewLoading(false);
    }
  }
  async function toggleRepo(repo: Repo) {
    const stateKey = repoStateKey(repo.path, repo.connectionId);
    const expanded = !expandedRepos[stateKey];
    setExpandedRepos((current) => ({ ...current, [stateKey]: expanded }));
    // Expanding needs the branch inventory to rank and cap the worktree
    // children; a failed inventory (null) retries on the next expansion and
    // meanwhile leaves list-order children in place.
    if (!expanded || inventories[stateKey]) return;
    try {
      const load = adoptLoad(repo.path, await call<BranchInventory | RemoteLoad<BranchInventory>>("get_branch_inventory", { path: repo.path }, resolveRepoSourceFor(repo.path, repo.connectionId)));
      setInventories((current) => ({ ...current, [stateKey]: load.data }));
    } catch {
      setInventories((current) => ({ ...current, [stateKey]: null }));
    }
  }
  async function togglePin(repo: Repo) {
    try {
      const source = resolveRepoSourceFor(repo.path, repo.connectionId);
      if (source.kind === "unavailable") {
        setOperationError(source.message);
        return;
      }
      if (source.kind === "server") {
        const connection = connectionsRef.current.find((candidate) => candidate.id === source.connectionId);
        const project = connection?.projects.find((candidate) => candidate.repo_path === repo.path);
        if (project) {
          await setServerProjectPinned(project.id, repo.pinned_at === null);
          await reloadConnections();
        }
        return;
      }
      const pinned_at = await invoke<number | null>("set_repo_pinned", { path: repo.path, pinned: repo.pinned_at === null });
      setRepos((current) => current.map((item) => item.path === repo.path ? { ...item, pinned_at } : item));
    } catch (error) { setOperationError(errorMessage(error)); }
  }
  // Registry-only removal: the store cascade clears this repo's cached pages
  // and retrospected surfaces; the repository on disk is never touched.
  async function removeProject(repo: Repo) {
    setRemoving(true);
    try {
      const source = resolveRepoSourceFor(repo.path, repo.connectionId);
      if (source.kind === "unavailable") {
        setOperationError(source.message);
        return;
      }
      const stateKey = repoStateKey(repo.path, source.kind === "server" ? source.connectionId : null);
      setOperationError("");
      if (source.kind === "server") {
        const connection = connectionsRef.current.find((candidate) => candidate.id === source.connectionId);
        const project = connection?.projects.find((candidate) => candidate.repo_path === repo.path);
        if (project) await removeServerProject(project.id);
        const nextConnections = withoutServerProject(connectionsRef.current, source.connectionId, repo.path);
        connectionsRef.current = nextConnections;
        setConnections(nextConnections);
        if (activeRepoPathRef.current === repo.path && activeRepoConnectionIdRef.current === source.connectionId) {
          const fallback = fallbackActiveRepo(localPathsRef.current, nextConnections);
          selectActiveRepo(fallback.path, fallback.connectionId);
          setSelectedWorktreePath("");
        }
        setRemoteWorktrees((current) => { const next = { ...current }; delete next[stateKey]; return next; });
        await reloadConnections();
      } else {
        await invoke("remove_repo", { path: repo.path });
        const remaining = localPathsRef.current.filter((path) => path !== repo.path);
        localPathsRef.current = remaining;
        setRepos((current) => current.filter((item) => item.path !== repo.path));
        setRemoteHealth((current) => { const next = { ...current }; delete next[repo.path]; return next; });
        setOsOpenUnavailable((current) => { const next = { ...current }; delete next[repo.path]; return next; });
        if (activeRepoPathRef.current === repo.path && activeRepoConnectionIdRef.current === null) {
          const fallback = fallbackActiveRepo(remaining, connectionsRef.current);
          selectActiveRepo(fallback.path, fallback.connectionId);
          setSelectedWorktreePath("");
        }
      }
      setSurfaces((current) => { const next = { ...current }; delete next[stateKey]; return next; });
      setWorktreeStatuses((current) => { const next = { ...current }; delete next[stateKey]; return next; });
      setInventories((current) => { const next = { ...current }; delete next[stateKey]; return next; });
      setRepoErrors((current) => { const next = { ...current }; delete next[stateKey]; return next; });
      setExpandedRepos((current) => { const next = { ...current }; delete next[stateKey]; return next; });
      setRemoveTarget(null);
    } catch (error) {
      setOperationError(errorMessage(error));
    } finally {
      setRemoving(false);
    }
  }
  async function refreshSurfaces(repoPath: string, connectionId?: number | null) {
    const source = resolveRepoSourceFor(repoPath, connectionId);
    if (source.kind === "unavailable") return;
    const stateKey = repoStateKey(repoPath, source.kind === "local" ? null : source.connectionId);
    try {
      const load = adoptLoad(repoPath, await call<SurfaceListing | RemoteLoad<SurfaceListing>>("list_surfaces", { path: repoPath }, source));
      if (!mountedRef.current || resolveRepoSourceFor(repoPath, connectionId).kind === "unavailable") return;
      setSurfaces((current) => ({ ...current, [stateKey]: load.data ?? { gone: [], pinned: [] } }));
    } catch (error) {
      if (!mountedRef.current || resolveRepoSourceFor(repoPath, connectionId).kind === "unavailable") return;
      // An unavailable project is the project page's standing state, not a
      // banner: unattended reloads (agent pings) would otherwise re-pop a
      // banner no one can permanently clear.
      if (isUnavailableProjectCode(errorCodeOf(error))) {
        setRepoErrors((current) => ({ ...current, [stateKey]: { message: errorMessage(error), code: errorCodeOf(error) } }));
        return;
      }
      setOperationError(errorMessage(error));
    }
  }
  async function toggleSurfacePin(repoPath: string, kind: SurfaceRow["kind"], identityKey: string, pinned: boolean) {
    try {
      await invoke("set_surface_pinned", { path: repoPath, kind, identityKey, pinned });
      await refreshSurfaces(repoPath, null);
    } catch (error) { setOperationError(errorMessage(error)); }
  }
  async function fetchIndex(target: ReviewTarget, nextBase: string, nextScope: ReviewScope, nextReversed: boolean, nextRepoPath: string, nextOriginRef?: string, nextConnectionId?: number | null, session = ++reviewSessionRef.current) {
    const identity: ReviewIdentity = { repoPath: nextRepoPath, base: nextBase, target, scope: nextScope, reversed: nextReversed, originRef: nextOriginRef, connectionId: nextConnectionId ?? null };
    const generation = ++indexGenerationRef.current;
    reviewIndexSessionRef.current = 0;
    ++patchGenerationRef.current;
    reviewIdentityRef.current = identity;
    patchIdentityRef.current = "";
    patchCacheRef.current.clear();
    invalidateFileLoads();
    contentCacheRef.current.clear();
    setReviewLoading(true); setReviewIndex(null); setPatch(null); setPatchError(""); setPatchLoading(false); setFileContent(null); setFileContentError(""); setFileContentLoading(false); setFileImage(null); setFileImageError(""); setFileImageLoading(false);
    try {
      const load = adoptLoad(nextRepoPath, await call<ReviewIndex | RemoteLoad<ReviewIndex>>("list_review_changes", { path: target.kind === "worktree" ? target.worktree.path : nextRepoPath, repoPath: nextRepoPath, base: nextBase, headRef: target.kind === "ref" ? target.name : target.kind === "commit" ? target.sha : null, committedOnly: nextScope === "committed", reversed: nextReversed }, resolveRepoSourceFor(nextRepoPath, nextConnectionId)));
      if (generation === indexGenerationRef.current && reviewLoadsMatch(identity)) {
        reviewIndexSessionRef.current = session;
        if (load.data) setReviewIndex(load.data);
        else setReviewIndex({ files: [], additions: 0, deletions: 0, base_sha: "", target_sha: "", error: load.failure, error_code: "" });
      }
    } catch (error) {
      if (generation === indexGenerationRef.current && reviewLoadsMatch(identity)) {
        reviewIndexSessionRef.current = session;
        setReviewIndex({ files: [], additions: 0, deletions: 0, base_sha: "", target_sha: "", error: errorMessage(error), error_code: errorCodeOf(error) });
      }
    } finally {
      // Same as openReview: the reset is generation-scoped so a load
      // orphaned by navigation cannot leave the restored review stuck on
      // its loading skeleton; returning via history re-runs it.
      if (generation === indexGenerationRef.current) setReviewLoading(false);
    }
  }
  // The partial-clone recovery: one branch's objects are fetched with the
  // partial-clone filter suspended, then the review reloads from the state
  // the fetch left behind. The fetch is user-initiated and never runs as
  // part of review computation.
  async function fetchBranchObjects(branchAction: { ref: string; identity: ReviewIdentity }) {
    setFetchingBranchObjects(true);
    try {
      await call("fetch_review_objects", { path: branchAction.identity.repoPath, targetRef: branchAction.ref }, resolveRepoSourceFor(branchAction.identity.repoPath, branchAction.identity.connectionId));
      const identity = branchAction.identity;
      await fetchIndex(identity.target, identity.base, identity.scope, identity.reversed, identity.repoPath, identity.originRef, identity.connectionId);
    } catch (error) {
      setOperationError(errorMessage(error));
    } finally {
      setFetchingBranchObjects(false);
    }
  }
  function changeReviewSetting(nextBase: string, nextScope = scope, nextReversed = reversed) {
    const current = nav.current();
    if (current.kind !== "review" || !nextBase) return;
    invalidateDeepLinkDispatch();
    const session = ++reviewSessionRef.current;
    const identity: ReviewIdentity = { ...current.identity, base: nextBase, scope: nextScope, reversed: nextReversed };
    const entry: AppLocation = { kind: "review", identity, selectedFile: null, focusedCommentId: current.focusedCommentId };
    if (current.identity.base && current.identity.base !== nextBase) nav.push(entry); else nav.replace(entry);
    void fetchIndex(identity.target, nextBase, nextScope, nextReversed, identity.repoPath, identity.originRef, identity.connectionId, session);
  }
  async function selectFile(file: ChangedFile, identity: ReviewIdentity) {
    if (!identity.base) return;
    const patchIdentity = patchIdentityOf(identity, file);
    const generation = ++patchGenerationRef.current;
    patchIdentityRef.current = patchIdentity;
    // File content and image loads are keyed to the selected file: switching
    // files drops the pane's loaded content/image and invalidates any in-flight
    // read so gap expansion, file view, and image preview never show another
    // file's data. The per-file cache keeps serving on the way back.
    invalidateFileLoads();
    setFileContent(null); setFileContentError(""); setFileContentLoading(false); setFileImage(null); setFileImageError(""); setFileImageLoading(false);
    // Commit patches are immutable and worktree patches share the review
    // index's snapshot freshness, so a cached patch renders without
    // respawning Git. Reinserting keeps recency order for eviction.
    const cached = patchCacheRef.current.get(patchIdentity);
    if (cached) {
      patchCacheRef.current.delete(patchIdentity);
      patchCacheRef.current.set(patchIdentity, cached);
      setPatch(cached); setPatchError(""); setPatchLoading(false);
      return;
    }
    setPatch(null); setPatchError(""); setPatchLoading(true);
    try {
      // repoPath keys the review's owning project: remote worktree targets
      // resolve through it, and it is a no-op for local ones.
      const load = adoptLoad(identity.repoPath, await call<FilePatch | RemoteLoad<FilePatch>>("read_review_patch", { path: identity.target.kind === "worktree" ? identity.target.worktree.path : identity.repoPath, repoPath: identity.repoPath, base: identity.base, headRef: identity.target.kind === "ref" ? identity.target.name : identity.target.kind === "commit" ? identity.target.sha : null, committedOnly: identity.scope === "committed", reversed: identity.reversed, file: file.path, untracked: file.untracked }, resolveRepoSourceFor(identity.repoPath, identity.connectionId)));
      if (generation === patchGenerationRef.current && patchIdentityRef.current === patchIdentity && sameReview(reviewIdentityRef.current, identity)) {
        if (!load.data) { setPatchError(load.failure); setPatchLoading(false); return; }
        patchCacheRef.current.set(patchIdentity, load.data);
        if (patchCacheRef.current.size > PATCH_CACHE_LIMIT) {
          const oldest = patchCacheRef.current.keys().next().value;
          if (oldest !== undefined) patchCacheRef.current.delete(oldest);
        }
        setPatch(load.data);
      }
    } catch (error) {
      if (generation !== patchGenerationRef.current || patchIdentityRef.current !== patchIdentity || !sameReview(reviewIdentityRef.current, identity)) return;
      const code = typeof error === "object" && error !== null && "code" in error ? String((error as CommandError).code) : "";
      setPatchError(code === "git_output_too_large" ? "This file's patch exceeds the 16 MiB output bound and was not rendered." : errorMessage(error));
    } finally {
      if (generation === patchGenerationRef.current && patchIdentityRef.current === patchIdentity && sameReview(reviewIdentityRef.current, identity)) setPatchLoading(false);
    }
  }

  // Fetches the selected file's new-side content for context expansion and
  // the full-file view. Cached like patches, fetched only on first use, and
  // retried after a failure on the next request.
  async function ensureFileContent(file: ChangedFile, identity: ReviewIdentity) {
    if (!identity.base) return;
    if (isImageFile(file)) { void ensureFileImage(file, identity); return; }
    const contentIdentity = patchIdentityOf(identity, file);
    const cached = contentCacheRef.current.get(contentIdentity);
    if (cached) {
      contentCacheRef.current.delete(contentIdentity);
      contentCacheRef.current.set(contentIdentity, cached);
      setFileContent(cached); setFileContentError(""); setFileContentLoading(false);
      return;
    }
    if (contentIdentityRef.current === contentIdentity && contentInFlightRef.current) return;
    const generation = ++contentGenerationRef.current;
    contentIdentityRef.current = contentIdentity;
    contentInFlightRef.current = true;
    setFileContentLoading(true); setFileContentError("");
    try {
      const load = adoptLoad(identity.repoPath, await call<FileContent | RemoteLoad<FileContent>>("read_review_file", { path: identity.target.kind === "worktree" ? identity.target.worktree.path : identity.repoPath, repoPath: identity.repoPath, base: identity.base, headRef: identity.target.kind === "ref" ? identity.target.name : identity.target.kind === "commit" ? identity.target.sha : null, committedOnly: identity.scope === "committed", reversed: identity.reversed, file: file.path, untracked: file.untracked }, resolveRepoSourceFor(identity.repoPath, identity.connectionId)));
      if (generation === contentGenerationRef.current && contentIdentityRef.current === contentIdentity && sameReview(reviewIdentityRef.current, identity)) {
        if (!load.data) { setFileContentError(load.failure); return; }
        contentCacheRef.current.set(contentIdentity, load.data);
        if (contentCacheRef.current.size > FILE_CONTENT_CACHE_LIMIT) {
          const oldest = contentCacheRef.current.keys().next().value;
          if (oldest !== undefined) contentCacheRef.current.delete(oldest);
        }
        setFileContent(load.data);
      }
    } catch (error) {
      if (generation !== contentGenerationRef.current || contentIdentityRef.current !== contentIdentity || !sameReview(reviewIdentityRef.current, identity)) return;
      setFileContentError(errorMessage(error));
    } finally {
      if (generation === contentGenerationRef.current) {
        contentInFlightRef.current = false;
        if (contentIdentityRef.current === contentIdentity && sameReview(reviewIdentityRef.current, identity)) setFileContentLoading(false);
      }
    }
  }

  async function ensureFileImage(file: ChangedFile, identity: ReviewIdentity) {
    const imageIdentity = patchIdentityOf(identity, file);
    if (imageIdentityRef.current === imageIdentity && imageInFlightRef.current) return;
    const generation = ++imageGenerationRef.current;
    imageIdentityRef.current = imageIdentity;
    imageInFlightRef.current = true;
    setFileImageLoading(true); setFileImageError("");
    try {
      // Raw bytes carry no health envelope; connection failures surface as
      // their typed error below.
      const bytes = await call<ArrayBuffer>("read_review_file_bytes", { path: identity.target.kind === "worktree" ? identity.target.worktree.path : identity.repoPath, repoPath: identity.repoPath, base: identity.base, headRef: identity.target.kind === "ref" ? identity.target.name : identity.target.kind === "commit" ? identity.target.sha : null, committedOnly: identity.scope === "committed", reversed: identity.reversed, file: file.path, untracked: file.untracked }, resolveRepoSourceFor(identity.repoPath, identity.connectionId));
      if (!mountedRef.current || generation !== imageGenerationRef.current || imageIdentityRef.current !== imageIdentity || !sameReview(reviewIdentityRef.current, identity)) return;
      // Empty bytes mean the file does not exist on this side (deleted
      // images), not a renderable asset.
      if (bytes.byteLength === 0) { setFileImage(null); return; }
      const mime = imageMimeForPath(file.path) ?? "application/octet-stream";
      setFileImage(URL.createObjectURL(new Blob([bytes], { type: mime })));
    } catch (error) {
      if (!mountedRef.current || generation !== imageGenerationRef.current || imageIdentityRef.current !== imageIdentity || !sameReview(reviewIdentityRef.current, identity)) return;
      setFileImageError(errorMessage(error));
    } finally {
      if (generation === imageGenerationRef.current) {
        imageInFlightRef.current = false;
        if (mountedRef.current && imageIdentityRef.current === imageIdentity && sameReview(reviewIdentityRef.current, identity)) setFileImageLoading(false);
      }
    }
  }

  // A review degrades to "content no longer available" only when its own
  // surface is recorded gone, the index failure means the objects behind
  // it are gone, and nothing is stored on the identity: a stored
  // conversation keeps the review page up in its degraded form.
  function goneSurfaceMatching(repoPath: string, target: ReviewTarget, connectionId?: number | null): GoneSurface | null {
    const gone = surfaces[repoStateKey(repoPath, connectionId)]?.gone ?? [];
    if (target.kind === "commit") return gone.find((surface) => surface.head_sha === target.sha) ?? null;
    if (target.kind === "ref") return gone.find((surface) => surface.kind === "branch" && surface.identity_key === target.name) ?? null;
    return null;
  }

  // The inbox pane is the project overview: activating a repository lands there.
  function activateRepo(repo: Repo) {
    setDrawerOpen(false);
    selectActiveRepo(repo.path, repo.connectionId ?? null);
    setExpandedRepos((current) => ({ ...current, [repoStateKey(repo.path, repo.connectionId)]: true }));
    goInbox();
  }
  // Worktree review presets pick a view, not just a scope: working changes
  // pin the base to the checked-out branch tip, the other two restore the
  // review's default base when the working preset replaced it and keep a
  // manually picked base otherwise. The default base is only recomputed when
  // the held ref inventory is loaded for this review.
  function applyReviewPreset(preset: WorktreeReviewPreset) {
    const current = nav.current();
    if (current.kind !== "review") return;
    const identity = current.identity;
    const target = identity.target;
    if (target.kind !== "worktree") return;
    const workingBase = workingChangesBase(target.worktree);
    if (preset === "working") { changeReviewSetting(workingBase, "all", false); return; }
    const base = identity.base;
    const currentScope = refsScopeRef.current;
    const restorable = base === workingBase && currentScope?.key === refsScopeKey(identity) && currentScope.status === "loaded";
    const nextBase = restorable ? autoReviewBase(target, currentScope.refs) || base : base;
    changeReviewSetting(nextBase, preset === "all" ? "all" : "committed", identity.reversed);
  }
  // The refresh action's network step: fetch updates remote-tracking refs
  // before the local re-reads so inventory and history reflect upstream. A
  // failed fetch (offline, rejected credentials) never blocks the refresh;
  // the error surfaces and the local state still reloads.
  async function fetchProjectRemotes(
    repoPath: string,
    connectionId?: number | null,
    reportError: (message: string) => void = setOperationError,
  ): Promise<boolean> {
    const source = resolveRepoSourceFor(repoPath, connectionId);
    const stateKey = repoStateKey(repoPath, source.kind === "local" ? null : source.connectionId);
    setFetchingRepos((current) => ({ ...current, [stateKey]: true }));
    try {
      await call("fetch_project", { path: repoPath }, source);
      return true;
    } catch (error) {
      reportError(`Fetch failed: ${errorMessage(error)}`);
      return false;
    } finally {
      setFetchingRepos((current) => { const next = { ...current }; delete next[stateKey]; return next; });
    }
  }
  // The local half of a refresh: re-read the worktree list, surfaces, and
  // status counts. The refresh action runs it after its fetch; the
  // project-refreshed listener runs it alone because the agent's ping
  // already performed the fetch.
  async function relistProject(repoPath: string, connectionId?: number | null) {
    const source = resolveRepoSourceFor(repoPath, connectionId);
    if (source.kind === "unavailable") return;
    const connId = source.kind === "local" ? null : source.connectionId;
    const stateKey = repoStateKey(repoPath, connId);
    try {
      const load = adoptLoad(repoPath, await call<Worktree[] | RemoteLoad<Worktree[]>>("list_worktrees", { path: repoPath }, source));
      if (!mountedRef.current || resolveRepoSourceFor(repoPath, connId).kind === "unavailable") return;
      if (source.kind === "server") setRemoteWorktrees((current) => ({ ...current, [stateKey]: load.data ?? [] }));
      else if (source.kind === "local") setRepos((current) => current.map((item) => item.path === repoPath ? { ...item, worktrees: load.data ?? [] } : item));
      // Success clears a prior failure: the unattended reloads must self-heal.
      setRepoErrors((current) => { if (!(stateKey in current)) return current; const next = { ...current }; delete next[stateKey]; return next; });
    } catch (error) {
      if (!mountedRef.current || resolveRepoSourceFor(repoPath, connId).kind === "unavailable") return;
      setRepoErrors((current) => ({ ...current, [stateKey]: { message: errorMessage(error), code: errorCodeOf(error) } }));
    }
    if (!mountedRef.current || resolveRepoSourceFor(repoPath, connId).kind === "unavailable") return;
    void refreshSurfaces(repoPath, connId);
    setStatusNonce((nonce) => nonce + 1);
  }
  // Resolves false when the save was rejected, so the base chip drops the pick.
  async function changeBaseBranch(repoPath: string, branch: string | null): Promise<boolean> {
    try {
      await invoke("set_repo_default_base", { path: repoPath, branch });
    } catch (error) { setOperationError(errorMessage(error)); return false; }
    setStatusNonce((nonce) => nonce + 1);
    return true;
  }

  async function refreshProject() {
    const repo = activeRepo;
    if (!repo) return;
    await fetchProjectRemotes(repo.path, repo.connectionId ?? activeRepoConnectionId);
    await relistProject(repo.path, repo.connectionId ?? activeRepoConnectionId);
  }
  async function refreshCommits(entry: HistoryEntry) {
    await fetchProjectRemotes(entry.repoPath, entry.connectionId);
    await loadHistorySurface(entry);
  }
  function openSettings() { invalidateDeepLinkDispatch(); nav.push({ kind: "settings" }); }
  async function reloadConnections() {
    try {
      const loaded = await listServerConnections();
      setConnections(loaded);
      connectionsRef.current = loaded;
      const activeConnId = activeRepoConnectionIdRef.current;
      if (activeConnId !== null) {
        const activePath = activeRepoPathRef.current;
        const stillPresent = loaded.some((connection) =>
          connection.id === activeConnId && connection.projects.some((project) => project.repo_path === activePath),
        );
        if (!stillPresent) {
          const fallback = fallbackActiveRepo(localPathsRef.current, loaded);
          selectActiveRepo(fallback.path, fallback.connectionId);
          setSelectedWorktreePath("");
        }
      }
    } catch (error) {
      setOperationError(errorMessage(error));
    }
  }
  // Adding a project to a server group: the server's own open_repo
  // validates and canonicalizes the host path, then the local reference
  // row stores it. The folder picker stays a local-add affordance; server
  // paths are text, typed against that host.
  async function addProjectTo(connection: ServerConnectionRow) {
    const path = addPath.trim();
    if (!path || addingProject) return;
    setAddingProject(true);
    setOperationError("");
    try {
      const opened = await call<Repo>("open_repo", { path }, sourceForConnection(connection.id, connectionsRef.current));
      await addServerProject(connection.id, opened.path);
      setAddPath("");
      setAddingFor(null);
      await reloadConnections();
    } catch (error) {
      setOperationError(errorMessage(error));
    } finally {
      setAddingProject(false);
    }
  }
  // The attention queue reads one store-backed payload per refresh: no Git
  // runs on this path, and failures leave the previous payload in place.
  // The payload also returns to callers that need the fresh rows (the
  // announce arrival reads the actor from them).
  async function refreshAttention(activeConnections = connectionsRef.current): Promise<AttentionQueue | null> {
    const generation = ++attentionGenerationRef.current;
    try {
      const sources = connectionSources(activeConnections);
      const queues = await Promise.all(sources.map((source) => call<AttentionQueue>("list_attention", undefined, source).catch(() => null)));
      if (generation !== attentionGenerationRef.current || queues.every((queue) => queue === null)) return null;
      const merged = mergeAttention(queues.flatMap((queue, index) => (queue === null ? [] : [tagAttention(queue, sources[index])])));
      setAttention(merged);
      return merged;
    } catch {
      // keep the last payload
      return null;
    }
  }
  // Mark all seen advances the stored watermark to the current event
  // cursor: the Activity divider clears and the Recent bucket
  // drains on the queue refresh that follows.
  async function markActivitySeen() {
    if (portalLocation?.connectionId != null) return;
    setMarkingSeen(true);
    try {
      const seenId = await invoke<number>("mark_activity_seen");
      setPortalActivity((current) => current && current.scopeKey === "all" ? { ...current, seen_id: seenId } : current);
      await refreshAttention();
    } catch (error) {
      setOperationError(errorMessage(error));
    } finally {
      setMarkingSeen(false);
    }
  }
  function goInbox() { invalidateDeepLinkDispatch(); nav.push({ kind: "inbox" }); }
  function openPortal(entry: Extract<AppLocation, { kind: "portal" }>) { invalidateDeepLinkDispatch(); nav.push(entry); }
  // Opening a queue or portal row lands on the review it points at: the
  // live worktree review when the surface still exists, otherwise the
  // recorded head as a commit review against the request's base. The
  // project does not have to be registered: the row carries the stored
  // refs, so a moved or removed project still opens and degrades to its
  // stored conversation where Git cannot resolve. Shared by the inbox and
  // the Reviews and Threads tab rows.
  function openReviewIdentity(row: ReviewIdentityRef, focusedCommentId: number | null = null, connectionId?: number | null, prefetchedWorktrees?: Worktree[]) {
    const connId = connectionId ?? row.connection_id ?? null;
    const repo = findRepo(reposRef.current, row.repo_path, connId) ?? findRepo(allRepos, row.repo_path, connId);
    if (repo) selectActiveRepo(repo.path, repo.connectionId ?? connId);
    if (row.target_kind === "worktree") {
      const worktree = (prefetchedWorktrees ?? repo?.worktrees)?.find((item) => worktreeKey(item.path) === worktreeKey(row.target_key));
      if (worktree) {
        setSelectedWorktreePath(worktree.path);
        // The stored base pins the session the row's requests and
        // comments live on; the auto base would open a different,
        // conversation-less review.
        void openReview({ kind: "worktree", worktree }, row.repo_path, { base: row.base_sha, connectionId: connId }, undefined, focusedCommentId);
        return;
      }
    }
    // A worktree row without a live worktree falls back to its recorded
    // head; with none recorded there is nothing reviewable to open. The
    // recordedKey keeps the comment session on the row's stored identity,
    // so its conversation follows the stand-in target.
    const head = row.head_sha ?? (row.target_kind === "head" ? row.target_key : null);
    if (head) void openReview({ kind: "commit", sha: head, parents: [], defaultBaseAncestor: false }, row.repo_path, { base: row.base_sha, recordedKey: { targetKey: row.target_key, targetKind: row.target_kind }, connectionId: connId }, undefined, focusedCommentId);
  }
  // A thread row's open: the review location carries the focused comment
  // id so the comments pane scrolls to the thread.
  function openThreadInReview(row: ReviewIdentityRef, focusedCommentId: number) {
    openReviewIdentity(row, focusedCommentId);
  }
  function openPortalThread(commentId: number, connectionId: number | null = threadLocation?.connectionId ?? null) {
    invalidateDeepLinkDispatch();
    nav.push({ kind: "thread", commentId, connectionId });
  }

  function openAttentionRow(row: AttentionRow) {
    openReviewIdentity(row);
  }
  // One landing for every notification-worthy moment (deliveries and
  // announces), and the single place the focus rule and the master toggle
  // are evaluated: the cue always records the entry so it also records
  // what happened while the window was covered, and an unfocused window
  // additionally gets an OS toast. A denied permission or failed send
  // never loses the arrival; the cue already holds it.
  async function arrive(entry: ArrivalEntry) {
    await settingsReadyRef.current;
    if (!mountedRef.current || !canDeliverArrival(settingsLoadStateRef.current, settingsRef.current.notifications_enabled)) return;
    setArrivals((current) => [...current, entry]);
    if (document.hasFocus()) return;
    try {
      let granted = await isPermissionGranted();
      if (!granted) granted = (await requestPermission()) === "granted";
      if (!granted || !mountedRef.current) return;
      const project = arrivalProjectLabel(reposRef.current, entry.repo_path, entry.connectionId ?? null);
      const change = arrivalChangeLabel(entry.target_kind, entry.target_key);
      sendNotification({ title: entry.actor, body: `${entry.actor} ${arrivalSentenceBody(entry.moment, change, project)}` });
    } catch {
      // The cue holds the arrival; a failed toast send is non-fatal.
    }
  }
  // Activating an arrival opens the review the submission targeted: the
  // worktree row when it is loaded, otherwise the commit review re-derived
  // from the recorded identity (the base override pins the recorded base).
  // The lookup reads every rendered project, so a server-backed arrival
  // opens its review the same way a local one does.
  function openArrival(entry: ArrivalEntry) {
    const gen = ++deepLinkDispatchGenRef.current;
    const connId = entry.connectionId ?? null;
    const row: ReviewIdentityRef = {
      repo_path: entry.repo_path,
      base_sha: entry.base_sha,
      target_key: entry.target_key,
      target_kind: entry.target_kind,
      head_sha: entry.target_kind === "head" ? entry.target_key : null,
      connection_id: connId,
    };
    if (entry.target_kind === "head") {
      openReviewIdentity(row, null, connId);
      return;
    }
    const repo = findRepo(reposRef.current, entry.repo_path, connId) ?? findRepo(allRepos, entry.repo_path, connId);
    const cached = repo?.worktrees.find((item) => worktreeKey(item.path) === worktreeKey(entry.target_key));
    if (cached) {
      openReviewIdentity(row, null, connId, repo?.worktrees);
      return;
    }
    void (async () => {
      try {
        const worktrees = await ensureRepoWorktrees(entry.repo_path, connId, entry.target_key);
        if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
        if (!worktrees.some((item) => worktreeKey(item.path) === worktreeKey(entry.target_key))) {
          setOperationError("That worktree is no longer available.");
          return;
        }
        openReviewIdentity(row, null, connId, worktrees);
      } catch (error) {
        if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
      }
    })();
  }
  function openLatestArrival() {
    const arrival = arrivals[arrivals.length - 1];
    if (!arrival) return;
    openArrival(arrival);
    setArrivals((current) => {
      const index = current.lastIndexOf(arrival);
      return index === -1 ? current : [...current.slice(0, index), ...current.slice(index + 1)];
    });
  }
  function dismissArrivals() { setArrivals([]); }
  async function commitSettings(next: Settings, surfaceError: boolean) {
    const writeGen = ++settingsWriteGenRef.current;
    settingsRef.current = next;
    if (surfaceError) setSettingsSaveError("");
    applyTheme(next.theme);
    setSettings(next);
    const run = settingsSaveTailRef.current.then(() => persistSettings(next));
    settingsSaveTailRef.current = run.then(() => undefined, () => undefined);
    try {
      const loaded = normalizeSettings(await run);
      if (!mountedRef.current) return;
      // set_settings intentionally omits skill_prompt_key; preserve any
      // concurrent set_skill_prompt dismissal recorded in confirmedSettingsRef.
      const persisted: Settings = { ...loaded, skill_prompt_key: confirmedSettingsRef.current.skill_prompt_key };
      confirmedSettingsRef.current = persisted;
      settingsLoadStateRef.current = "loaded";
      setSettingsLoadState("loaded");
      if (writeGen === settingsWriteGenRef.current) {
        settingsRef.current = persisted;
        setSettings(persisted);
      }
    } catch (error) {
      // Only the write that still owns the ref may roll it back, and always
      // to the last confirmed settings rather than an earlier failed write.
      if (!mountedRef.current) return;
      if (writeGen === settingsWriteGenRef.current) {
        const confirmed = confirmedSettingsRef.current;
        settingsRef.current = confirmed;
        applyTheme(confirmed.theme);
        setSettings(confirmed);
      }
      if (surfaceError) setSettingsSaveError(errorMessage(error));
    }
  }
  async function changeZoom(resolve: (current: number) => number) {
    if (settingsLoadStateRef.current === "pending") await settingsReadyRef.current;
    if (!mountedRef.current || settingsLoadStateRef.current !== "loaded") return;
    const target = snapZoom(resolve(settingsRef.current.zoom));
    if (target === settingsRef.current.zoom) return;
    await commitSettings({ ...settingsRef.current, zoom: target }, false);
  }
  async function changeReadingPaneScale(direction: 1 | -1) {
    if (settingsLoadStateRef.current === "pending") await settingsReadyRef.current;
    if (!mountedRef.current || settingsLoadStateRef.current !== "loaded") return;
    const target = stepTextScale(settingsRef.current.reading_pane_scale, direction);
    if (target === settingsRef.current.reading_pane_scale) return;
    await commitSettings({ ...settingsRef.current, reading_pane_scale: target }, false);
  }
  // All preference writes build on the latest settings via settingsRef once
  // startup settings have loaded. The closure reaches settings only through
  // refs, so its identity holds for the app's lifetime.
  const updateSettingsPatch = useCallback(async (patch: Partial<Settings>) => {
    if (settingsLoadStateRef.current === "pending") await settingsReadyRef.current;
    if (!mountedRef.current) return;
    if (settingsLoadStateRef.current !== "loaded") {
      setSettingsSaveError("Preferences could not be loaded; reload WorktreeView before changing them.");
      return;
    }
    await commitSettings({ ...settingsRef.current, ...patch }, true);
  }, []);
  const changeFileView = useCallback((changed_files_view: ChangedFilesView) => { void updateSettingsPatch({ changed_files_view }); }, [updateSettingsPatch]);
  const changePaneVisibility = useCallback((next: { files: boolean; comments: boolean }) => { void updateSettingsPatch({ files_pane_visible: next.files, comments_pane_visible: next.comments }); }, [updateSettingsPatch]);
  function changePaneWidth(width: number) {
    const clamped = Math.min(MAX_PANE_WIDTH, Math.max(MIN_PANE_WIDTH, Math.round(width)));
    void updateSettingsPatch({ [paneTab === "canvas" ? "canvas_pane_width" : "comments_pane_width"]: clamped });
  }
  function commitPaneWidth(width: number) { changePaneWidth(width); }
  function resetPaneWidth() {
    void updateSettingsPatch({ [paneTab === "canvas" ? "canvas_pane_width" : "comments_pane_width"]: paneTab === "canvas" ? defaultSettings.canvas_pane_width : defaultSettings.comments_pane_width });
  }
  function changeFilesWidth(width: number) {
    const clamped = Math.min(MAX_PANE_WIDTH, Math.max(MIN_PANE_WIDTH, Math.round(width)));
    void updateSettingsPatch({ files_pane_width: clamped });
  }
  function commitFilesWidth(width: number) { changeFilesWidth(width); }
  const resetFilesWidth = useCallback(() => { void updateSettingsPatch({ files_pane_width: defaultSettings.files_pane_width }); }, [updateSettingsPatch]);
  async function refreshCanvasDocs(repoPath: string, connectionId: number | null = null) {
    const source = resolveRepoSourceFor(repoPath, connectionId);
    if (source.kind !== "local") return;
    const stateKey = repoStateKey(repoPath, connectionId);
    try {
      const docs = await call<CanvasDocRow[]>("list_canvas_docs", { repoPath }, source);
      setCanvasDocs((current) => ({ ...current, [stateKey]: docs }));
    } catch { /* keep the last listing; the next open retries */ }
  }
  function serverLabelForRepo(repoPath: string, connectionId?: number | null): string | null {
    const source = resolveRepoSourceFor(repoPath, connectionId);
    if (source.kind !== "server") return null;
    const connection = connectionsRef.current.find((candidate) => candidate.id === source.connectionId);
    return serverQueryValue(connection, connectionsRef.current);
  }
  function nextDeepLinkNonce(): number {
    const next = Math.max(Date.now(), deepLinkNonceRef.current + 1);
    deepLinkNonceRef.current = next;
    return next;
  }
  async function ensureRepoWorktrees(repoPath: string, connectionId: number | null, requiredWorktreePath?: string | null): Promise<Worktree[]> {
    const source = resolveRepoSourceFor(repoPath, connectionId);
    if (source.kind === "unavailable") {
      throw { code: "server_unavailable", message: source.message } satisfies CommandError;
    }
    const connId = source.kind === "server" ? source.connectionId : null;
    const existing = findRepo(reposRef.current, repoPath, connId)?.worktrees;
    if (
      existing
      && existing.length > 0
      && (!requiredWorktreePath || existing.some((item) => worktreeKey(item.path) === worktreeKey(requiredWorktreePath)))
    ) {
      return existing;
    }
    const load = adoptLoad(repoPath, await call<Worktree[] | RemoteLoad<Worktree[]>>("list_worktrees", { path: repoPath }, source));
    const worktrees = load.data ?? [];
    if (source.kind === "server") {
      const stateKey = repoStateKey(repoPath, source.connectionId);
      setRemoteWorktrees((current) => ({ ...current, [stateKey]: worktrees }));
      reposRef.current = reposRef.current.map((item) => (item.path === repoPath && item.connectionId === source.connectionId ? { ...item, worktrees } : item));
    } else {
      setRepos((current) => current.map((item) => item.path === repoPath ? { ...item, worktrees } : item));
      reposRef.current = reposRef.current.map((item) => (item.path === repoPath && (item.connectionId ?? null) === null ? { ...item, worktrees } : item));
    }
    return worktrees;
  }
  async function handleDeepLinkEvent(event: DeepLinkEvent) {
    await startupHydratedRef.current;
    if (!mountedRef.current || !shouldProcessDeepLinkEvent(lastDeepLinkIdRef.current, event.id)) return;
    lastDeepLinkIdRef.current = event.id;
    await handleDeepLinkUrl(event.url);
  }
  async function handleDeepLinkUrl(url: string) {
    const gen = ++deepLinkDispatchGenRef.current;
    updatePendingDeepLinkConfirm(null);
    updatePendingDeepLinkFetch(null);
    setPendingReviewJump(null);
    updatePendingHistorySelect(null);
    activeDeepLinkReviewRef.current = null;
    activeDeepLinkHistoryRef.current = null;
    try {
      const resolved = await invoke<ResolvedDeepLink>("resolve_deep_link", { url });
      if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
      await applyResolvedDeepLink(resolved, url, gen);
    } catch (error) {
      if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
    }
  }
  async function applyResolvedDeepLink(result: ResolvedDeepLink, rawUrl: string, gen: number) {
    updatePendingDeepLinkConfirm(null);
    updatePendingDeepLinkFetch(null);
    setPendingReviewJump(null);
    updatePendingHistorySelect(null);
    activeDeepLinkReviewRef.current = null;
    activeDeepLinkHistoryRef.current = null;
    setOperationError("");

    switch (result.kind) {
      case "open_repo":
        runDeepLinkNav(() => {
          selectActiveRepo(result.repo_path, result.connection_id);
          goInbox();
        });
        if (result.connection_id !== null) {
          void ensureRepoWorktrees(result.repo_path, result.connection_id).catch(() => undefined);
        }
        return;
      case "open_review": {
        let target: ReviewTarget;
        const preset: { base?: string; scope?: ReviewScope; reversed?: boolean; recordedKey?: RecordedKey; connectionId: number | null } = {
          reversed: result.reversed,
          connectionId: result.connection_id,
        };
        if (result.base) preset.base = result.base;
        if (result.pruned_recorded_key && result.commit) {
          target = { kind: "commit", sha: result.commit, parents: [], defaultBaseAncestor: false };
          preset.scope = "committed";
          preset.recordedKey = {
            targetKey: result.pruned_recorded_key.target_key,
            targetKind: result.pruned_recorded_key.target_kind,
          };
        } else if (result.commit) {
          target = { kind: "commit", sha: result.commit, parents: [], defaultBaseAncestor: false };
          preset.scope = "committed";
        } else if (result.target_ref) {
          target = { kind: "ref", name: result.target_ref };
          preset.scope = "committed";
        } else {
          let worktrees: Worktree[];
          try {
            worktrees = await ensureRepoWorktrees(result.repo_path, result.connection_id, result.worktree_path);
          } catch (error) {
            if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
            return;
          }
          if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
          const worktree = result.worktree_path
            ? worktrees.find((item) => worktreeKey(item.path) === worktreeKey(result.worktree_path!))
            : worktrees[0];
          if (!worktree) {
            setOperationError(
              result.worktree_path
                ? `Worktree '${result.worktree_path}' is no longer available.`
                : "No worktrees are available for that repository.",
            );
            return;
          }
          setSelectedWorktreePath(worktree.path);
          target = { kind: "worktree", worktree };
          if (result.scope === "working") {
            preset.base = result.base ?? workingChangesBase(worktree);
            preset.scope = "all";
          } else if (result.scope === "committed" || result.base === "empty-tree") {
            preset.scope = "committed";
          } else {
            preset.scope = "all";
          }
        }
        runDeepLinkNav(() => {
          selectActiveRepo(result.repo_path, result.connection_id);
          void openReview(target, result.repo_path, preset);
        });
        const reviewSession = reviewSessionRef.current;
        activeDeepLinkReviewRef.current = {
          session: reviewSession,
          rawUrl,
          repoPath: result.repo_path,
          connectionId: result.connection_id,
          missingRefHint: result.target_ref ?? result.commit ?? result.base ?? "",
          targetSummary: `review for ${result.repo_path}`,
        };
        if (result.file) {
          setPendingReviewJump({
            session: reviewSession,
            repoPath: result.repo_path,
            connectionId: result.connection_id,
            file: result.file,
            line: result.line ?? 1,
            view: result.view ?? "diff",
            nonce: nextDeepLinkNonce(),
          });
        }
        return;
      }
      case "open_history": {
        selectActiveRepo(result.repo_path, result.connection_id);
        const startPointLabel = shortToken(result.target_ref ?? result.commit ?? "HEAD");
        const startRef = result.target_ref ?? result.commit ?? undefined;
        const worktreePath = result.worktree_path ?? undefined;
        activeDeepLinkHistoryRef.current = {
          rawUrl,
          repoPath: result.repo_path,
          connectionId: result.connection_id,
          startPointLabel,
          missingRefHint: result.target_ref ?? result.commit ?? "",
          targetSummary: `history for ${result.repo_path}`,
        };
        setHistory(null);
        runDeepLinkNav(() => {
          openHistoryEntry({ repoPath: result.repo_path, startPointLabel, startRef, worktreePath, connectionId: result.connection_id });
        });
        if (result.commit || result.file) {
          updatePendingHistorySelect({
            id: nextDeepLinkNonce(),
            repoPath: result.repo_path,
            connectionId: result.connection_id,
            startPointLabel,
            startRef: startRef ?? null,
            worktreePath: worktreePath ?? null,
            commit: result.commit,
            selectedCommitSha: null,
            file: result.file,
            rawUrl,
            phase: "select_commit",
          });
        }
        return;
      }
      case "open_thread": {
        if (result.connection_id !== null) {
          try {
            await call<PortalThreadRecord>("get_portal_thread", { rootCommentId: result.comment_id }, sourceForConnection(result.connection_id, connectionsRef.current));
          } catch (error) {
            if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
            return;
          }
          if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
        }
        runDeepLinkNav(() => {
          openPortalThread(result.comment_id, result.connection_id);
        });
        return;
      }
      case "open_canvas": {
        const revealCanvasDoc = (docId: number, repoPath: string, connId: number | null) => {
          if (!settingsRef.current.comments_pane_visible) {
            changePaneVisibility({ files: settingsRef.current.files_pane_visible, comments: true });
          }
          setPaneTab("canvas");
          setTargetedCanvasDoc({ id: docId, repoPath, connectionId: connId, nonce: nextDeepLinkNonce() });
        };
        if (result.connection_id === null && result.repo_path) {
          try {
            const docs = await call<CanvasDocRow[]>("list_canvas_docs", { repoPath: result.repo_path }, resolveRepoSourceFor(result.repo_path, null));
            if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
            const stateKey = repoStateKey(result.repo_path, null);
            setCanvasDocs((current) => ({ ...current, [stateKey]: docs }));
            const doc = docs.find((candidate) => candidate.id === result.comment_id);
            if (!doc) {
              setOperationError("No canvas document with that ID exists.");
              return;
            }
            const worktrees = doc.target_kind === "worktree"
              ? await ensureRepoWorktrees(doc.repo_path, null, doc.target_key)
              : undefined;
            if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
            if (runDeepLinkNav(() => openCanvasDoc(doc, null, undefined, null, worktrees))) {
              revealCanvasDoc(doc.id, doc.repo_path, null);
            }
          } catch (error) {
            if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
          }
          return;
        }
        if (result.connection_id !== null) {
          try {
            const detail = await call<PortalThreadRecord>("get_portal_thread", { rootCommentId: result.comment_id }, sourceForConnection(result.connection_id, connectionsRef.current));
            if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
            if (!detail.root.kind) {
              setOperationError("That comment is not a canvas document.");
              return;
            }
            const doc: CanvasDocRow = {
              ...detail.root,
              repo_path: detail.repo_path,
              base_sha: detail.base_sha,
              target_key: detail.target_key,
              target_kind: detail.target_kind,
            };
            const stateKey = repoStateKey(doc.repo_path, result.connection_id);
            setCanvasDocs((current) => ({
              ...current,
              [stateKey]: [doc, ...(current[stateKey] ?? []).filter((existing) => existing.id !== doc.id)],
            }));
            let worktrees: Worktree[] | undefined;
            if (doc.target_kind === "worktree") {
              try {
                worktrees = await ensureRepoWorktrees(doc.repo_path, result.connection_id, doc.target_key);
              } catch (error) {
                if (!detail.head_sha) throw error;
              }
              if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
            }
            if (runDeepLinkNav(() => openCanvasDoc(doc, null, undefined, result.connection_id, worktrees, detail.head_sha))) {
              revealCanvasDoc(doc.id, doc.repo_path, result.connection_id);
            }
          } catch (error) {
            if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
          }
          return;
        }
        setOperationError("No canvas document with that ID exists.");
        return;
      }
      case "open_request": {
        if (result.connection_id === null) {
          if (!result.repo_path || !result.base_sha || !result.target_key || !result.target_kind) {
            setOperationError("Review request details were incomplete.");
            return;
          }
          let worktrees: Worktree[] | undefined;
          if (result.target_kind === "worktree") {
            try {
              worktrees = await ensureRepoWorktrees(result.repo_path, null, result.target_key);
            } catch (error) {
              if (!result.head_sha) {
                if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
                return;
              }
            }
            if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
          }
          runDeepLinkNav(() => {
            openReviewIdentity({
              repo_path: result.repo_path!,
              base_sha: result.base_sha!,
              target_key: result.target_key!,
              target_kind: result.target_kind!,
              head_sha: result.head_sha,
            }, null, null, worktrees);
          });
          return;
        }
        const source = sourceForConnection(result.connection_id, connectionsRef.current);
        try {
          const queue = await call<AttentionQueue>("list_attention", undefined, source);
          if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
          const queued = attentionRows(queue).find((row) => row.request_id === result.request_id);
          if (queued) {
            let worktrees: Worktree[] | undefined;
            if (queued.target_kind === "worktree") {
              try {
                worktrees = await ensureRepoWorktrees(queued.repo_path, result.connection_id, queued.target_key);
              } catch (error) {
                if (!queued.head_sha) throw error;
              }
              if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
            }
            runDeepLinkNav(() => {
              openReviewIdentity(queued, null, result.connection_id, worktrees);
            });
            return;
          }
          const reviews = await call<PortalReviewRow[]>("list_portal_reviews", { repoPath: null, stateFilter: null, search: null }, source);
          if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
          const candidates = reviews.filter((row) => row.status !== "");
          let matched: ReviewRequestRow | null = null;
          let hadLookupFailure = false;
          for (let start = 0; start < candidates.length && !matched; start += 4) {
            const batch = candidates.slice(start, start + 4);
            const pages = await Promise.all(
              batch.map((row) =>
                call<ReviewRequestRow[]>(
                  "list_requests",
                  { repoPath: row.repo_path, baseSha: row.base_sha, targetKey: row.target_key, targetKind: row.target_kind },
                  source,
                ).catch(() => null),
              ),
            );
            if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
            for (const rows of pages) {
              if (rows === null) {
                hadLookupFailure = true;
                continue;
              }
              const found = rows.find((req) => req.id === result.request_id);
              if (found) { matched = found; break; }
            }
          }
          if (!matched) {
            setOperationError(
              hadLookupFailure
                ? "Could not finish searching review requests on that server."
                : "No review request with that ID exists on that server.",
            );
            return;
          }
          let worktrees: Worktree[] | undefined;
          if (matched.target_kind === "worktree") {
            try {
              worktrees = await ensureRepoWorktrees(matched.repo_path, result.connection_id, matched.target_key);
            } catch (error) {
              if (!matched.head_sha) throw error;
            }
            if (!mountedRef.current || gen !== deepLinkDispatchGenRef.current) return;
          }
          runDeepLinkNav(() => {
            openReviewIdentity({
              repo_path: matched.repo_path,
              base_sha: matched.base_sha,
              target_key: matched.target_key,
              target_kind: matched.target_kind,
              head_sha: matched.head_sha,
            }, null, result.connection_id, worktrees);
          });
        } catch (error) {
          if (mountedRef.current && gen === deepLinkDispatchGenRef.current) setOperationError(errorMessage(error));
        }
        return;
      }
      case "open_portal":
        nav.push({ kind: "portal", tab: result.tab, filters: portalFiltersFromDeepLink(result.tab, result.repo, result.state), connectionId: result.connection_id });
        return;
      case "needs_repo_confirmation":
        updatePendingDeepLinkConfirm({ id: nextDeepLinkNonce(), path: result.path, rawUrl: result.raw_url, targetSummary: result.target_summary, busy: false });
        return;
      case "needs_fetch":
        runDeepLinkNav(() => {
          selectActiveRepo(result.repo_path, null);
          goInbox();
        });
        updatePendingDeepLinkFetch({ id: nextDeepLinkNonce(), repoPath: result.repo_path, connectionId: null, missingRef: result.missing_ref, rawUrl: result.raw_url, targetSummary: result.target_summary, busy: false });
        return;
      case "error":
        setOperationError(result.message);
        return;
    }
  }
  async function confirmDeepLinkRepo() {
    const pending = pendingDeepLinkConfirm;
    if (!pending || pending.busy) return;
    const confirmId = pending.id;
    const dispatchGen = deepLinkDispatchGenRef.current;
    const stillOwns = () => mountedRef.current && pendingDeepLinkConfirmIdRef.current === confirmId && deepLinkDispatchGenRef.current === dispatchGen;
    setPendingDeepLinkConfirm((current) => current && current.id === confirmId ? { ...current, busy: true } : current);
    setOperationError("");
    try {
      const repo = await invoke<Repo>("open_repo", { path: pending.path });
      if (!mountedRef.current) return;
      const currentLocalRepos = reposRef.current.filter((item) => (item.connectionId ?? null) === null);
      const nextLocalRepos = [repo, ...currentLocalRepos.filter((item) => item.path !== repo.path)];
      setRepos((current) => [repo, ...current.filter((item) => item.path !== repo.path)]);
      localPathsRef.current = nextLocalRepos.map((item) => item.path);
      reposRef.current = [
        ...nextLocalRepos,
        ...reposRef.current.filter((item) => (item.connectionId ?? null) !== null),
      ];
      setRepoErrors((current) => { const next = { ...current }; delete next[repo.path]; return next; });
      if (stillOwns()) {
        selectActiveRepo(repo.path, null);
        setSelectedWorktreePath("");
      }
      const load = adoptLoad(repo.path, await invoke<Worktree[] | RemoteLoad<Worktree[]>>("list_worktrees", { path: repo.path }));
      if (!mountedRef.current) return;
      const worktrees = load.data ?? [];
      setRepos((current) => current.map((item) => item.path === repo.path ? { ...item, worktrees } : item));
      reposRef.current = reposRef.current.map((item) => item.path === repo.path && (item.connectionId ?? null) === null ? { ...item, worktrees } : item);
      if (!stillOwns()) {
        if (pendingDeepLinkConfirmIdRef.current === confirmId) updatePendingDeepLinkConfirm(null);
        return;
      }
      updatePendingDeepLinkConfirm(null);
      await handleDeepLinkUrl(pending.rawUrl);
    } catch (error) {
      if (stillOwns()) {
        updatePendingDeepLinkConfirm(null);
        setOperationError(errorMessage(error));
      } else if (mountedRef.current && pendingDeepLinkConfirmIdRef.current === confirmId) {
        updatePendingDeepLinkConfirm(null);
      }
    }
  }
  async function retryDeepLinkAfterFetch() {
    const pending = pendingDeepLinkFetch;
    if (!pending || pending.busy) return;
    const fetchId = pending.id;
    const dispatchGen = deepLinkDispatchGenRef.current;
    const stillOwns = () => mountedRef.current && pendingDeepLinkFetchIdRef.current === fetchId && deepLinkDispatchGenRef.current === dispatchGen;
    setPendingDeepLinkFetch((current) => current && current.id === fetchId ? { ...current, busy: true } : current);
    const ok = await fetchProjectRemotes(pending.repoPath, pending.connectionId, (message) => {
      if (stillOwns()) setOperationError(message);
    });
    if (!stillOwns()) {
      if (mountedRef.current && pendingDeepLinkFetchIdRef.current === fetchId) updatePendingDeepLinkFetch(null);
      return;
    }
    if (!ok) {
      setPendingDeepLinkFetch((current) => current && current.id === fetchId ? { ...current, busy: false } : current);
      return;
    }
    await relistProject(pending.repoPath, pending.connectionId);
    if (!stillOwns()) {
      if (mountedRef.current && pendingDeepLinkFetchIdRef.current === fetchId) updatePendingDeepLinkFetch(null);
      return;
    }
    setHistory(null);
    updatePendingDeepLinkFetch(null);
    await handleDeepLinkUrl(pending.rawUrl);
  }
  deepLinkEventHandlerRef.current = handleDeepLinkEvent;
  deepLinkUrlHandlerRef.current = handleDeepLinkUrl;
  const onMarkdownDeepLink = useCallback((url: string) => {
    void deepLinkUrlHandlerRef.current(url);
  }, []);
  function canvasContextFor(repoPath: string | undefined, connectionId?: number | null): CanvasPaneContext | undefined {
    const stateKey = repoPath ? repoStateKey(repoPath, connectionId) : "";
    const docs = repoPath ? canvasDocs[stateKey] : undefined;
    if (!docs || docs.length === 0 || !repoPath) return undefined;
    const connId = connectionId ?? null;
    const serverLabel = serverLabelForRepo(repoPath, connectionId);
    const matchesTarget = targetedCanvasDoc !== null
      && targetedCanvasDoc.repoPath === repoPath
      && targetedCanvasDoc.connectionId === connId;
    return {
      docs,
      onCodeRef: (doc, reference) => openCanvasCodeRef(doc, reference, connId),
      resolve: sourceResolverFor(connectionId),
      selectedDocId: matchesTarget ? targetedCanvasDoc.id : null,
      selectedDocNonce: matchesTarget ? targetedCanvasDoc.nonce : undefined,
      serverLabel,
      canCopyLink: connId === null || serverLabel !== null,
    };
  }
  function navigate(delta: number) { if (delta < 0 ? !nav.canBack() : !nav.canForward()) return; invalidateDeepLinkDispatch(); if (delta < 0) nav.back(); else nav.forward(); }
  function handleReviewBack() { invalidateDeepLinkDispatch(); const previous = nav.peekBack(); if (previous?.kind === "commit-history" || previous?.kind === "portal" || previous?.kind === "thread") nav.back(); else goInbox(); }
  function selectHistoryCommit(commit: CommitInfo) {
    const current = nav.current();
    if (current.kind !== "commit-history") return;
    if (current.selectedCommit?.sha !== commit.sha) {
      ++reviewSessionRef.current;
      reviewIndexSessionRef.current = 0;
      setReviewIndex(null);
    }
    nav.replace({ ...current, selectedCommit: commit, selectedFile: null });
  }
  // A history row's corner button pins the review base to that commit: the
  // open review re-bases in place, and a history quick-look escalates to the
  // full review of its selected commit against the picked fork point.
  function pickCommitBase(commit: CommitInfo) {
    const current = nav.current();
    if (current.kind === "review") changeReviewSetting(commit.sha);
    else if (current.kind === "commit-history" && current.selectedCommit) void openReview(commitTargetOf(current.selectedCommit), current.repoPath, { base: commit.sha, connectionId: current.connectionId ?? null }, current.startRef ?? undefined);
  }
  function openHistoryEntry(entry: HistoryEntry) { invalidateDeepLinkDispatch(); nav.push({ kind: "commit-history", repoPath: entry.repoPath, startPointLabel: entry.startPointLabel, startRef: entry.startRef ?? null, worktreePath: entry.worktreePath ?? null, selectedCommit: null, selectedFile: null, connectionId: entry.connectionId ?? null }); }
  async function loadHistorySurface(entry: HistoryEntry) {
    const generation = ++historyGenerationRef.current;
    setHistory({ ...entry, commits: [], hasMore: false, loading: true, error: "" });
    setHistoryRefs({ heads: [], remotes: [], tags: [], default_base: null });
    let against: string | null = null;
    try {
      const load = adoptLoad(entry.repoPath, await call<RefInventory | RemoteLoad<RefInventory>>("list_refs", { path: entry.repoPath, worktreeBranch: null, targetRef: entry.startRef ?? null }, resolveRepoSourceFor(entry.repoPath, entry.connectionId)));
      if (generation !== historyGenerationRef.current) return;
      if (!load.data) {
        setHistory((current) => current && current.repoPath === entry.repoPath && (current.connectionId ?? null) === (entry.connectionId ?? null) && current.startPointLabel === entry.startPointLabel ? { ...current, loading: false, error: load.failure } : current);
        return;
      }
      setHistoryRefs(load.data);
      against = load.data.default_base;
    } catch (error) {
      if (generation !== historyGenerationRef.current) return;
      setHistory((current) => current && current.repoPath === entry.repoPath && (current.connectionId ?? null) === (entry.connectionId ?? null) && current.startPointLabel === entry.startPointLabel ? { ...current, loading: false, error: errorMessage(error), errorCode: errorCodeOf(error) } : current);
      return;
    }
    await loadHistoryPage(entry, generation, 0, against, false);
  }
  async function loadHistoryPage(entry: HistoryEntry, generation: number, skip: number, against: string | null, append: boolean) {
    try {
      const load = adoptLoad(entry.repoPath, await call<CommitPage | RemoteLoad<CommitPage>>("list_commits", { path: entry.worktreePath ?? entry.repoPath, repoPath: entry.repoPath, startRef: entry.startRef ?? null, against, skip, limit: COMMIT_PAGE_SIZE }, resolveRepoSourceFor(entry.repoPath, entry.connectionId)));
      if (generation !== historyGenerationRef.current) return;
      if (!load.data) {
        setHistory((current) => current && current.repoPath === entry.repoPath && (current.connectionId ?? null) === (entry.connectionId ?? null) && current.startPointLabel === entry.startPointLabel ? { ...current, loading: false, error: load.failure, errorCode: undefined } : current);
        return;
      }
      const page = load.data;
      setHistory((current) => current && current.repoPath === entry.repoPath && (current.connectionId ?? null) === (entry.connectionId ?? null) && current.startPointLabel === entry.startPointLabel ? { ...current, commits: append ? [...current.commits, ...page.commits] : page.commits, hasMore: page.has_more, loading: false, error: "", errorCode: undefined } : current);
    } catch (error) {
      if (generation !== historyGenerationRef.current) return;
      setHistory((current) => current && current.repoPath === entry.repoPath && (current.connectionId ?? null) === (entry.connectionId ?? null) && current.startPointLabel === entry.startPointLabel ? { ...current, loading: false, error: errorMessage(error), errorCode: errorCodeOf(error) } : current);
    }
  }
  async function loadMoreHistory() {
    const current = history;
    if (!current || current.loading) return;
    const generation = ++historyGenerationRef.current;
    setHistory((inFlight) => inFlight ? { ...inFlight, loading: true } : inFlight);
    await loadHistoryPage(current, generation, current.commits.length, historyRefs.default_base, true);
  }

  const diffPrefs = useMemo<DiffPreferences>(() => ({ layout: settings.diff_layout, whitespaceVisible: settings.whitespace_visible, lineWrap: settings.line_wrap, syntaxVisible: settings.syntax_visible, inlineCommentsVisible: settings.inline_comments_visible }), [settings.diff_layout, settings.whitespace_visible, settings.line_wrap, settings.syntax_visible, settings.inline_comments_visible]);
  const reviewRemote = reviewLocation ? resolveRepoSourceFor(reviewLocation.identity.repoPath, reviewLocation.identity.connectionId).kind !== "local" : false;
  const historyRemote = historyLocation ? resolveRepoSourceFor(historyLocation.repoPath, historyLocation.connectionId).kind !== "local" : false;
  const diffToggles = <DiffToggles settings={settings} onChange={updateSettingsPatch} />;
  const goneReview = reviewLocation && reviewIndex !== null && reviewIndex.error && (reviewIndex.error_code === "unresolvable_ref" || reviewIndex.error_code === "git_execution") ? goneSurfaceMatching(reviewLocation.identity.repoPath, reviewLocation.identity.target, reviewLocation.identity.connectionId) : null;
  // The partial-clone recovery offer: only when the live review failed for
  // missing promisor content and the review knows which remote branch it
  // came from.
  const activeReviewIdentity: ReviewIdentity | null = reviewLocation?.identity.base ? reviewLocation.identity : historyLocation?.selectedCommit ? { repoPath: historyLocation.repoPath, base: historyLocation.selectedCommit.parents[0] ?? "empty-tree", target: commitTargetOf(historyLocation.selectedCommit), scope: "committed", reversed: false, originRef: historyLocation.startRef ?? undefined, connectionId: historyLocation.connectionId ?? null } : null;
  // The action's identity holds while its inputs hold; the run reads the
  // live review identity through a ref so a click always reloads the
  // review as it stands at click time.
  const activeReviewIdentityRef = useRef<ReviewIdentity | null>(null);
  activeReviewIdentityRef.current = activeReviewIdentity;
  const branchFetchAction = useMemo(() => {
    const ref = activeReviewIdentity?.originRef;
    if (!ref?.startsWith("refs/remotes/") || !reviewIndex?.error || reviewIndex.error_code !== "partial_clone_content") return null;
    return { ref, busy: fetchingBranchObjects, run: () => { const identity = activeReviewIdentityRef.current; if (identity) void fetchBranchObjects({ ref, identity }); } };
  }, [activeReviewIdentity?.originRef, reviewIndex?.error, reviewIndex?.error_code, fetchingBranchObjects]);
  // Surface callbacks aim at the location and selected file on their
  // dependency list; the helpers they call read only refs and setters, so
  // those stay captured and the identities hold between data changes.
  // The file-open pair reads the live location through nav so a selection
  // (which itself swaps the nav entry) cannot change their identities:
  // a selection flip must re-render exactly the two affected rows.
  const openReviewFile = useCallback((file: ChangedFile) => {
    setPendingReviewJump(null);
    setCanvasJump(null);
    const location = nav.current();
    if (location.kind !== "review") return;
    nav.replace({ ...location, selectedFile: file });
    void selectFile(file, location.identity);
  }, [nav]);
  const openHistoryFile = useCallback((file: ChangedFile) => {
    updatePendingHistorySelect(null);
    const location = nav.current();
    if (location.kind !== "commit-history") return;
    const selected = location.selectedCommit;
    if (!selected) return;
    nav.replace({ ...location, selectedFile: file });
    void selectFile(file, { repoPath: location.repoPath, base: selected.parents[0] ?? "empty-tree", target: commitTargetOf(selected), scope: "committed", reversed: false, originRef: location.startRef ?? undefined, connectionId: location.connectionId ?? null });
  }, [nav]);
  const ensureReviewContent = useCallback(() => {
    if (selectedFile && reviewLocation) void ensureFileContent(selectedFile, reviewLocation.identity);
  }, [selectedFile, reviewLocation]);
  const ensureHistoryContent = useCallback(() => {
    const selected = historyLocation?.selectedCommit;
    if (selectedFile && selected && historyLocation) void ensureFileContent(selectedFile, { repoPath: historyLocation.repoPath, base: selected.parents[0] ?? "empty-tree", target: commitTargetOf(selected), scope: "committed", reversed: false, connectionId: historyLocation.connectionId ?? null });
  }, [selectedFile, historyLocation]);
  const onReviewOsOpenFailure = useCallback(() => {
    const repoPath = reviewLocation?.identity.repoPath;
    if (repoPath) setOsOpenUnavailable((current) => ({ ...current, [repoPath]: true }));
  }, [reviewLocation]);
  const onHistoryOsOpenFailure = useCallback(() => {
    const repoPath = historyLocation?.repoPath;
    if (repoPath) setOsOpenUnavailable((current) => ({ ...current, [repoPath]: true }));
  }, [historyLocation]);
  const search = query.trim().toLowerCase(); const matchingResults: SearchResult[] = search ? allRepos.flatMap((repo) => `${repo.name} ${repo.path}`.toLowerCase().includes(search) ? [{ repo }] : repo.worktrees.filter((worktree) => `${worktree.branch} ${worktree.path} ${worktree.head}`.toLowerCase().includes(search)).map((worktree) => ({ repo, worktree }))) : allRepos.map((repo) => ({ repo }));
  const pinnedRepos = repos.filter((repo) => repo.pinned_at !== null).sort((left, right) => (right.pinned_at ?? 0) - (left.pinned_at ?? 0)); const recentRepos = repos.filter((repo) => repo.pinned_at === null); const sidebarRows = (repo: Repo) => {
  const connId = repo.connectionId ?? null;
  const stateKey = repoStateKey(repo.path, connId);
  const listing = surfaces[stateKey] ?? { gone: [], pinned: [] };
  const remoteRepo = resolveRepoSourceFor(repo.path, connId).kind !== "local";
  // Pinned branches ride the inventory's branch lists (local plus remote,
  // minus branches already rendered as worktree rows) so a pin on a
  // still-existing branch keeps its sidebar row; unpinned branch rows are
  // dropped by the cap.
  const checkedOut = new Set(repo.worktrees.map((worktree) => worktree.branch));
  const inventoryBranches = [...(inventories[stateKey]?.branches ?? []), ...(inventories[stateKey]?.remote_branches ?? [])].map((branch) => branch.ref_name).filter((ref) => !checkedOut.has(ref));
  const pinned = pinnedSurfaces(surfaceRows(repo.worktrees, inventoryBranches, listing.gone, listing.pinned));
  const surfaceRow = (row: SurfaceRow) => {
    const worktree = row.worktreePath ? repo.worktrees.find((item) => item.path === row.worktreePath) : undefined;
    const action = row.pinnedAt === null ? "Pin" : "Unpin";
    const main = row.gone
      ? <button className="sidebar-branch-row" type="button" aria-label={`Show commit history for gone surface ${row.label}`} onClick={() => { selectActiveRepo(repo.path, connId); void openHistoryEntry({ repoPath: repo.path, startPointLabel: row.label, startRef: row.startRef ?? undefined, connectionId: connId }); }}><GitBranch size={12} /><span>{row.label}</span>{row.kind === "worktree" && <span className="in-worktree-badge">worktree</span>}<span className="gone-badge">gone</span></button>
      : worktree
        ? <button className="sidebar-worktree-row" type="button" onClick={() => { selectActiveRepo(repo.path, connId); if (worktree) { setSelectedWorktreePath(worktree.path); void openReview({ kind: "worktree", worktree }, repo.path, { connectionId: connId }); } }}><GitBranch size={12} /><span>{row.label}</span></button>
        : <button className="sidebar-branch-row" type="button" onClick={() => { selectActiveRepo(repo.path, connId); void openReview({ kind: "ref", name: row.identityKey }, repo.path, { connectionId: connId }); }}><GitBranch size={12} /><span>{row.label}</span></button>;
    return <div className="project-row-wrap" key={`${row.kind}:${row.identityKey}`}>{main}{!remoteRepo && <button className="pin-button surface-pin" type="button" aria-label={`${action} ${row.kind} ${row.label}`} title={`${action} ${row.kind}`} onClick={() => void toggleSurfacePin(repo.path, row.kind, row.identityKey, row.pinnedAt === null)}>{row.pinnedAt === null ? <Pin size={12} /> : <PinOff size={12} />}</button>}</div>;
  };
  // Children stay capped: pinned surfaces first, then the most recently
  // committed worktrees. Unpinned branches and archived surfaces live on
  // the project overview instead of growing the sidebar without bound.
  const pinnedWorktrees = new Set(listing.pinned.filter((pin) => pin.kind === "worktree").map((pin) => worktreeKey(pin.identity_key)));
  // Children stay quiet: pinned surfaces plus the repository's current
  // checkout; every other branch and worktree lives on the project overview.
  const currentWorktree = repo.path === activeRepoPath && connId === activeRepoEffectiveConnectionId
    ? repo.worktrees.find((worktree) => worktree.path === selectedWorktreePath)
    : undefined;
  return <>{pinned.map(surfaceRow)}{currentWorktree && !pinnedWorktrees.has(worktreeKey(currentWorktree.path)) && surfaceRow({ kind: "worktree", identityKey: currentWorktree.path, label: shortToken(currentWorktree.branch), startRef: null, worktreePath: currentWorktree.path, pinnedAt: null, gone: false })}</>;
};
  const statusMessage = loadError || (loading ? "Loading repositories..." : hydrating ? "Loading worktrees..." : ""); const paletteNeedle = query.trim(); const paletteDocs = Object.entries(canvasDocs).flatMap(([stateKey, docs]) => { const { connectionId } = parseRepoStateKey(stateKey); return docs.filter((doc) => paletteNeedle && canvasDocMatches(doc, paletteNeedle)).map((doc): PaletteRow => ({ section: "docs", doc, connectionId })); }); const paletteRows: PaletteRow[] = [...matchingResults.map((result): PaletteRow => ({ section: "repos", result })), ...(portalSearch?.comments.map((match): PaletteRow => ({ section: "comments", match })) ?? []), ...(portalSearch?.requests.map((match): PaletteRow => ({ section: "requests", match })) ?? []), ...(portalSearch?.commits.map((match): PaletteRow => ({ section: "commits", match })) ?? []), ...paletteDocs]; const palettePageCount = Math.max(1, Math.ceil(paletteRows.length / SEARCH_PAGE_SIZE)); const visiblePalettePage = Math.min(searchPage, palettePageCount - 1); const visiblePaletteRows = paletteRows.slice(visiblePalettePage * SEARCH_PAGE_SIZE, (visiblePalettePage + 1) * SEARCH_PAGE_SIZE);
  // The cue's sentence names the newest entry's moment; older entries only
  // count into the stacking suffix.
  const latestArrival = arrivals[arrivals.length - 1];
  const skillPrompt = skillPromptOf(skillTargets, settings.skill_prompt_key);

  // The install prompt's one click: copy the bundled skill into every
  // target that needs it, then let the refreshed statuses retire the cue.
  // A failed copy keeps the cue up with an error note instead of letting
  // the mixed state retire it silently.
  async function installSkillCopies() {
    setSkillInstalling(true);
    setSkillInstallError(false);
    try {
      const pending = skillTargets.filter((target) => skillPrompt.mode === "install" || target.status === "differs");
      const landed = await Promise.all(pending.map((target) => installSkillTargetAt(target.path).then(() => true, () => false)));
      setSkillInstallError(landed.some((ok) => !ok));
    } finally {
      setSkillInstalling(false);
    }
  }

  // The one shared install action: the cue's bulk click and the Settings
  // row's per-folder button both land here, so the two surfaces can never
  // disagree about on-disk state.
  async function installSkillTargetAt(path: string) {
    const updated = await installSkillTarget(path);
    setSkillTargets((current) => current.map((target) => (target.path === updated.path ? updated : target)));
    return updated;
  }

  async function dismissSkillCue() {
    setSkillInstallError(false);
    try {
      await setSkillPrompt(skillPrompt.key);
      if (!mountedRef.current) return;
      confirmedSettingsRef.current = { ...confirmedSettingsRef.current, skill_prompt_key: skillPrompt.key };
      settingsRef.current = { ...settingsRef.current, skill_prompt_key: skillPrompt.key };
      setSettings((current) => ({ ...current, skill_prompt_key: skillPrompt.key }));
    } catch { /* the cue stays; a failed dismissal retries on the next load */ }
  }
  const statusByPath: Record<string, number | null> = {};
  for (const status of worktreeStatuses[activeRepoKey] ?? []) statusByPath[status.path] = status.changes;
  const activeInventory = inventories[activeRepoKey] ?? null;
  // The active project's remote health: badges render from this payload
  // state; "live" stays quiet beyond the remote marker itself.
  const activeRemoteHealth = activeRepoEffectiveConnectionId === null ? (remoteHealth[activeRepoPath] ?? null) : null;
  const activeRepoRemote = activeRepo ? resolveRepoSourceFor(activeRepo.path, activeRepoEffectiveConnectionId).kind !== "local" : false;
  const branchByRef = new Map<string, BranchSummary>((activeInventory?.branches ?? []).map((branch) => [branch.ref_name, branch]));
  // The overview's filter row scopes one tab at a time: worktrees, local
  // branches, remote branches, or archived surfaces, all client-side over
  // the already-bounded inventory passes. Tab counts carry the inventory
  // sizes; per-row chips carry each worktree's status, so no summary cards.
  const overviewNeedle = overviewQuery.trim().toLowerCase();
  const matchesOverview = (haystack: string) => haystack.toLowerCase().includes(overviewNeedle);
  const filteredWorktrees = activeRepo?.worktrees.filter((worktree) => !overviewNeedle || matchesOverview(`${shortToken(worktree.branch)} ${worktree.branch} ${worktree.path}`)) ?? [];
  const worktreeBranchRefs = new Set(activeRepo?.worktrees.map((worktree) => worktree.branch) ?? []);
  const sortedLocalBranches = [...(activeInventory?.branches ?? [])].sort((left, right) => right.commit_date - left.commit_date);
  const filteredBranches = overviewNeedle ? sortedLocalBranches.filter((branch) => matchesOverview(`${shortToken(branch.ref_name)} ${branch.subject} ${branch.author}`)) : sortedLocalBranches;
  const sortedRemoteBranches = [...(activeInventory?.remote_branches ?? [])].sort((left, right) => right.commit_date - left.commit_date);
  const filteredRemoteBranches = overviewNeedle ? sortedRemoteBranches.filter((branch) => matchesOverview(`${shortToken(branch.ref_name)} ${branch.subject} ${branch.author}`)) : sortedRemoteBranches;
  const unpinnedGone = (surfaces[activeRepoKey]?.gone ?? []).filter((surface) => surface.pinned_at === null);
  const filteredGone = filterGoneSurfaces(unpinnedGone, overviewQuery);
  const activeTab = OVERVIEW_TABS.find((tab) => tab.id === overviewTab) ?? OVERVIEW_TABS[0];
  // Tab counts stay unfiltered so they keep meaning the inventory's size
  // while the input scopes the rows.
  const overviewTabCount = (tab: OverviewTab) => tab === "worktrees" ? String(activeRepo?.worktrees.length ?? 0) : tab === "branches" ? (activeInventory ? String(sortedLocalBranches.length) : "…") : tab === "remote" ? (activeInventory ? String(sortedRemoteBranches.length) : "…") : String(unpinnedGone.length);
  const overviewTotal = overviewTab === "worktrees" ? filteredWorktrees.length : overviewTab === "branches" ? filteredBranches.length : overviewTab === "remote" ? filteredRemoteBranches.length : filteredGone.length;
  const overviewPageCount = Math.max(1, Math.ceil(overviewTotal / activeTab.pageSize));
  const visibleOverviewPage = Math.min(overviewPage, overviewPageCount - 1);
  const overviewSlice = <T,>(items: T[]) => items.slice(visibleOverviewPage * activeTab.pageSize, (visibleOverviewPage + 1) * activeTab.pageSize);
  const inventoryUnavailable = inventories[activeRepoKey] === null;
  const goneListing = surfaces[activeRepoKey] ?? { gone: [], pinned: [] };
  const branchPinIndex = surfacePinIndex(goneListing.pinned);
  // Branch rows reuse the worktree row grid; the chip reviews the branch's
  // committed divergence the same way the worktree table's sync chip does.
  const syncChip = (syncBase: string | null, ahead: number, behind: number, onOpen: (base: string) => void) => syncBase && (ahead > 0 || behind > 0) ? <button className="status-chip sync" type="button" title={`Review committed changes vs ${shortToken(syncBase)}`} onClick={(event) => { event.stopPropagation(); onOpen(syncBase); }}>{ahead > 0 ? `↑${ahead}` : ""}{ahead > 0 && behind > 0 ? " " : ""}{behind > 0 ? `↓${behind}` : ""}</button> : null;
  // The default branch contains itself, and its remote-tracking twin reads
  // as merged whenever local main is current; both chips would be pure
  // noise, and the main badge already marks the default row. The inventory
  // clears the flag on those rows itself; the check stays because the
  // webview also reads inventories from servers that may run an older build.
  const mergedChip = (merged: boolean, refName: string | undefined) => {
    if (!merged || isDefaultRow(refName ?? "", activeInventory?.default_branch)) return null;
    const defaultName = shortToken(activeInventory?.default_branch ?? "");
    return <span className="status-chip merged" title={`Every commit is already in ${defaultName}`}>Merged</span>;
  };
  const inventoryBranchRow = (branch: BranchSummary) => {
    const pinned = branchPinIndex.get(`branch:${branch.ref_name}`) !== undefined;
    const checkedOut = worktreeBranchRefs.has(branch.ref_name);
    const syncBase = branch.upstream ?? activeInventory?.default_branch ?? null;
    const ahead = branch.ahead ?? 0;
    const behind = branch.behind ?? 0;
    const openBranchReview = () => void openReview({ kind: "ref", name: branch.ref_name }, activeRepoPath, { connectionId: activeRepoEffectiveConnectionId });
    return <div className="project-row-wrap" key={branch.ref_name}><div className="worktree-row" role="button" tabIndex={0} title={branch.ref_name} onClick={openBranchReview} onKeyDown={(event) => { if (event.target !== event.currentTarget) return; if (event.key === "Enter" || event.key === " ") { event.preventDefault(); openBranchReview(); } }}><div className="worktree-cell"><div className="branch-title"><GitBranch size={14} /><strong>{shortToken(branch.ref_name)}</strong>{isMainBranchRow(branch.ref_name, activeInventory?.default_branch) && <span className="main-badge">main</span>}{checkedOut && <span className="in-worktree-badge">worktree</span>}</div><div className="worktree-path"><span className="path-text">{branch.ref_name}</span></div></div><div className="status-cell">{mergedChip(branch.merged, branch.ref_name)}{syncChip(syncBase, ahead, behind, (base) => openReview({ kind: "ref", name: branch.ref_name }, activeRepoPath, { base, scope: "committed", reversed: false, connectionId: activeRepoEffectiveConnectionId }))}</div><div className="last-commit-cell"><span className="row-commit-subject">{branch.subject}</span><span className="row-commit-age">{branch.author} · {relativeTime(branch.commit_date)}</span></div></div>{!activeRepoRemote && <button className="pin-button surface-pin" type="button" aria-label={`${pinned ? "Unpin" : "Pin"} branch ${shortToken(branch.ref_name)}`} title={`${pinned ? "Unpin" : "Pin"} branch`} onClick={(event) => { event.stopPropagation(); void toggleSurfacePin(activeRepoPath, "branch", branch.ref_name, !pinned); }}>{pinned ? <PinOff size={12} /> : <Pin size={12} />}</button>}</div>;
  };
  const archivedRow = (surface: GoneSurface) => {
    const label = goneSurfaceLabel(surface);
    const openArchivedHistory = () => void openHistoryEntry({ repoPath: activeRepoPath, startPointLabel: label, startRef: surface.head_sha, connectionId: activeRepoEffectiveConnectionId });
    return <div className="project-row-wrap" key={`gone:${surface.kind}:${surface.identity_key}`}><div className="worktree-row" role="button" tabIndex={0} title={surface.identity_key} onClick={openArchivedHistory} onKeyDown={(event) => { if (event.target !== event.currentTarget) return; if (event.key === "Enter" || event.key === " ") { event.preventDefault(); openArchivedHistory(); } }}><div className="worktree-cell"><div className="branch-title"><GitBranch size={14} /><strong>{label}</strong>{surface.kind === "worktree" && <span className="in-worktree-badge">worktree</span>}<span className="gone-badge">gone</span></div><div className="worktree-path"><span className="path-text">{surface.detail}</span></div></div><div className="status-cell" /><div className="last-commit-cell"><span className="row-commit-age">{surface.head_sha && <span className="commit-hash"><code title={surface.head_sha}>{shortToken(surface.head_sha)}</code><CopyButton ghost value={surface.head_sha} label={`Copy commit hash ${shortToken(surface.head_sha)}`} /></span>}{surface.last_seen_at ? ` · last seen ${relativeTime(surface.last_seen_at)}` : ""}</span></div></div>{!activeRepoRemote && <button className="pin-button surface-pin" type="button" aria-label={`Pin ${surface.kind} ${label}`} title={`Pin ${surface.kind}`} onClick={(event) => { event.stopPropagation(); void toggleSurfacePin(activeRepoPath, surface.kind, surface.identity_key, true); }}><Pin size={12} /></button>}</div>;
  };
  const activeCommitSha = historyLocation?.selectedCommit?.sha ?? (reviewTarget !== null && reviewTarget.kind === "commit" ? reviewTarget.sha : null);
  // The row-level "use as base" button only means something when a review
  // can receive the base: an open review, or a history quick-look with a
  // selected commit to escalate.
  const canPickCommitBase = reviewLocation !== null || (historyLocation?.selectedCommit ?? null) !== null;
  // The bar is a permanent sidebar fixture: visible whenever a loaded
  // history matches the active ref, held across commit reviews so picking
  // commits keeps the ref's list anchored.
  const showCommitsBar = history !== null && (historyAnchor !== null ? historyAnchorKey === historyKeyOf(history) : activeCommitSha !== null && reviewLocation !== null && history.repoPath === reviewLocation.identity.repoPath && (history.connectionId ?? null) === (reviewLocation.identity.connectionId ?? null));
  // The queue's tab badge counts every queued row across categories.
  const attentionCount = attentionRows(attention).length;
  const portalAttention = portalLocation?.connectionId != null && attention
    ? { repos: attention.repos.filter((group) => (group.connection_id ?? null) === portalLocation.connectionId) }
    : attention;
  const portalAttentionCount = attentionRows(portalAttention).length;
  // The portal tab strip's counts: each tab's payload total, null until
  // that payload's first load for the active scope lands.
  const portalScopeKey = portalLocation?.connectionId != null ? `server:${portalLocation.connectionId}` : "all";
  const threadScopeKey = threadLocation?.connectionId != null ? `server:${threadLocation.connectionId}` : "local";
  const scopedPortalReviews = portalReviews && portalReviews.scopeKey === portalScopeKey ? portalReviews : null;
  const scopedPortalThreads = portalThreads && portalThreads.scopeKey === (portalLocation ? portalScopeKey : threadScopeKey) ? portalThreads : null;
  const scopedPortalActivity = portalActivity && portalActivity.scopeKey === portalScopeKey ? portalActivity : null;
  const portalThreadsCount = scopedPortalThreads ? scopedPortalThreads.groups.reduce((total, group) => total + group.threads.length, 0) : null;
  const portalReviewsCount = scopedPortalReviews?.rows.length ?? null;
  const portalActivityCount = scopedPortalActivity?.events.length ?? null;
  // The top bar addresses non-review surfaces; review and history keep
  // their own headers with the history controls.
  const topBarLabel = portalLocation ? `pulse/${portalLocation.tab}` : threadLocation ? "pulse/thread" : location.kind === "inbox" ? activeRepo ? `projects/${activeRepo.name}` : "projects" : settingsLocation ? "settings" : null;
  const threadServerLabel = threadLocation?.connectionId != null
    ? serverQueryValue(connections.find((candidate) => candidate.id === threadLocation.connectionId), connections)
    : null;
  const reviewDeepLinkUrl = (() => {
    if (!reviewLocation) return undefined;
    const connId = reviewLocation.identity.connectionId ?? null;
    const server = connId !== null ? serverLabelForRepo(reviewLocation.identity.repoPath, connId) : null;
    if (connId !== null && server === null) return undefined;
    let worktreePath: string | null = null;
    if (reviewLocation.identity.target.kind === "worktree") {
      const targetPath = reviewLocation.identity.target.worktree.path;
      if (connId !== null) {
        // Server review links address the repo path and reopen worktrees[0];
        // omit Copy link on linked server worktrees rather than targeting the wrong worktree.
        const primaryWorktree = reviewRepo?.worktrees[0];
        const isPrimary = primaryWorktree
          ? worktreeKey(targetPath) === worktreeKey(primaryWorktree.path)
          : worktreeKey(targetPath) === worktreeKey(reviewLocation.identity.repoPath);
        if (!isPrimary) return undefined;
      } else {
        worktreePath = qualifyRemoteWorktreePath(reviewLocation.identity.repoPath, targetPath);
      }
    }
    return buildReviewDeepLink({
      repoPath: reviewLocation.identity.repoPath,
      worktreePath,
      base: displayBase || reviewLocation.identity.base || null,
      targetRef: reviewLocation.identity.target.kind === "ref" ? reviewLocation.identity.target.name : null,
      commit: reviewLocation.identity.target.kind === "commit" ? reviewLocation.identity.target.sha : null,
      scope: reviewLocation.identity.scope,
      reversed: reviewLocation.identity.reversed,
      file: selectedFile?.path ?? null,
      server,
    });
  })();

  return <DeepLinkProvider value={onMarkdownDeepLink}><div className={`app-shell ${drawerOpen ? "nav-drawer" : collapsed ? "nav-collapsed" : ""}`} aria-busy={loading || opening || hydrating}>
{drawerOpen && <button className="nav-scrim" aria-label="Close projects" onClick={toggleNavigator} />}
<aside className="sidebar">
<div className="brand-row">
<BrandMark />
<span className="brand-name">WorktreeView</span>
<button className="icon-button nav-toggle" type="button" title="Toggle project navigator (Ctrl B)" aria-label="Toggle project navigator" onClick={toggleNavigator}><ChevronsLeft size={16} /></button>
</div>
<button className="open-repository-button" type="button" aria-label="Open repository" title={collapsed ? undefined : "Open repository"} data-tip="Open repository..." onClick={() => void openRepository()} disabled={opening}>
<FolderGit2 size={14} />
<span>Open repository...</span>
</button>
<button className="open-repository-button" type="button" aria-label="Add remote project" title={collapsed ? undefined : "Add remote project"} data-tip="Add remote project..." onClick={() => { setAddRemoteError(""); setAddRemoteOpen(true); }}>
<Server size={14} />
<span>Add remote project...</span>
</button>
<div className="nav-tabs" aria-label="Workspace views">
<button className={`nav-tab ${portalLocation ? "" : "active"}`} type="button" aria-label="Projects" aria-current={portalLocation ? undefined : "page"} data-tip="Projects" onClick={goInbox}>
<FolderGit2 size={15} />
<span>Projects</span>
</button>
<button className={`nav-tab ${portalLocation ? "active" : ""}`} type="button" aria-label={`Pulse, ${attentionCount} ${attentionCount === 1 ? "item" : "items"}`} aria-current={portalLocation ? "page" : undefined} onClick={() => openPortal({ kind: "portal", tab: "inbox", filters: DEFAULT_PORTAL_FILTERS })}>
<Inbox size={15} />
<span>Pulse</span>{attentionCount > 0 && <span className="nav-tab-count" aria-hidden="true">{attentionCount > 99 ? "99+" : attentionCount}</span>}</button>
</div>
<button className="search-trigger" type="button" aria-label="Find repositories and worktrees" data-tip="Find repositories and worktrees (Ctrl K)" onClick={(event) => openPalette(event.currentTarget)}>
<Search size={14} />
<span>Find projects and worktrees</span>
<kbd>Ctrl K</kbd>
</button>
<nav className="project-list" aria-label="Repositories">
<div className="nav-section-label">Pinned <span>{pinnedRepos.length}</span></div>{pinnedRepos.length === 0 && <div className="sidebar-empty">No pinned repositories</div>}{pinnedRepos.map((repo) => <RepoNavGroup key={repo.path} repo={repo} active={repo.path === activeRepoPath && activeRepoEffectiveConnectionId === null} expanded={Boolean(expandedRepos[repo.path])} collapsed={collapsed} onOpen={() => activateRepo(repo)} onToggle={() => void toggleRepo(repo)} onPin={() => void togglePin(repo)} rows={sidebarRows(repo)} health={remoteHealth[repo.path] ?? null} />)}<div className="nav-section-label">Recent <span>{recentRepos.length}</span></div>{recentRepos.length === 0 && <div className="sidebar-empty">No recent repositories</div>}{recentRepos.map((repo) => <RepoNavGroup key={repo.path} repo={repo} active={repo.path === activeRepoPath && activeRepoEffectiveConnectionId === null} expanded={Boolean(expandedRepos[repo.path])} collapsed={collapsed} onOpen={() => activateRepo(repo)} onToggle={() => void toggleRepo(repo)} onPin={() => void togglePin(repo)} rows={sidebarRows(repo)} health={remoteHealth[repo.path] ?? null} />)}{connections.length > 0 && <div className="nav-section-label">Servers <span>{connections.length}</span></div>}{connections.map((connection) => {
  const groupKey = `connection-${connection.id}`;
  const groupExpanded = Boolean(expandedRepos[groupKey]);
  return <div className="project-group" key={groupKey}>
    <div className="project-row-wrap">
      <button className="project-row" type="button" aria-expanded={groupExpanded} title={collapsed ? undefined : connection.url} data-tip={connectionLabel(connection)} onClick={() => setExpandedRepos((current) => ({ ...current, [groupKey]: !groupExpanded }))}>
        {groupExpanded ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
        <span className="project-avatar">{connectionLabel(connection).slice(0, 2)}</span>
        <span className="project-copy"><strong>{connectionLabel(connection)}</strong></span>
      </button>
      <button className="pin-button" type="button" aria-label="Add project from this server" title="Add project by path" onClick={() => { setAddingFor(addingFor === connection.id ? null : connection.id); setAddPath(""); }}><Plus size={12} /></button>
    </div>
    {groupExpanded && <div className="sidebar-children">
      {connection.projects.map((project) => {
        const repo = findRepo(allRepos, project.repo_path, connection.id);
        if (!repo) return null;
        const stateKey = repoStateKey(repo.path, connection.id);
        const expanded = Boolean(expandedRepos[stateKey]);
        const isActive = repo.path === activeRepoPath && activeRepoEffectiveConnectionId === connection.id;
        return <div className="project-group" key={stateKey}>
          <div className="project-row-wrap">
            <ProjectDisclosure name={repo.name} expanded={expanded} onToggle={() => void toggleRepo(repo)} />
            <button className={`project-row ${isActive ? "active" : ""}`} type="button" title={collapsed ? undefined : repo.path} data-tip={repo.name} aria-current={isActive ? "true" : undefined} onClick={() => activateRepo(repo)}>
              <ProjectAvatar name={repo.name} />
              <span className="project-copy"><strong>{repo.name}</strong></span>
            </button>
            <button className="pin-button" type="button" aria-label={project.pinned ? "Unpin project" : "Pin project"} title={project.pinned ? "Unpin project" : "Pin project"} onClick={() => void togglePin(repo)}>{project.pinned ? <PinOff size={12} /> : <Pin size={12} />}</button>
            <button className="pin-button" type="button" aria-label="Remove project from this app" title="Remove from this app (the server keeps the project)" onClick={() => setRemoveTarget(repo)}><Trash2 size={12} /></button>
          </div>
          {expanded && <div className="sidebar-children">{sidebarRows(repo)}</div>}
        </div>;
      })}
      {connection.projects.length === 0 && <div className="sidebar-empty">No projects from this server yet</div>}
      {addingFor === connection.id && <div className="sidebar-add-row">
        <input autoFocus type="text" aria-label={`Project path on ${connectionLabel(connection)}`} placeholder="/path/on/server" value={addPath} onChange={(event) => setAddPath(event.currentTarget.value)} onKeyDown={(event) => { if (event.key === "Enter") void addProjectTo(connection); else if (event.key === "Escape") { setAddingFor(null); setAddPath(""); } }} />
        <button type="button" disabled={addingProject || !addPath.trim()} onClick={() => void addProjectTo(connection)}>{addingProject ? "Adding..." : "Add"}</button>
      </div>}
    </div>}
  </div>;
})}</nav>{showCommitsBar && history && <section className="commits-bar" aria-label="Commit history">
<div className="commits-bar-heading">
<strong title={history.startPointLabel}><GitBranch size={13} /><BranchName name={history.startPointLabel} /></strong>
<span className="commits-bar-actions">
<button className={`icon-button ${fetchingRepos[repoStateKey(history.repoPath, history.connectionId)] ? "spinning" : ""}`} type="button" aria-label="Fetch remote updates" title="Fetch from remotes, then reload history" disabled={Boolean(fetchingRepos[repoStateKey(history.repoPath, history.connectionId)])} onClick={() => { if (history) void refreshCommits({ repoPath: history.repoPath, startPointLabel: history.startPointLabel, worktreePath: history.worktreePath ?? undefined, startRef: history.startRef ?? undefined, connectionId: history.connectionId ?? null }); }}>
{fetchingRepos[repoStateKey(history.repoPath, history.connectionId)] ? <LoaderCircle size={12} /> : <Download size={12} />}
</button>
</span>
</div>{history.error ? <div className="sidebar-empty" role="status">{history.error}</div> : history.commits.length === 0 ? <div className="sidebar-empty">{history.loading ? "Loading commits..." : "No commits"}</div> : <>
<div className="commit-list">{history.commits.map((commit) => { const openCommit = () => { updatePendingHistorySelect(null); if (historyLocation) selectHistoryCommit(commit); else void openReview(commitTargetOf(commit), history.repoPath, { base: commit.parents[0] ?? "empty-tree", connectionId: history.connectionId ?? null }, history.startRef); }; return <div key={commit.sha} role="button" tabIndex={0} className={`commit-row ${activeCommitSha === commit.sha ? "selected" : ""}`} onClick={openCommit} onKeyDown={(event) => { if (event.target !== event.currentTarget) return; if (event.key === "Enter" || event.key === " ") { event.preventDefault(); openCommit(); } }}>
<span className="commit-subject" title={commit.subject}>{commit.subject}</span>
<span className="commit-meta">
<code title={commit.sha}>{shortToken(commit.sha)}</code>
<CopyButton ghost value={commit.sha} label={`Copy commit hash ${shortToken(commit.sha)}`} />{canPickCommitBase && <button className="ghost-action" type="button" aria-label={`Use ${shortToken(commit.sha)} as review base`} title="Use as review base: review everything after this commit" onClick={(event) => { event.stopPropagation(); pickCommitBase(commit); }}>
<CornerUpLeft size={12} />
</button>}{commit.refs.length === 0 ? <>
<span title={commit.author}>{authorInitials(commit.author)}</span>
<span>{compactAge(commit.date)}</span>
</> : commit.refs.slice(0, 2).map((ref) => <span key={ref} className="commit-ref" title={ref}>{shortToken(ref)}</span>)}</span>
</div>; })}</div>{history.hasMore && <button type="button" className="commits-load-more" disabled={history.loading} onClick={() => void loadMoreHistory()}>{history.loading ? "Loading..." : "Load more"}</button>}</>}</section>}<div className="sidebar-footer">
<button className="icon-button footer-button" type="button" aria-label="Open settings" title={collapsed ? undefined : "Settings"} data-tip="Settings" onClick={openSettings}>
<SettingsIcon size={15} />
</button>
<span className="footer-note">
<HardDrive size={13} />read-only / local</span>
</div>
</aside>
<section className="workspace">
<div className="live-error" role="status" aria-live="polite">{statusMessage}</div>{operationError && <div className="operation-error" role="status"><span className="operation-error-message">{operationError}</span><button className="error-dismiss" type="button" aria-label="Dismiss error" title="Dismiss" onClick={() => setOperationError("")}><X size={12} /></button></div>}{pendingDeepLinkConfirm && <div className="deep-link-banner" role="region" aria-label="Deep link repository confirmation"><div className="deep-link-banner-copy"><strong>Open unregistered repository?</strong><span>This link targets {pendingDeepLinkConfirm.targetSummary}: <code>{pendingDeepLinkConfirm.path}</code></span></div><div className="deep-link-banner-actions"><button className="primary-button" type="button" disabled={pendingDeepLinkConfirm.busy} onClick={() => void confirmDeepLinkRepo()}>{pendingDeepLinkConfirm.busy ? "Adding..." : "Add repository & open"}</button><button className="secondary-button" type="button" disabled={pendingDeepLinkConfirm.busy} onClick={() => updatePendingDeepLinkConfirm(null)}>Cancel</button></div></div>}{pendingDeepLinkFetch && <div className="deep-link-banner" role="region" aria-label="Deep link fetch recovery"><div className="deep-link-banner-copy"><strong>Ref not found locally</strong><span>Could not resolve <code>{pendingDeepLinkFetch.missingRef}</code> for {pendingDeepLinkFetch.targetSummary}. Fetch from remotes to retry.</span></div><div className="deep-link-banner-actions"><button className="primary-button" type="button" disabled={pendingDeepLinkFetch.busy} onClick={() => void retryDeepLinkAfterFetch()}>{pendingDeepLinkFetch.busy ? "Fetching..." : "Fetch remotes & retry"}</button><button className="secondary-button" type="button" disabled={pendingDeepLinkFetch.busy} onClick={() => updatePendingDeepLinkFetch(null)}>Dismiss</button></div></div>}{topBarLabel && <TopBar label={topBarLabel} canBack={nav.canBack()} canForward={nav.canForward()} onBack={() => navigate(-1)} onForward={() => navigate(1)} onSearch={openPalette} />}<main className="content">{portalLocation ?
      <div className="portal-view">
        <header className="portal-head">
          <h1>Pulse</h1>
          <p className="portal-sub">Everything moving across your projects: what needs you, what is being said, what was decided, what happened.</p>
        </header>
        <div className="overview-tabs portal-tabs" role="tablist" aria-label="Pulse tabs">
          <button role="tab" type="button" aria-selected={portalLocation.tab === "inbox"} className={`overview-tab ${portalLocation.tab === "inbox" ? "active" : ""}`} onClick={() => openPortal({ ...portalLocation, tab: "inbox" })}><Inbox size={14} /><span>Inbox</span><span className="tab-count">{portalAttentionCount}</span></button>
          <button role="tab" type="button" aria-selected={portalLocation.tab === "threads"} className={`overview-tab ${portalLocation.tab === "threads" ? "active" : ""}`} onClick={() => openPortal({ ...portalLocation, tab: "threads" })}><MessageSquare size={14} /><span>Threads</span>{portalThreadsCount !== null && <span className="tab-count">{portalThreadsCount}</span>}</button>
          <button role="tab" type="button" aria-selected={portalLocation.tab === "reviews"} className={`overview-tab ${portalLocation.tab === "reviews" ? "active" : ""}`} onClick={() => openPortal({ ...portalLocation, tab: "reviews" })}><FileCheck size={14} /><span>Reviews</span>{portalReviewsCount !== null && <span className="tab-count">{portalReviewsCount}</span>}</button>
          <button role="tab" type="button" aria-selected={portalLocation.tab === "activity"} className={`overview-tab ${portalLocation.tab === "activity" ? "active" : ""}`} onClick={() => openPortal({ ...portalLocation, tab: "activity" })}><Clock size={14} /><span>Activity</span>{portalActivityCount !== null && <span className="tab-count">{portalActivityCount}</span>}</button>
        </div>
        {portalLocation.tab === "reviews" ?
      <PortalReviewsTab payload={scopedPortalReviews} repoNames={repoNames} reviewsState={portalLocation.filters.reviewsState} reviewsProject={portalLocation.filters.reviewsProject} reviewsSearch={portalLocation.filters.reviewsSearch} onState={(state: ReviewsStateFilter) => openPortal({ ...portalLocation, filters: { ...portalLocation.filters, reviewsState: state } })} onProject={(project) => openPortal({ ...portalLocation, filters: { ...portalLocation.filters, reviewsProject: project } })} onSearch={(search) => nav.replace({ ...portalLocation, filters: { ...portalLocation.filters, reviewsSearch: search } })} onOpenRow={openReviewIdentity} />
      : portalLocation.tab === "threads" ? <PortalThreadsTab payload={scopedPortalThreads} repoNames={repoNames} threadsState={portalLocation.filters.threadsState} threadsVoice={portalLocation.filters.threadsVoice} threadsProject={portalLocation.filters.threadsProject} threadsText={portalLocation.filters.threadsText} onState={(state: ThreadsStateFilter) => openPortal({ ...portalLocation, filters: { ...portalLocation.filters, threadsState: state } })} onVoice={(voice: ThreadsVoiceFilter) => openPortal({ ...portalLocation, filters: { ...portalLocation.filters, threadsVoice: voice } })} onProject={(project) => openPortal({ ...portalLocation, filters: { ...portalLocation.filters, threadsProject: project } })} onText={(text) => nav.replace({ ...portalLocation, filters: { ...portalLocation.filters, threadsText: text } })} onOpenThread={(thread) => openThreadInReview(threadIdentityRef(thread), thread.root_comment_id)} />
      : portalLocation.tab === "activity" ? <PortalActivityTab payload={scopedPortalActivity} repoNames={repoNames} activityProject={portalLocation.filters.activityProject} onProject={(project) => openPortal({ ...portalLocation, filters: { ...portalLocation.filters, activityProject: project } })} onMarkSeen={portalLocation.connectionId == null ? () => void markActivitySeen() : undefined} marking={markingSeen} />
      : <AttentionQueueView queue={portalAttention} endpointEnabled={settings.mcp_enabled} tab={portalLocation.filters.category} onTab={(category) => openPortal({ ...portalLocation, filters: { ...portalLocation.filters, category } })} onOpenRow={openAttentionRow} />}
      </div>
      : threadLocation ?
      <PortalThreadDetail payload={portalThread} groups={scopedPortalThreads?.groups ?? []} repoNames={repoNames} onOpenThread={openPortalThread} onOpenReview={(row, commentId) => openThreadInReview({ ...row, connection_id: row.connection_id ?? threadLocation.connectionId ?? null }, commentId)} onChanged={() => setThreadsNonce((nonce) => nonce + 1)} source={threadLocation ? sourceForConnection(threadLocation.connectionId, connections) : undefined} serverLabel={threadServerLabel} />
      : reviewLocation ?
      goneReview && !comments.key ?
      <Empty icon={<CircleDot size={24} />} title="Content no longer available" detail="This surface's content is no longer available in the repository." /> : <ReviewView repoPath={reviewLocation.identity.repoPath} repoName={reviewRepo?.name ?? reviewLocation.identity.repoPath} liveWorktree={reviewRepo?.worktrees.find((worktree) => worktree.path === selectedWorktreePath)} worktrees={reviewRepo?.worktrees} resolveSource={sourceResolverFor(reviewLocation.identity.connectionId)} readOnly={reviewRemote} target={reviewLocation.identity.target} refs={refs} base={displayBase} scope={scope} reversed={reversed} index={reviewIndex} loading={reviewLoading} selectedFile={selectedFile} patch={patch} patchError={patchError} patchLoading={patchLoading} fileView={settings.changed_files_view} diffPrefs={diffPrefs} diffToggles={diffToggles} comments={comments} content={fileContent} contentLoading={fileContentLoading} contentError={fileContentError} imageSrc={fileImageSrc} imageError={fileImageError} imageLoading={fileImageLoading} onEnsureContent={ensureReviewContent} canBack={nav.canBack()} canForward={nav.canForward()} onHistoryBack={() => navigate(-1)} onHistoryForward={() => navigate(1)} onBack={handleReviewBack} onTargetChange={(target) => { void openReview(target, reviewLocation.identity.repoPath, { connectionId: reviewLocation.identity.connectionId ?? null }); }} onBaseChange={(value) => changeReviewSetting(value)} onPreset={applyReviewPreset} onReverse={() => changeReviewSetting(base, scope, !reversed)} onFileView={changeFileView} panes={{ files: settings.files_pane_visible, comments: settings.comments_pane_visible }} onPaneVisibility={changePaneVisibility}focusedCommentId={reviewLocation.focusedCommentId}reviewRefreshTick={reviewRefreshTick}requestRefreshTick={requestRefreshTick}paneWidth={paneWidth}onPaneWidthCommit={commitPaneWidth}onPaneReset={resetPaneWidth}filesWidth={filesWidth}onFilesWidthCommit={commitFilesWidth}onFilesReset={resetFilesWidth}paneTab={paneTab}onPaneTab={setPaneTab}readingPaneScale={settings.reading_pane_scale}onReadingPaneScale={changeReadingPaneScale}canvas={reviewCanvasContext}externalJump={reviewCanvasJump}deepLinkUrl={reviewDeepLinkUrl}onFile={openReviewFile} branchAction={branchFetchAction} osOpenRepoKey={!reviewRemote && remoteHealth[reviewLocation.identity.repoPath] ? reviewLocation.identity.repoPath : null} osOpenBlocked={Boolean(osOpenUnavailable[reviewLocation.identity.repoPath])} onOsOpenFailure={onReviewOsOpenFailure} />
      : historyLocation ?
      <HistoryView readOnly={historyRemote} resolveSource={sourceResolverFor(historyLocation.connectionId)} history={history ?? { repoPath: historyLocation.repoPath, startPointLabel: historyLocation.startPointLabel, worktreePath: historyLocation.worktreePath ?? undefined, startRef: historyLocation.startRef ?? undefined, connectionId: historyLocation.connectionId ?? null, commits: [], hasMore: false, loading: true, error: "" }} historyRefs={historyRefs} index={reviewIndex} loading={reviewLoading} selectedCommit={historyLocation.selectedCommit} selectedFile={selectedFile} patch={patch} patchError={patchError} patchLoading={patchLoading} fileView={settings.changed_files_view} diffPrefs={diffPrefs} diffToggles={diffToggles} comments={comments} content={fileContent} contentLoading={fileContentLoading} contentError={fileContentError} imageSrc={fileImageSrc} imageError={fileImageError} imageLoading={fileImageLoading} onEnsureContent={ensureHistoryContent} onBack={goInbox} onBasePick={(value) => { const selected = historyLocation.selectedCommit; if (selected) void openReview(commitTargetOf(selected), historyLocation.repoPath, { base: value, connectionId: historyLocation.connectionId ?? null }, historyLocation.startRef ?? undefined); }} onFileView={changeFileView} panes={{ files: settings.files_pane_visible, comments: settings.comments_pane_visible }} onPaneVisibility={changePaneVisibility}paneWidth={paneWidth}onPaneWidthCommit={commitPaneWidth}onPaneReset={resetPaneWidth}filesWidth={filesWidth}onFilesWidthCommit={commitFilesWidth}onFilesReset={resetFilesWidth}paneTab={paneTab}onPaneTab={setPaneTab}readingPaneScale={settings.reading_pane_scale}onReadingPaneScale={changeReadingPaneScale}canvas={historyCanvasContext}externalJump={reviewCanvasJump}onFile={openHistoryFile} branchAction={branchFetchAction} osOpenRepoKey={!historyRemote && remoteHealth[historyLocation.repoPath] ? historyLocation.repoPath : null} osOpenBlocked={Boolean(osOpenUnavailable[historyLocation.repoPath])} onOsOpenFailure={onHistoryOsOpenFailure} />
      : <section className="inbox-pane" aria-labelledby="inbox-heading" aria-busy={loading || activeRepoHydrating}>
<div className="section-heading">
<div className="project-heading">
<h1 id="inbox-heading">{activeRepo?.name ?? "Worktrees"}{activeRemoteHealth && <> <span className="remote-badge" title={`Remote project ${activeRepoPath}`}>remote</span>{activeRemoteHealth.state !== "live" && <span className={`remote-state-badge ${activeRemoteHealth.state}`} title={activeRemoteHealth.message ?? undefined}>{activeRemoteHealth.state}</span>}</>}</h1>{activeRepo && !activeRepoHydrating && <div className="project-meta">
<span className="meta-chip" title={activeRepo.path}>
<span className="meta-chip-label">{activeRepo.path}</span>
<CopyButton value={activeRepo.path} label="Copy project path" />
</span>{activeInventory?.origin_url && <span className="meta-chip" title={activeInventory.origin_url}>
<span className="meta-chip-label">{originSlug(activeInventory.origin_url)}</span>
<CopyButton value={activeInventory.origin_url} label="Copy clone URL" />
</span>}{activeInventory && !activeRepoRemote && (activeInventory.branches.length > 0 || activeInventory.remote_branches.length > 0) ? <BaseBranchSelect key={activeRepo.path} branches={[...activeInventory.branches, ...activeInventory.remote_branches].map((branch) => branch.ref_name)} value={activeInventory.default_branch} onChange={(branch) => changeBaseBranch(activeRepo.path, branch)} /> : activeInventory?.default_branch && <span className="meta-chip" title="Default branch">
<span className="meta-chip-label">default {shortToken(activeInventory.default_branch)}</span>
<CopyButton value={shortToken(activeInventory.default_branch)} label="Copy branch name" />
</span>}</div>}</div>{activeRepo && <div className="heading-actions" ref={menuAnchorRef}>
<span className="sync-cluster"><UpdatedStamp at={refreshedAt[activeRepoKey]} /><button className={`icon-button ${fetchingRepos[activeRepoKey] ? "spinning" : ""}`} type="button" aria-label="Fetch remote updates" title="Fetch from remotes, then re-read local state" disabled={Boolean(fetchingRepos[activeRepoKey])} onClick={() => void refreshProject()}>
{fetchingRepos[activeRepoKey] ? <LoaderCircle size={15} /> : <Download size={15} />}
</button></span>
<button className={`icon-button ${menuOpen ? "open" : ""}`} type="button" aria-label="Project actions" title="Project actions" aria-haspopup="menu" aria-expanded={menuOpen} onClick={() => setMenuOpen((open) => !open)}>
<MoreVertical size={15} />
</button>{menuOpen && <div className="project-menu" role="menu" aria-label="Project actions">
<button className="menu-item" type="button" role="menuitem" onClick={() => { setMenuOpen(false); void togglePin(activeRepo); }}>{activeRepo.pinned_at === null ? <Pin size={13} /> : <PinOff size={13} />}{activeRepo.pinned_at === null ? "Pin project" : "Unpin project"}</button>
<button className="menu-item" type="button" role="menuitem" onClick={() => { void copyText(activeRepo.path); setMenuOpen(false); }}>
<Copy size={13} />Copy path</button>
<div className="menu-separator" />
<button className="menu-item danger" type="button" role="menuitem" onClick={() => { setMenuOpen(false); setRemoveTarget(activeRepo); }}>
<Trash2 size={13} />Remove from WorktreeView</button>
<p className="menu-note">Removes the project from this app only. Your repository, worktrees, and history on disk are never touched.</p>
</div>}</div>}</div>{loading ? <Empty icon={<CircleDot size={24} />} title="Loading repositories..." detail="Reading saved repositories." /> : loadError ? <Empty icon={<CircleDot size={24} />} title="Repositories could not be loaded" detail={loadError} /> : !activeRepo ? <Empty icon={<FolderGit2 size={24} />} title="No repositories" detail="Open a local Git folder to begin." action={<button className="secondary-button" type="button" onClick={() => void openRepository()} disabled={opening}>Open repository...</button>} /> : activeRepoHydrating ? <Empty icon={<CircleDot size={24} />} title="Loading worktrees..." detail="Reading live worktree identity." /> : activeRepoError ? <Empty icon={<CircleDot size={24} />} title={activeProjectUnavailable ? "Project unavailable" : "Worktrees unavailable"} detail={activeRepoError.message} action={activeProjectUnavailable && activeRepo ? <div className="empty-actions"><button className="secondary-button" type="button" onClick={() => void relistProject(activeRepo.path, activeRepoEffectiveConnectionId)}>Re-check</button><button className="danger-button" type="button" onClick={() => setRemoveTarget(activeRepo)}>Remove from WorktreeView</button></div> : undefined} /> : activeRepo.worktrees.length === 0 ? <Empty icon={<CircleDot size={24} />} title="No worktrees" detail="This repository has no linked worktrees." /> : <>
<div className="overview-filter">
<div className="overview-tabs" role="tablist" aria-label="Project inventory">{OVERVIEW_TABS.map((tab) => <button key={tab.id} role="tab" type="button" aria-selected={overviewTab === tab.id} className={`overview-tab ${overviewTab === tab.id ? "active" : ""}`} onClick={() => { setOverviewTab(tab.id); setOverviewPage(0); }}>{tab.label}<span className="tab-count">{overviewTabCount(tab.id)}</span>
</button>)}</div>
<div className="overview-filter-input">
<Search size={12} />
<input type="text" aria-label={activeTab.filter} placeholder={activeTab.filter} value={overviewQuery} onChange={(event) => { setOverviewQuery(event.currentTarget.value); setOverviewPage(0); }} />
</div>
</div>{overviewTab === "worktrees" && <>
<div className="table-header" aria-hidden="true">
<span>Worktree</span>
<span>Status</span>
<span>Last commit</span>
</div>
<div className="worktree-list">{overviewSlice(filteredWorktrees).map((worktree) => {
          const changes = statusByPath[worktree.path];
          const selected = worktree.path === selectedWorktreePath;
          const detached = !worktree.branch.startsWith("refs/heads/");
          const summary = detached ? undefined : branchByRef.get(worktree.branch);
          const stale = summary !== undefined && Date.now() / 1000 - summary.commit_date > STALE_AFTER_SECONDS;
          const syncBase = summary?.upstream ?? activeInventory?.default_branch ?? null;
          const ahead = summary?.ahead ?? 0;
          const behind = summary?.behind ?? 0;
          const pinned = branchPinIndex.get(`worktree:${worktreeKey(worktree.path)}`) !== undefined;
          const openDefaultReview = () => { setSelectedWorktreePath(worktree.path); void openReview({ kind: "worktree", worktree }, activeRepoPath, { connectionId: activeRepoEffectiveConnectionId }); };
          return <div key={worktree.path} className="project-row-wrap"><div className={`worktree-row ${selected ? "selected" : ""}`} role="button" tabIndex={0} title={worktree.path} aria-pressed={selected} onClick={openDefaultReview} onKeyDown={(event) => { if (event.target !== event.currentTarget) return; if (event.key === "Enter" || event.key === " ") { event.preventDefault(); openDefaultReview(); } }}><div className="worktree-cell"><div className="branch-title"><GitBranch size={14} /><strong>{shortToken(worktree.branch)}</strong>{isMainBranchRow(worktree.branch, activeInventory?.default_branch) && <span className="main-badge">main</span>}{detached && <span className="detached-badge">detached</span>}{stale && <span className="stale-badge">stale</span>}</div><div className="worktree-path"><span className="path-text">{worktree.path}</span><CopyButton ghost value={worktree.path} label="Copy worktree path" /></div></div><div className="status-cell">{mergedChip(summary?.merged ?? false, worktree.branch)}{changes !== undefined && changes !== null && (changes ? <button className="status-chip dirty" type="button" title="Review working changes: the uncommitted diff against HEAD" onClick={(event) => { event.stopPropagation(); setSelectedWorktreePath(worktree.path); void openReview({ kind: "worktree", worktree }, activeRepoPath, { base: workingChangesBase(worktree), scope: "all", reversed: false, connectionId: activeRepoEffectiveConnectionId }); }}>{changesLabel(changes)}</button> : <span className="status-chip clean">Clean</span>)}{syncChip(syncBase, ahead, behind, (base) => { setSelectedWorktreePath(worktree.path); void openReview({ kind: "worktree", worktree }, activeRepoPath, { base, scope: "committed", reversed: false, connectionId: activeRepoEffectiveConnectionId }); })}</div><div className="last-commit-cell">{summary ? <><span className="row-commit-subject">{summary.subject}</span><span className="row-commit-age">{summary.author} · {relativeTime(summary.commit_date)}</span></> : <span className="row-commit-age">{detached && <span className="commit-hash"><span title={worktree.head}>HEAD {shortToken(worktree.head)}</span><CopyButton ghost value={worktree.head} label={`Copy commit hash ${shortToken(worktree.head)}`} /></span>}</span>}</div></div>{!activeRepoRemote && <button className="pin-button surface-pin" type="button" aria-label={`${pinned ? "Unpin" : "Pin"} worktree ${shortToken(worktree.branch)}`} title={`${pinned ? "Unpin" : "Pin"} worktree`} onClick={(event) => { event.stopPropagation(); void toggleSurfacePin(activeRepoPath, "worktree", worktree.path, !pinned); }}>{pinned ? <PinOff size={12} /> : <Pin size={12} />}</button>}</div>;
        })}</div>{filteredWorktrees.length === 0 && <div className="filter-empty">{overviewNeedle ? `No worktrees match "${overviewQuery}"` : "No worktrees"}</div>}</>}{overviewTab !== "worktrees" && <><div className="table-header" aria-hidden="true">{overviewTab === "archived" ? <><span>Archived surface</span><span>Detail</span><span>Last seen</span></> : <><span>Branch</span><span>Sync</span><span>Last commit</span></>}</div><div className="worktree-list">{overviewTab === "archived" ? <>{overviewSlice(filteredGone).map((surface) => archivedRow(surface))}{filteredGone.length === 0 && <div className="filter-empty">{overviewNeedle ? `No archived surfaces match "${overviewQuery}"` : "No archived surfaces"}</div>}</> : <>{overviewSlice(overviewTab === "branches" ? filteredBranches : filteredRemoteBranches).map((branch) => inventoryBranchRow(branch))}{(overviewTab === "branches" ? filteredBranches : filteredRemoteBranches).length === 0 && <div className="filter-empty">{overviewNeedle ? (overviewTab === "remote" ? `No remote branches match "${overviewQuery}"` : `No branches match "${overviewQuery}"`) : inventoryUnavailable ? "Branch inventory unavailable" : overviewTab === "remote" && activeInventory ? <>No remote branches yet; this tab lists what a fetch saw. <button className="link-button" type="button" disabled={Boolean(fetchingRepos[activeRepoKey])} onClick={() => void refreshProject()}>Fetch remote</button></> : activeInventory ? "No branches" : "Loading branch inventory..."}</div>}</>}</div></>}{overviewPageCount > 1 && <Pager label={activeTab.pager} page={visibleOverviewPage} pages={overviewPageCount} total={overviewTotal} size={activeTab.pageSize} onPage={setOverviewPage} />}</>}</section>}</main>{settingsLocation && <SettingsPage settings={settings} settingsLoadState={settingsLoadState} saveError={settingsSaveError} skillTargets={skillTargets} onInstallSkillTarget={installSkillTargetAt} onBack={() => navigate(-1)} onChange={(patch) => void updateSettingsPatch(patch)} onConnectionsChanged={() => void reloadConnections()} />}</section>{latestArrival && <div className="arrival-cue" role="status" aria-label="Review arrivals"><button className="arrival-open" type="button" onClick={openLatestArrival}><Inbox size={13} /><span><strong>{latestArrival.actor}</strong> {arrivalSentenceBody(latestArrival.moment, arrivalChangeLabel(latestArrival.target_kind, latestArrival.target_key), arrivalProjectLabel(allRepos, latestArrival.repo_path, latestArrival.connectionId ?? null))}{olderArrivalsSuffix(arrivals.length - 1)}</span></button><button className="arrival-dismiss" type="button" aria-label="Dismiss review arrivals" title="Dismiss" onClick={dismissArrivals}><X size={12} /></button></div>}{(skillPrompt.visible || skillInstallError) && !loading && <div className="skill-cue" role="status" aria-label="Agent skill install"><Blocks size={14} className="skill-cue-icon" /><span className="skill-cue-copy"><strong>{skillPrompt.mode === "update" ? "The agent skill changed in this update" : "Install the agent skill?"}</strong><span>{skillInstallError ? "Some folders could not be updated; try again, or manage them in Settings' Agent API." : skillPrompt.mode === "update" ? "Copies in your agents' skills folders no longer match the bundled skill." : `One click installs it into ${skillTargets.length === 1 ? "your detected skills folder" : `all ${skillTargets.length} detected skills folders`}.`}</span></span><button className="settings-select settings-button" type="button" aria-label="Install agent skill" disabled={skillInstalling} onClick={() => void installSkillCopies()}>{skillInstalling ? "Installing..." : skillPrompt.mode === "update" ? "Update copies" : "Install"}</button><button className="arrival-dismiss" type="button" aria-label="Dismiss skill install prompt" title="Dismiss" onClick={() => void dismissSkillCue()}><X size={12} /></button></div>}{paletteOpen && <dialog className="palette-backdrop" ref={paletteRef} aria-label="Find repositories, worktrees, and conversations" onClose={handlePaletteClosed} onKeyDown={handlePaletteKeyDown} onMouseDown={(event) => { if (event.target === event.currentTarget) closePalette(); }}><div className="palette" onMouseDown={(event) => event.stopPropagation()}><div className="palette-input-row"><Search size={17} /><input autoFocus value={query} onChange={(event) => { setQuery(event.currentTarget.value); setSearchPage(0); }} placeholder="Find repositories, worktrees, and conversations" /><button type="button" aria-label="Close search" onClick={closePalette}><X size={16} /></button></div><div className="palette-results">{visiblePaletteRows.map((row, index) => {
          const header = index === 0 || visiblePaletteRows[index - 1].section !== row.section;
          const sectionLabel = header && <div className="nav-section-label">{PALETTE_SECTION_LABELS[row.section]}</div>;
          if (row.section === "repos") { const result = row.result; return <Fragment key={`repos:${result.repo.connectionId ?? "local"}:${result.repo.path}:${result.worktree?.path ?? "repo"}`}>{sectionLabel}<button type="button" title={result.worktree?.path ?? result.repo.path} onClick={() => { activateRepo(result.repo); if (!result.worktree) { closePalette(); } else { setSelectedWorktreePath(result.worktree.path); void openReview({ kind: "worktree", worktree: result.worktree }, result.repo.path, { connectionId: result.repo.connectionId ?? null }); closePalette(); } }}>{result.worktree ? <GitBranch size={16} /> : <FolderGit2 size={16} />}<span><strong>{result.worktree ? shortToken(result.worktree.branch) : result.repo.name}</strong>{result.worktree && <small>{result.repo.name}</small>}</span><kbd>Enter</kbd></button></Fragment>; }
          if (row.section === "comments") { const match = row.match; return <Fragment key={`comments:${match.connection_id ?? "local"}:${match.comment_id}`}>{sectionLabel}<button type="button" title={match.excerpt} onClick={() => { closePalette(); openPortalThread(match.root_comment_id, match.connection_id ?? null); }}><MessageSquare size={16} /><span><strong>{match.excerpt}</strong><small>{match.change_label} · {repoNames.get(match.repo_path) ?? match.repo_path}</small></span></button></Fragment>; }
          if (row.section === "requests") { const match = row.match; return <Fragment key={`requests:${match.connection_id ?? "local"}:${match.repo_path}:${match.base_sha}:${match.target_key}:${match.target_kind}`}>{sectionLabel}<button type="button" title={match.note || match.change_label} onClick={() => { closePalette(); openReviewIdentity(match, null, match.connection_id ?? null); }}><MessagesSquare size={16} /><span><strong>{match.change_label}</strong><small>{requestStatusLabel(match.status)} · {repoNames.get(match.repo_path) ?? match.repo_path}</small></span></button></Fragment>; }
          if (row.section === "docs") { const doc = row.doc; return <Fragment key={`docs:${row.connectionId ?? "local"}:${doc.id}`}>{sectionLabel}<button type="button" title={doc.kind ?? "canvas document"} onClick={() => { closePalette(); openCanvasDoc(doc, doc.id, undefined, row.connectionId); }}><FileCheck size={16} /><span><strong>{canvasDocTitle(doc.body)}</strong><small>{doc.kind} · {repoNames.get(doc.repo_path) ?? doc.repo_path}</small></span></button></Fragment>; }
          const match = row.match; return <Fragment key={`commits:${match.connection_id ?? "local"}:${match.repo_path}:${match.sha}`}>{sectionLabel}<button type="button" title={match.subject} onClick={() => { closePalette(); void openReview({ kind: "commit", sha: match.sha, parents: match.parents, defaultBaseAncestor: false }, match.repo_path, { connectionId: match.connection_id ?? null }); }}><GitCommitHorizontal size={16} /><span><strong>{match.subject}</strong><small><code>{shortToken(match.sha)}</code> · {repoNames.get(match.repo_path) ?? match.repo_path}</small></span></button></Fragment>;
        })}{paletteRows.length === 0 && <p>No repositories, worktrees, or conversations match "{query}".</p>}{palettePageCount > 1 && <Pager label="Search result pages" page={visiblePalettePage} pages={palettePageCount} total={paletteRows.length} size={SEARCH_PAGE_SIZE} onPage={setSearchPage} />}</div></div></dialog>}{removeTarget && <dialog className="palette-backdrop" ref={confirmRef} aria-label="Remove project" onClose={() => setRemoveTarget(null)} onMouseDown={(event) => { if (event.target === event.currentTarget) setRemoveTarget(null); }}><div className="confirm-dialog" onMouseDown={(event) => event.stopPropagation()}><h2>Remove {removeTarget.name}?</h2><p>{resolveRepoSourceFor(removeTarget.path, removeTarget.connectionId).kind === "server" ? "Removes the project from this app only. The server keeps its own store." : "Removes the project from WorktreeView only. Your repository, worktrees, and history on disk are never touched."}</p><div className="confirm-actions"><button className="secondary-button" type="button" onClick={() => setRemoveTarget(null)}>Cancel</button><button className="danger-button" type="button" disabled={removing} onClick={() => void removeProject(removeTarget)}>{removing ? "Removing..." : "Remove project"}</button></div></div></dialog>}{addRemoteOpen && <dialog className="palette-backdrop" ref={addRemoteRef} aria-label="Add remote project" onClose={() => setAddRemoteOpen(false)} onMouseDown={(event) => { if (event.target === event.currentTarget) setAddRemoteOpen(false); }}><form className="confirm-dialog remote-form" onMouseDown={(event) => event.stopPropagation()} onSubmit={(event) => { event.preventDefault(); void openRemoteProject(); }}>
<h2>Add remote project</h2>
<p>Review a repository that lives on an SSH host. WorktreeView runs read-only Git through your ssh; the fetch action is the only write, and it touches remote-tracking refs on the host.</p>
<div className="remote-form-grid">
<label>Host<input autoFocus value={addRemoteForm.host} placeholder="host.example" onChange={(event) => { const value = event.currentTarget.value; setAddRemoteForm((form) => ({ ...form, host: value })); }} /></label>
<label>User<input value={addRemoteForm.user} placeholder="optional" onChange={(event) => { const value = event.currentTarget.value; setAddRemoteForm((form) => ({ ...form, user: value })); }} /></label>
<label>Port<input value={addRemoteForm.port} placeholder="22" inputMode="numeric" onChange={(event) => { const value = event.currentTarget.value; setAddRemoteForm((form) => ({ ...form, port: value })); }} /></label>
</div>
<label className="remote-form-path">Path on the host<input value={addRemoteForm.path} placeholder="/srv/git/project" onChange={(event) => { const value = event.currentTarget.value; setAddRemoteForm((form) => ({ ...form, path: value })); }} /></label>
{addRemoteError && <p className="remote-form-error" role="status">{addRemoteError}</p>}
<div className="confirm-actions"><button className="secondary-button" type="button" onClick={() => setAddRemoteOpen(false)}>Cancel</button><button className="secondary-button" type="submit" disabled={addingRemote}>{addingRemote ? "Adding..." : "Add project"}</button></div>
</form></dialog>}</div></DeepLinkProvider>;
}

function ProjectDisclosure({ name, expanded, onToggle }: { name: string; expanded: boolean; onToggle: () => void }) {
  return <button type="button" className="icon-button project-disclosure" aria-expanded={expanded} aria-label={`Show worktrees for ${name}`} onClick={onToggle}>{expanded ? <ChevronDown size={13} /> : <ChevronRight size={13} />}</button>;
}

function ProjectAvatar({ name }: { name: string }) {
  const colors = ["var(--primary)", "var(--ok)", "var(--info)", "var(--warn)"];
  const color = colors[Array.from(name).reduce((sum, c) => sum + c.charCodeAt(0), 0) % colors.length];
  return <span className="project-avatar" style={{ color, borderColor: "color-mix(in oklab, currentColor 25%, var(--border))", background: "color-mix(in oklab, currentColor 8%, var(--background))" }}>{name.slice(0, 2)}</span>;
}

function BranchName({ name }: { name: string }) {
  const split = name.lastIndexOf("/") + 1;
  return <span className="branch-name"><span>{name.slice(0, split)}</span><b>{name.slice(split)}</b></span>;
}

function RepoNavGroup({ repo, active, expanded, collapsed, onOpen, onToggle, onPin, rows, health }: { repo: Repo; active: boolean; expanded: boolean; collapsed: boolean; onOpen: () => void; onToggle: () => void; onPin: () => void; rows: React.ReactNode; health: RemoteHealth | null }) {
  return <div className="project-group"><div className="project-row-wrap"><ProjectDisclosure name={repo.name} expanded={expanded} onToggle={onToggle} /><button className={`project-row ${active ? "active" : ""}`} type="button" title={collapsed ? undefined : repo.path} data-tip={repo.name} aria-current={active ? "true" : undefined} onClick={onOpen}><ProjectAvatar name={repo.name} /><span className="project-copy"><strong>{repo.name}</strong>{health && <span className="remote-badge" title={`Remote project ${repo.path}`}>remote</span>}{health && health.state !== "live" && <span className={`remote-state-badge ${health.state}`} title={health.message ?? undefined}>{health.state}</span>}</span></button><button className="pin-button" type="button" aria-label={repo.pinned_at === null ? "Pin repository" : "Unpin repository"} title={repo.pinned_at === null ? "Pin repository" : "Unpin repository"} onClick={onPin}>{repo.pinned_at === null ? <Pin size={12} /> : <PinOff size={12} />}</button></div>{expanded && <div className="sidebar-children">{rows}</div>}</div>;
}


// The Attention queue: the sidebar's second projection over every project,
// store-backed and read-only. Category membership arrives in the payload;
// this view only counts, filters, sorts, and labels.
function AttentionQueueView({ queue, endpointEnabled, tab, onTab, onOpenRow }: { queue: AttentionQueue | null; endpointEnabled: boolean; tab: AttentionCategory; onTab: (tab: AttentionCategory) => void; onOpenRow: (row: AttentionRow) => void }) {
  const rows = attentionRows(queue);
  const counts = attentionTabCounts(rows);
  const repoNames = new Map((queue?.repos ?? []).map((group) => [group.repo_path, group.repo_name]));
  const [paneRef, paneWidth] = usePaneWidth();
  const narrow = paneWidth > 0 && isNarrowAttention(paneWidth);
  const visible = rowsForAttentionTab(rows, tab);
  const activeTab = ATTENTION_TABS.find((item) => item.id === tab) ?? ATTENTION_TABS[0];
  const now = useNow(10000);
  return <section className="inbox-pane attention-pane" ref={paneRef} aria-label="Inbox">
    {!endpointEnabled && <p className="attention-endpoint-note">The agent endpoint is off, so agents cannot reach this queue. Reviews already delivered still appear.</p>}
    <div className="overview-tabs" role="tablist" aria-label="Inbox categories">{ATTENTION_TABS.map((item) => <button key={item.id} role="tab" type="button" aria-selected={tab === item.id} className={`overview-tab ${tab === item.id ? "active" : ""}`} onClick={() => onTab(item.id)}>{item.label}<span className="tab-count">{counts[item.id]}</span></button>)}</div>
    {rows.length === 0 ? <Empty icon={<Inbox size={24} />} title="Nothing needs attention" detail="Review requests and findings land here as agents work." /> : <>
      <div className={`table-header attention-head ${narrow ? "attention-narrow" : ""}`} aria-hidden="true"><span>Project</span><span>Change</span><span>Requester</span><span>Status</span><span>Round</span><span>Findings</span>{!narrow && <span className="attention-age">Age</span>}</div>
      <div className={`attention-list ${narrow ? "attention-narrow" : ""}`}>{visible.map((row) => {
        const status = attentionStatus(row);
        const openRow = () => onOpenRow(row);
        const blocking = row.unresolved_p0 + row.unresolved_p1;
        return <div key={`${row.connection_id ?? "local"}:${row.repo_path}:${row.base_sha}:${row.target_key}:${row.request_id ?? "surface"}`} className="attention-row" role="button" tabIndex={0} onClick={openRow} onKeyDown={(event) => { if (event.target !== event.currentTarget) return; if (event.key === "Enter" || event.key === " ") { event.preventDefault(); openRow(); } }}>
          <div className="attention-project"><strong title={row.repo_path}>{repoNames.get(row.repo_path) ?? row.repo_path}</strong></div>
          <div className="attention-change"><strong>{groupedChangeLabel(row, rows)}</strong>{row.stale && <span className="comment-badge comment-state-badge" title="The surface's head moved past the reviewed head">stale</span>}<span className="attention-preview">{attentionPreview(row, now)}</span><span className="attention-meta">{reviewsBackLabel(row) && <span title="Reviews delivered by the named reviewers">{reviewsBackLabel(row)}</span>}{row.target_kind === "head" ? <code title={row.target_key}>{shortToken(row.target_key)}</code> : <span className="path-text" title={row.target_key}>{row.target_key}</span>}{narrow && <span className="attention-age">{attentionAge(row.age_basis, now)}</span>}</span></div>
          <div className="attention-requester">{row.requester && <span className="comment-badge" title={`Requested by ${row.requester}`}>{row.requester}</span>}</div>
          <div className="attention-status">{status && <span className={`status-chip ${status.tone === "needs-human" ? "attention-danger" : "clean"}`}>{status.label}</span>}</div>
          <div className="attention-round">{row.max_rounds > 0 && <code title={`Round ${row.round} of ${row.max_rounds}`}>{row.round}/{row.max_rounds}</code>}</div>
          <div className="attention-findings">{narrow
            ? blocking > 0 && <span className="comment-badge severity-P1" aria-label={`${blocking} blocking findings`}>{blocking}</span>
            : <>{row.unresolved_p0 > 0 && <span className="comment-badge severity-P0" aria-label={`${row.unresolved_p0} P0 findings`}>{row.unresolved_p0} P0</span>}{row.unresolved_p1 > 0 && <span className="comment-badge severity-P1" aria-label={`${row.unresolved_p1} P1 findings`}>{row.unresolved_p1} P1</span>}</>}</div>
          {!narrow && <div className="attention-age">{attentionAge(row.age_basis, now)}</div>}
        </div>;
      })}</div>
      {visible.length === 0 && <div className="filter-empty">{activeTab.empty}</div>}
    </>}
  </section>;
}
export default App;
