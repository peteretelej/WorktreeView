// Mirrors of the serde types behind the list_attention command, plus the
// pure helpers the Attention queue renders through: the backend owns
// category membership, the webview only counts, filters, sorts, and
// labels from the payload.

export type AttentionCategory = "waiting_on_you" | "in_flight" | "recent";

export type AttentionRow = {
  connection_id?: number | null;
  request_id: number | null;
  repo_path: string;
  base_sha: string;
  target_key: string;
  target_kind: "worktree" | "head";
  change_label: string;
  requester: string;
  status: string;
  round: number;
  max_rounds: number;
  unresolved_p0: number;
  unresolved_p1: number;
  category: AttentionCategory;
  needs_human: boolean;
  stale: boolean;
  reviews_expected: number;
  reviews_delivered: number;
  age_basis: number;
  head_sha: string | null;
  last_activity_at: number;
  last_activity_kind: "comment" | "submission" | "request";
  last_activity_actor: string;
  open_thread_count: number;
};

export type AttentionRepoGroup = { connection_id?: number | null; repo_path: string; repo_name: string; rows: AttentionRow[] };
export type AttentionQueue = { repos: AttentionRepoGroup[] };

// Mirrors the payload of the Rust `review-request-changed` event, the
// queue's live-update signal for every request mutation. `event` names
// the log kind narrating the mutation; null when it updated in place
// without narrating.
export type RequestChange = {
  request_id: number;
  repo_path: string;
  base_sha: string;
  target_key: string;
  target_kind: "worktree" | "head";
  status: string;
  event: string | null;
};

// Tab order and copy; the queue's empty state reuses the per-tab copy.
export const ATTENTION_TABS: Array<{ id: AttentionCategory; label: string; empty: string }> = [
  { id: "waiting_on_you", label: "Waiting on you", empty: "Nothing is waiting on you" },
  { id: "in_flight", label: "In flight", empty: "No reviews in flight" },
  { id: "recent", label: "Recent", empty: "No recent activity" },
];

export function attentionRows(queue: AttentionQueue | null): AttentionRow[] {
  return queue ? queue.repos.flatMap((group) => group.rows) : [];
}

export function attentionTabCounts(rows: AttentionRow[]): Record<AttentionCategory, number> {
  const counts: Record<AttentionCategory, number> = {
    waiting_on_you: 0,
    in_flight: 0,
    recent: 0,
  };
  for (const row of rows) counts[row.category] += 1;
  return counts;
}

// Stable within a category: P0 count desc, then age desc (oldest first),
// then request id, so a refreshed payload with the same rows never
// reshuffles what the user is reading.
export function sortAttentionRows(rows: AttentionRow[]): AttentionRow[] {
  return [...rows].sort((left, right) =>
    right.unresolved_p0 - left.unresolved_p0
    || left.age_basis - right.age_basis
    || (left.request_id ?? 0) - (right.request_id ?? 0));
}

export function rowsForAttentionTab(rows: AttentionRow[], tab: AttentionCategory): AttentionRow[] {
  return sortAttentionRows(rows.filter((row) => row.category === tab));
}

function sameIdentity(left: AttentionRow, right: AttentionRow): boolean {
  return (left.connection_id ?? null) === (right.connection_id ?? null)
    && left.repo_path === right.repo_path
    && left.base_sha === right.base_sha
    && left.target_key === right.target_key
    && left.target_kind === right.target_kind;
}

// Concurrent requests on one review identity share the change label; the
// request count rides the label so duplicates read as intentional.
export function groupedChangeLabel(row: AttentionRow, rows: AttentionRow[]): string {
  const shared = rows.filter((other) => sameIdentity(other, row)).length;
  return shared > 1 ? `${row.change_label} (${shared} requests)` : row.change_label;
}

// Below ~800px of content width the findings columns collapse into one
// chip and Age folds into the row meta line.
export function isNarrowAttention(contentWidth: number): boolean {
  return contentWidth < 800;
}

// Compact relative age from the row's age basis (ms epoch).
export function attentionAge(ageBasis: number, now: number): string {
  const minutes = Math.floor(Math.max(0, now - ageBasis) / 60000);
  if (minutes < 1) return "now";
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return `${hours}h`;
  const days = Math.floor(hours / 24);
  if (days < 7) return `${days}d`;
  return `${Math.floor(days / 7)}w`;
}

// The inbox row's preview line from the backend's facts: who did what
// last, when, and how many threads still sit open. A row with no recorded
// actor (the theoretical miss) still formats as its activity kind.
export function attentionPreview(row: AttentionRow, now: number): string {
  const who = row.last_activity_actor ? `${row.last_activity_actor} ` : "";
  const verb = row.last_activity_kind === "comment" ? "commented"
    : row.last_activity_kind === "submission" ? "delivered a review"
    : "updated the request";
  const compact = attentionAge(row.last_activity_at, now);
  const when = compact === "now" ? "just now" : `${compact} ago`;
  const threads = row.open_thread_count > 0
    ? ` · ${row.open_thread_count} ${row.open_thread_count === 1 ? "thread" : "threads"} open`
    : "";
  return `${who}${verb} ${when}${threads}`;
}

// The status chip's text and tone: a needs-human row reads in the
// attention color, a lifecycle status reads as itself, and a row with no
// request behind it renders no chip.
export function attentionStatus(row: AttentionRow): { label: string; tone: "needs-human" | "status" } | null {
  if (row.needs_human) return { label: "needs human", tone: "needs-human" };
  if (row.status === "") return null;
  return { label: row.status.replace(/_/g, " "), tone: "status" };
}

// The named-reviewer progress sentence for a row's metadata line; null
// unless the request names reviewers, so every other row renders nothing.
export function reviewsBackLabel(row: AttentionRow): string | null {
  if (row.reviews_expected <= 0) return null;
  return `${row.reviews_delivered} of ${row.reviews_expected} reviews back`;
}

// The review header's request rows mirror the human IPC command's rows:
// the Phase 2 tool row's fields plus the Rust-derived needs-human flag,
// so no engine rule is re-derived here. The helpers below only shape
// enablement guidance and form validation; the backend refusal stays the
// contract.

export type RequestAction = "approve" | "request_changes" | "withdraw" | "re_request";

export type ReviewRequestRow = {
  id: number;
  repo_path: string;
  base_sha: string;
  target_key: string;
  target_kind: "worktree" | "head";
  status: string;
  note: string;
  lenses: string[];
  reviewers: string[];
  max_rounds: number;
  round: number;
  head_sha: string | null;
  created_at: number;
  updated_at: number;
  requester: string;
  age_ms: number;
  comment_count: number;
  unresolved_finding_counts: { P0: number; P1: number; P2: number; P3: number };
  needs_human: boolean;
};

// Phase 1's transition table as guidance only: verdicts speak from
// in_review, re-request restarts a changes_requested round while the
// budget holds, and withdrawal exits any open state.
export function canVerdict(status: string): boolean {
  return status === "in_review";
}

export function canReRequest(row: Pick<ReviewRequestRow, "status" | "needs_human">): boolean {
  return row.status === "changes_requested" && !row.needs_human;
}

export function canWithdraw(status: string): boolean {
  return status !== "approved" && status !== "withdrawn";
}

export function requestStatusLabel(status: string): string {
  return status.replace(/_/g, " ");
}

// The create form's bounds mirror the engine's draft validation.
export const REQUEST_LENS_OPTIONS = ["security", "correctness", "design", "performance", "tests"] as const;
export type RequestLens = (typeof REQUEST_LENS_OPTIONS)[number];
export const REQUEST_NOTE_LIMIT = 2000;
export const REQUEST_ROUNDS = { min: 1, max: 3, default: 2 } as const;

export type RequestFormInput = { note: string; lenses: string[]; max_rounds: number };

export type RequestFormErrors = { note?: string; lenses?: string; max_rounds?: string };

// Checkbox lenses cannot be duplicated or unknown by construction, but the
// validator stays total so the form gates on exactly the engine's rules.
export function validateRequestForm(input: RequestFormInput): RequestFormErrors {
  const errors: RequestFormErrors = {};
  const note = input.note.trim();
  if ([...note].length > REQUEST_NOTE_LIMIT) errors.note = `The note exceeds ${REQUEST_NOTE_LIMIT} characters.`;
  const seen = new Set<string>();
  for (const lens of input.lenses) {
    if (!(REQUEST_LENS_OPTIONS as readonly string[]).includes(lens)) errors.lenses = `Unknown lens '${lens}'; lenses are ${REQUEST_LENS_OPTIONS.join(", ")}.`;
    else if (seen.has(lens)) errors.lenses = `The lens '${lens}' is duplicated.`;
    seen.add(lens);
  }
  if (!Number.isInteger(input.max_rounds) || input.max_rounds < REQUEST_ROUNDS.min || input.max_rounds > REQUEST_ROUNDS.max) {
    errors.max_rounds = `The round budget must be between ${REQUEST_ROUNDS.min} and ${REQUEST_ROUNDS.max}.`;
  }
  return errors;
}
