import { bareBranchName, shortToken } from "./format.ts";
import type { BranchInventory, BranchSummary, SurfaceListing, ChangedFile, GoneSurface, ReviewTarget, SurfacePinRef, Worktree } from "./navigation";

// One sidebar child row the pin/archive logic operates on. Live rows come
// from the worktree and branch inventory, gone rows from retrospection.
export type SurfaceRow = {
  kind: "worktree" | "branch";
  identityKey: string;
  label: string;
  startRef: string | null;
  worktreePath: string | null;
  pinnedAt: number | null;
  gone: boolean;
};

const WINDOWS_DRIVE_PATH = /^[A-Za-z]:[\\/]/;
const WINDOWS_VERBATIM_DRIVE_PREFIX = /^\\\\\?\\(?=[A-Za-z]:[\\/])/;

// Live inventory reports forward-slash porcelain paths while stored pin keys
// are canonical plain paths; rewrite separators only for Windows-form paths so
// literal backslashes in POSIX paths remain distinct.
export function worktreeKey(path: string): string {
  const plain = path.replace(WINDOWS_VERBATIM_DRIVE_PREFIX, "");
  return WINDOWS_DRIVE_PATH.test(plain) || plain.startsWith("\\\\")
    ? plain.split("\\").join("/")
    : plain;
}

function pinKey(kind: string, identityKey: string): string {
  return `${kind}:${kind === "worktree" ? worktreeKey(identityKey) : identityKey}`;
}

export function surfacePinIndex(pins: SurfacePinRef[]): Map<string, number> {
  return new Map(pins.map((pin) => [pinKey(pin.kind, pin.identity_key), pin.pinned_at]));
}

function shortRef(ref: string): string {
  return ref.startsWith("refs/heads/")
    ? ref.slice("refs/heads/".length)
    : ref.startsWith("refs/remotes/")
      ? ref.slice("refs/remotes/".length)
      : ref;
}

// A gone worktree reads as its worktree folder name; the recorded branch
// label (often "main") would read as the repository's main branch.
export function goneSurfaceLabel(surface: GoneSurface): string {
  if (surface.kind === "worktree") {
    const tail = surface.identity_key.split(/[\\/]/).filter(Boolean).pop();
    if (tail) return tail;
  }
  return shortRef(surface.label || surface.identity_key);
}

// Build the repo's child rows: live worktrees, live branches (local and
// remote; the refs/remotes/ prefix is stripped so "origin/main" shows), then
// recorded gone surfaces. Live worktree pins match through
// separator-normalized keys.
export function surfaceRows(worktrees: Worktree[], branches: string[], gone: GoneSurface[], pins: SurfacePinRef[]): SurfaceRow[] {
  const index = surfacePinIndex(pins);
  const rows: SurfaceRow[] = [];
  for (const worktree of worktrees) {
    rows.push({
      kind: "worktree",
      identityKey: worktree.path,
      label: shortRef(worktree.branch),
      startRef: null,
      worktreePath: worktree.path,
      pinnedAt: index.get(`worktree:${worktreeKey(worktree.path)}`) ?? null,
      gone: false,
    });
  }
  for (const branch of branches) {
    rows.push({
      kind: "branch",
      identityKey: branch,
      label: shortRef(branch),
      startRef: branch,
      worktreePath: null,
      pinnedAt: index.get(`branch:${branch}`) ?? null,
      gone: false,
    });
  }
  for (const surface of gone) {
    rows.push({
      kind: surface.kind,
      identityKey: surface.identity_key,
      label: goneSurfaceLabel(surface),
      startRef: surface.head_sha,
      worktreePath: null,
      pinnedAt: surface.pinned_at,
      gone: true,
    });
  }
  return rows;
}

// Pinned surfaces sort by pinned_at desc; the sidebar renders only these
// plus the capped active worktrees, so unpinned rows stay unpreserved here.
export function pinnedSurfaces(rows: SurfaceRow[]): SurfaceRow[] {
  const pinned = rows.filter((row) => row.pinnedAt !== null);
  pinned.sort((left, right) => (right.pinnedAt ?? 0) - (left.pinnedAt ?? 0));
  return pinned;
}

export type InventorySource = "worktrees" | "branches" | "remote" | "archived";
export type InventoryRow = {
  source: InventorySource;
  name: string;
  identity: string;
  head: string;
  pinned: boolean;
  worktree?: Worktree;
  branch?: BranchSummary;
  gone?: GoneSurface;
  checkedOut?: boolean;
};

export function inventoryRows(worktrees: Worktree[], inventory?: BranchInventory | null, listing?: SurfaceListing): InventoryRow[] {
  const pins = surfacePinIndex(listing?.pinned ?? []);
  const local = new Map(inventory?.branches.map(branch => [branch.ref_name, branch]));
  const checkedOut = new Set(worktrees.map(tree => tree.branch));
  const rows: InventoryRow[] = worktrees.map(worktree => ({
    source: "worktrees", worktree, branch: local.get(worktree.branch),
    name: shortToken(worktree.branch), identity: worktree.path, head: worktree.head,
    pinned: pins.has(`worktree:${worktreeKey(worktree.path)}`),
  }));
  function appendBranches(source: InventorySource, branches: BranchSummary[]) {
    for (const branch of [...branches].sort((a, b) => b.commit_date - a.commit_date)) {
      rows.push({
        source, branch, name: shortToken(branch.ref_name), identity: branch.ref_name, head: branch.head,
        pinned: pins.has(`branch:${branch.ref_name}`), checkedOut: checkedOut.has(branch.ref_name),
      });
    }
  }
  if (inventory) {
    appendBranches("branches", inventory.branches);
    appendBranches("remote", inventory.remote_branches);
  }
  for (const gone of listing?.gone ?? []) {
    if (gone.pinned_at !== null) continue;
    rows.push({ source: "archived", gone, name: goneSurfaceLabel(gone), identity: gone.identity_key, head: gone.head_sha, pinned: false });
  }
  return rows;
}

type InventoryScope = InventorySource | "results";
type BrowseState = { tab: InventorySource; page: number; pinned: boolean };
export type Overview = {
  tab: InventoryScope;
  query: string;
  page: number;
  pinned: boolean;
  expanded: boolean;
  includeArchived: boolean;
  origin?: BrowseState;
};

export const initialOverview: Overview = { tab: "worktrees", query: "", page: 0, pinned: false, expanded: false, includeArchived: false };

export function searchOverview(state: Overview, query: string): Overview {
  if (!query.trim()) return { ...state, ...state.origin, query, origin: undefined, includeArchived: false };
  if (state.tab === "results" || state.origin) return { ...state, query, page: 0 };
  const { tab, page, pinned } = state;
  return { ...state, query, page: 0, origin: { tab, page, pinned }, tab: tab === "archived" ? tab : "results" };
}

export function matchInventory(rows: InventoryRow[], query: string) {
  const needle = query.trim().toLowerCase();
  if (!needle) return rows;
  const hits: { row: InventoryRow; rank: number; sortName: string }[] = [];
  for (const row of rows) {
    const name = row.name.toLowerCase();
    const sortName = row.source === "remote" ? bareBranchName(row.identity).toLowerCase() : name;
    let rank: number;
    if (name === needle || sortName === needle) rank = 0;
    else if (name.endsWith("/" + needle)) rank = 1;
    else if (name.includes(needle)) rank = 2;
    else if ([row.identity, row.head, row.worktree?.branch, row.branch?.subject, row.branch?.author, row.gone?.label, row.gone?.detail].some(value => value?.toLowerCase().includes(needle))) rank = 3;
    else continue;
    hits.push({ row, rank, sortName });
  }
  return hits.sort((a, b) => a.rank - b.rank || a.sortName.localeCompare(b.sortName)).map(hit => hit.row);
}

export function scopeInventory(matches: InventoryRow[], { tab, pinned, includeArchived }: Overview) {
  const counts = { worktrees: 0, branches: 0, remote: 0, archived: 0, results: 0 };
  const items = matches.filter(row => {
    if (pinned && !row.pinned && row.source !== "archived") return false;
    counts[row.source]++;
    const included = row.source !== "archived" || (includeArchived && !pinned);
    if (included) counts.results++;
    return tab === "results" ? included : tab === row.source;
  });
  return { items, counts };
}

// Archived search: case-insensitive substring match on label and detail.
export function filterGoneSurfaces(surfaces: GoneSurface[], query: string): GoneSurface[] {
  const needle = query.trim().toLowerCase();
  if (!needle) return surfaces;
  return surfaces.filter((surface) => surface.label.toLowerCase().includes(needle) || surface.detail.toLowerCase().includes(needle));
}

// Open/reveal only needs a plausible checkout root; the backend re-validates
// the joined path at click time and refuses a missing file, so existence is
// never probed at render. Prefer the checkout that owns the reviewed
// content: the reviewed worktree itself, or the worktree with a ref target's
// branch checked out. Everything else (commits, remote refs, gone surfaces)
// falls back to the repository's main worktree folder.
export function reviewFileRoot(target: ReviewTarget, file: ChangedFile | null, worktrees: Worktree[] | undefined, repoPath: string): string | null {
  if (file === null) return null;
  if (target.kind === "worktree") return target.worktree.path;
  if (target.kind === "ref") {
    const owning = worktrees?.find((worktree) => worktree.branch === target.name);
    if (owning) return owning.path;
  }
  return repoPath;
}
