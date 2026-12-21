// Mirrors the Rust deep-link IPC contract (`src-tauri/src/deep_link.rs`) and
// provides synchronous Markdown-safe canonical URL builders, portal filter
// mapping, and monotonic event deduplication for the webview.
import { canonicalBaseSha } from "./comments.ts";
import { normalizeServerUrl, resolveSource, type ServerConnectionRow } from "./remote.ts";
import {
  DEFAULT_PORTAL_FILTERS,
  type AppLocation,
  type PortalFilters,
  type PortalTab,
  type ReviewsStateFilter,
  type ThreadsStateFilter,
} from "./navigation.ts";
import type { AttentionCategory } from "./requests.ts";

export const DEEP_LINK_SCHEME = "worktreeview";

export type DeepLinkEvent = {
  id: number;
  url: string;
};

export type RecordedKeyPayload = {
  target_key: string;
  target_kind: "worktree" | "head";
};

export type ResolvedDeepLink =
  | {
      kind: "open_review";
      repo_path: string;
      worktree_path: string | null;
      connection_id: number | null;
      base: string | null;
      target_ref: string | null;
      commit: string | null;
      scope: "all" | "committed" | "working" | null;
      reversed: boolean;
      file: string | null;
      line: number | null;
      view: "diff" | "file" | null;
      pruned_recorded_key: RecordedKeyPayload | null;
    }
  | {
      kind: "open_repo";
      repo_path: string;
      connection_id: number | null;
    }
  | {
      kind: "open_history";
      repo_path: string;
      worktree_path: string | null;
      connection_id: number | null;
      target_ref: string | null;
      commit: string | null;
      file: string | null;
    }
  | {
      kind: "open_thread";
      comment_id: number;
      connection_id: number | null;
    }
  | {
      kind: "open_canvas";
      comment_id: number;
      repo_path: string | null;
      base_sha: string | null;
      target_key: string | null;
      target_kind: "worktree" | "head" | null;
      connection_id: number | null;
    }
  | {
      kind: "open_request";
      request_id: number;
      repo_path: string | null;
      base_sha: string | null;
      target_key: string | null;
      target_kind: "worktree" | "head" | null;
      head_sha: string | null;
      connection_id: number | null;
    }
  | {
      kind: "open_portal";
      tab: PortalTab;
      repo: string | null;
      state: string | null;
      connection_id: number | null;
    }
  | {
      kind: "needs_repo_confirmation";
      path: string;
      raw_url: string;
      target_summary: string;
    }
  | {
      kind: "needs_fetch";
      repo_path: string;
      missing_ref: string;
      raw_url: string;
      target_summary: string;
    }
  | {
      kind: "error";
      message: string;
    };

const UTF8 = new TextEncoder();
const HEX = "0123456789ABCDEF";

const WINDOWS_DRIVE_PATH = /^[A-Za-z]:[\\/]/;
const WINDOWS_VERBATIM_DRIVE_PREFIX = /^\\\\\?\\(?=[A-Za-z]:[\\/])/;

function isWindowsPath(path: string): boolean {
  return WINDOWS_DRIVE_PATH.test(path) || path.startsWith("\\\\");
}

// Convert backslashes to slashes only for Windows paths so POSIX repo paths
// containing literal backslashes keep their exact bytes.
export function normalizeDeepLinkPath(path: string): string {
  const plain = path.replace(WINDOWS_VERBATIM_DRIVE_PREFIX, "");
  return isWindowsPath(plain) ? plain.replace(/\\/g, "/") : plain;
}

function findScpColon(input: string): number {
  if (input.startsWith("/") || input.startsWith("\\") || WINDOWS_DRIVE_PATH.test(input) || input.includes("://")) {
    return -1;
  }
  let inBrackets = false;
  for (let index = 0; index < input.length; index += 1) {
    const ch = input[index];
    if (ch === "[") inBrackets = true;
    else if (ch === "]") inBrackets = false;
    else if (ch === ":" && !inBrackets) return index;
    else if (ch === "/" && !inBrackets) return -1;
  }
  return -1;
}

// Mirrors Rust `build_review_url`'s SSH remote qualification: when `repoPath`
// carries an SSH authority (`user@host:/repo` or `ssh://user@host:port/repo`),
// qualify a bare host worktree path with that authority so reopening resolves
// back to the linked worktree.
export function qualifyRemoteWorktreePath(repoPath: string, worktreePath: string): string {
  const trimmedRepo = repoPath.trimStart();
  const trimmedWt = worktreePath.trim().length > 0 ? worktreePath.trimStart() : "";
  if (!trimmedWt || WINDOWS_DRIVE_PATH.test(trimmedRepo) || WINDOWS_DRIVE_PATH.test(trimmedWt)) {
    return trimmedWt;
  }
  if (/^ssh:\/\//i.test(trimmedWt)) return trimmedWt;
  if (/^ssh:\/\//i.test(trimmedRepo)) {
    const afterScheme = trimmedRepo.slice("ssh://".length);
    const slash = afterScheme.indexOf("/");
    if (slash > 0) {
      const prefix = trimmedRepo.slice(0, "ssh://".length + slash);
      const needsExtraSlash = !trimmedWt.startsWith("/") || trimmedWt.startsWith("/~");
      return `${prefix}${needsExtraSlash ? "/" : ""}${trimmedWt}`;
    }
    return trimmedWt;
  }
  const scpColon = findScpColon(trimmedRepo);
  if (scpColon > 0) {
    if (findScpColon(trimmedWt) > 0) return trimmedWt;
    return `${trimmedRepo.slice(0, scpColon + 1)}${trimmedWt}`;
  }
  return trimmedWt;
}

// Mirrors `encode_query_value` in `src-tauri/src/deep_link.rs`: leaves ASCII
// `[A-Za-z0-9._~:/-]` unencoded and percent-encodes all other UTF-8 bytes as
// uppercase `%XX` so paths with spaces, parentheses, brackets, or pipes stay
// safe inside Markdown links and tables.
export function encodeDeepLinkValue(value: string): string {
  const bytes = UTF8.encode(value);
  let out = "";
  for (let index = 0; index < bytes.length; index += 1) {
    const byte = bytes[index];
    const unencoded =
      (byte >= 0x30 && byte <= 0x39)
      || (byte >= 0x41 && byte <= 0x5a)
      || (byte >= 0x61 && byte <= 0x7a)
      || byte === 0x2e
      || byte === 0x5f
      || byte === 0x7e
      || byte === 0x3a
      || byte === 0x2f
      || byte === 0x2d;
    if (unencoded) {
      out += String.fromCharCode(byte);
    } else {
      out += `%${HEX[byte >> 4]}${HEX[byte & 0x0f]}`;
    }
  }
  return out;
}

export function serverQueryValue(
  connection: { id?: number; label: string | null; url: string } | null | undefined,
  allConnections?: ReadonlyArray<{ id?: number; label: string | null; url: string }>,
): string | null {
  if (!connection) return null;
  const label = connection.label?.trim();
  // Rust restricts URL-shaped `server=` values strictly to URL matching, so a
  // URL-shaped label must always emit the server's actual URL.
  if (!label || normalizeServerUrl(label) !== null) return connection.url;
  if (allConnections && allConnections.length > 1) {
    const labelLower = label.toLowerCase();
    const colliding = allConnections.some((other) => {
      if (other === connection || (connection.id !== undefined && other.id !== undefined && other.id === connection.id)) {
        return false;
      }
      return other.label?.trim().toLowerCase() === labelLower;
    });
    if (colliding) return connection.url;
  }
  return label;
}

export type ReviewDeepLinkParams = {
  repoPath: string;
  worktreePath?: string | null;
  base?: string | null;
  targetRef?: string | null;
  commit?: string | null;
  scope?: "all" | "committed" | "working" | null;
  reversed?: boolean;
  file?: string | null;
  line?: number | null;
  view?: "diff" | "file" | null;
  server?: string | null;
};

export function buildReviewDeepLink(params: ReviewDeepLinkParams): string {
  const worktreePath = params.worktreePath && params.worktreePath.trim().length > 0 ? params.worktreePath.trimStart() : null;
  const repoPath = params.repoPath.trim().length > 0 ? params.repoPath.trimStart() : "";
  const path = normalizeDeepLinkPath(worktreePath ?? repoPath);
  const query: string[] = [`path=${encodeDeepLinkValue(path)}`];

  const baseRaw = params.base?.trim() || null;
  const base = baseRaw ? canonicalBaseSha(baseRaw) : null;
  if (base) query.push(`base=${encodeDeepLinkValue(base)}`);

  const commit = params.commit?.trim() || null;
  const targetRef = !worktreePath && !commit ? (params.targetRef?.trim() || null) : null;
  if (targetRef) query.push(`ref=${encodeDeepLinkValue(targetRef)}`);
  if (commit) query.push(`commit=${encodeDeepLinkValue(commit)}`);

  const isRefOrCommit = Boolean(targetRef || commit);
  if (!isRefOrCommit) {
    if (params.scope === "working") {
      query.push("scope=working");
    } else if (params.scope === "committed" || base === "empty-tree") {
      query.push("scope=committed");
    }
  }

  if (params.reversed) query.push("reversed=1");

  const file = params.file && params.file.trim().length > 0 ? params.file : null;
  if (file) query.push(`file=${encodeDeepLinkValue(file.replace(/\\/g, "/"))}`);

  if (params.line != null && Number.isInteger(params.line) && params.line > 0) {
    query.push(`line=${params.line}`);
  }

  if (params.view === "file") query.push("view=file");

  const server = params.server?.trim() || null;
  if (server) query.push(`server=${encodeDeepLinkValue(server)}`);

  return `${DEEP_LINK_SCHEME}://review?${query.join("&")}`;
}

export function buildThreadDeepLink(rootCommentId: number, server?: string | null): string {
  const base = `${DEEP_LINK_SCHEME}://thread/${rootCommentId}`;
  const trimmed = server?.trim();
  return trimmed ? `${base}?server=${encodeDeepLinkValue(trimmed)}` : base;
}

export function buildCanvasDeepLink(docId: number, server?: string | null): string {
  const base = `${DEEP_LINK_SCHEME}://canvas/${docId}`;
  const trimmed = server?.trim();
  return trimmed ? `${base}?server=${encodeDeepLinkValue(trimmed)}` : base;
}

const INBOX_CATEGORIES = new Set<AttentionCategory>(["waiting_on_you", "in_flight", "recent"]);
const REVIEWS_STATES = new Set<ReviewsStateFilter>(["open", "settled", "stale", "no_request", "all"]);
const THREADS_STATES = new Set<ThreadsStateFilter>(["open", "resolved", "all"]);

export function portalLocationFromDeepLink(
  link: Extract<ResolvedDeepLink, { kind: "open_portal" }>,
  localPaths: string[],
  connections: ServerConnectionRow[],
): Extract<AppLocation, { kind: "portal" }> {
  // Only an explicit server scopes all tabs. An unqualified Threads link
  // may still name a server-only project, with local paths taking priority.
  let projectConnection = link.connection_id;
  if (projectConnection === null && link.tab === "threads" && link.repo) {
    const source = resolveSource(link.repo, localPaths, connections);
    if (source.kind === "server") projectConnection = source.connectionId;
  }
  const filters = portalFiltersFromDeepLink(link.tab, link.repo, link.state, projectConnection);
  return { kind: "portal", tab: link.tab, filters, connectionId: link.connection_id };
}

export function portalFiltersFromDeepLink(
  tab: PortalTab,
  repo: string | null,
  state: string | null,
  threadConnectionId: number | null = null,
): PortalFilters {
  const filters: PortalFilters = { ...DEFAULT_PORTAL_FILTERS };
  if (tab === "inbox") {
    if (state && INBOX_CATEGORIES.has(state as AttentionCategory)) {
      filters.category = state as AttentionCategory;
    }
  } else if (tab === "reviews") {
    if (repo) filters.reviewsProject = repo;
    if (state && REVIEWS_STATES.has(state as ReviewsStateFilter)) {
      filters.reviewsState = state as ReviewsStateFilter;
    }
  } else if (tab === "threads") {
    if (repo) filters.threadsProject = { path: repo, connectionId: threadConnectionId };
    if (state && THREADS_STATES.has(state as ThreadsStateFilter)) {
      filters.threadsState = state as ThreadsStateFilter;
    }
  } else if (tab === "activity") {
    if (repo) filters.activityProject = repo;
  }
  return filters;
}

export function shouldProcessDeepLinkEvent(lastId: number, eventId: number): boolean {
  return eventId > lastId;
}
