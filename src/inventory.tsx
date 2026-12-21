import { useMemo, useRef, type MouseEvent } from "react";
import { ChevronsLeft, ChevronsRight, GitBranch, Maximize2, MessageSquare, Minimize2, MoreHorizontal, Pin, Search, X } from "lucide-react";
import { copyText } from "./clipboard";
import { changesLabel, isDefaultRow, isMainBranchRow, relativeTime, shortToken, STALE_AFTER_SECONDS } from "./format";
import type { BranchInventory, ReviewScope, SurfaceListing, Worktree } from "./navigation";
import { workingChangesBase } from "./reviewPresets";
import { inventoryRows, type InventoryRow, type InventorySource } from "./surfaces";
import { CopyButton, Pager, UpdatedStamp } from "./ui";

const tabs = [
  { id: "worktrees", label: "Worktrees", filter: "Filter worktrees", pager: "Worktree pages" },
  { id: "branches", label: "Branches", filter: "Filter branches", pager: "Branch pages" },
  { id: "remote", label: "Remote", filter: "Filter remote branches", pager: "Remote branch pages" },
  { id: "archived", label: "Archived", filter: "Filter archived", pager: "Archived pages" },
] as const;

export const initialOverview = { tab: "worktrees" as InventorySource, query: "", page: 0, pinned: false, expanded: false };
type Overview = typeof initialOverview;
type Props = {
  state: Overview;
  onChange: (next: Overview) => void;
  worktrees: Worktree[];
  inventory: BranchInventory | null | undefined;
  listing?: SurfaceListing;
  statuses: Record<string, number | null>;
  selected: string | null;
  updated?: number;
  onPin?: (row: InventoryRow) => void;
  onReview: (row: InventoryRow, base?: string, scope?: ReviewScope) => void;
  onHistory: (row: InventoryRow) => void;
  onThreads: () => void;
  onFetch: () => void;
  fetching: boolean;
};

export function ProjectInventory({ state, onChange, worktrees, inventory, listing, statuses, selected, updated, onPin, onReview, onHistory, onThreads, onFetch, fetching }: Props) {
  const { tab, query, expanded } = state;
  const rows = useMemo(() => inventoryRows(worktrees, inventory, listing), [worktrees, inventory, listing]);
  const needle = query.trim().toLowerCase();
  const matches = rows.filter(row => !needle || [row.name, row.identity, row.head, row.worktree?.branch, row.branch?.subject, row.branch?.author, row.gone?.label, row.gone?.detail].some(value => value?.toLowerCase().includes(needle)));
  const pinned = state.pinned && tab !== "archived" && !!onPin;
  const scoped = pinned ? matches.filter(row => row.pinned) : matches;
  const items = scoped.filter(row => row.source === tab);
  const active = tabs.find(t => t.id === tab)!;
  const size = tab === "worktrees" ? 100 : 50;
  const pages = Math.max(1, Math.ceil(items.length / size));
  const page = Math.min(state.page, pages - 1);
  const visible = items.slice(page * size, (page + 1) * size);
  const list = useRef<HTMLDivElement>(null);
  const pinDrop = useRef<HTMLButtonElement>(null);
  const drag = useRef<{ x: number; y: number; id: number } | null>(null);
  const update = (patch: Partial<Overview>) => {
    onChange({ ...state, page: 0, ...patch });
    list.current?.scrollTo(0, 0);
  };
  const branchPending = !inventory && (tab === "branches" || tab === "remote");
  const emptyLabel = tab === "archived" ? "archived surfaces" : tab === "remote" ? "remote branches" : tab;
  const defaultBranch = inventory?.default_branch;
  const open = (row: InventoryRow) => row.gone ? onHistory(row) : onReview(row);

  function renderRow(row: InventoryRow) {
    const { branch, worktree, gone, identity, name, head } = row;
    const kind = gone?.kind ?? (worktree ? "worktree" : "branch");
    const ref = worktree?.branch ?? branch?.ref_name ?? "";
    const detached = worktree && !ref.startsWith("refs/heads/");
    const changes = worktree ? statuses[identity] : null;
    const base = branch?.upstream ?? defaultBranch;
    const ahead = branch?.ahead ?? 0;
    const behind = branch?.behind ?? 0;
    const date = gone ? gone.last_seen_at / 1000 : branch?.commit_date;
    const pinLabel = `${row.pinned ? "Unpin" : "Pin"} ${kind}`;
    const closeMenu = (event: MouseEvent) => event.currentTarget.closest("details")?.removeAttribute("open");
    return <div key={`${row.source}:${kind}:${identity}`} className={`worktree-row ${worktree && identity === selected ? "selected" : ""}`} title={identity}
      onClick={event => { if (!(event.target as Element).closest("button, details")) open(row); }}
      onPointerDown={event => {
        if (!onPin || row.pinned || !pinDrop.current || event.button || event.pointerType !== "mouse" || (event.target as Element).closest("button:not(.branch-title button), details")) return;
        drag.current = { x: event.clientX, y: event.clientY, id: event.pointerId };
        event.currentTarget.setPointerCapture(event.pointerId);
      }}
      onPointerUp={event => {
        const start = drag.current;
        if (start?.id !== event.pointerId) return;
        drag.current = null;
        if (Math.hypot(start.x - event.clientX, start.y - event.clientY) < 5) return;
        if (pinDrop.current?.contains(document.elementFromPoint(event.clientX, event.clientY))) onPin?.(row);
        const el = event.currentTarget;
        const preventOpen = (click: Event) => click.stopPropagation();
        el.addEventListener("click", preventOpen, { once: true });
        setTimeout(() => el.removeEventListener("click", preventOpen), 0);
      }}
      onLostPointerCapture={() => { drag.current = null; }}>
      {onPin && <button className={`inventory-pin ${row.pinned ? "pinned" : ""}`} type="button" aria-label={`${pinLabel} ${name}`} title={pinLabel} onClick={() => onPin(row)}><Pin size={13} fill={row.pinned ? "currentColor" : "none"} /></button>}
      <div className="worktree-cell">
        <div className="branch-title">
          <button type="button" onClick={() => open(row)}><GitBranch size={13} /><strong><BranchName name={name} /></strong></button>
          {isMainBranchRow(ref, defaultBranch) && <span className="main-badge">main</span>}
          {detached && <span className="detached-badge">detached</span>}
          {worktree && branch && Date.now() / 1000 - branch.commit_date > STALE_AFTER_SECONDS && <span className="stale-badge">stale</span>}
          {(row.checkedOut || gone?.kind === "worktree") && <span className="in-worktree-badge">worktree</span>}
          {gone && <span className="gone-badge">gone</span>}
        </div>
        <div className="worktree-path"><span className="path-text">{gone?.detail ?? identity}</span><CopyButton ghost value={identity} label={kind === "worktree" ? "Copy worktree path" : "Copy branch ref"} /></div>
      </div>
      <div className="status-cell">
        {branch?.merged && !isDefaultRow(ref, defaultBranch) && <span className="status-chip merged" title={`Every commit is already in ${shortToken(defaultBranch ?? "")}`}>Merged</span>}
        {worktree && changes != null && (changes ? <button className="status-chip dirty" type="button" title="Review working changes: the uncommitted diff against HEAD" onClick={() => onReview(row, workingChangesBase(worktree), "all")}>{changesLabel(changes)}</button> : <span className="status-chip clean">Clean</span>)}
        {base && (ahead > 0 || behind > 0) && <button className="status-chip sync" type="button" title={`Review committed changes vs ${shortToken(base)}`} onClick={() => onReview(row, base, "committed")}>{ahead > 0 ? `↑${ahead}` : ""}{ahead > 0 && behind > 0 ? " " : ""}{behind > 0 ? `↓${behind}` : ""}</button>}
      </div>
      <div className="last-commit-cell">
        {branch && <button className="row-commit-subject" title={branch.subject} type="button" onClick={() => onHistory(row)}>{branch.subject}</button>}
        <div className="row-commit-age">{head && <span className="commit-hash"><code title={head}>{detached && "HEAD "}{shortToken(head)}</code><CopyButton ghost value={head} label={`Copy commit hash ${shortToken(head)}`} /></span>}{branch?.author}</div>
      </div>
      <span className="inventory-age">{date ? relativeTime(date) : ""}</span>
      <details className="inventory-menu" onBlur={e => { if (!e.currentTarget.contains(e.relatedTarget)) e.currentTarget.open = false; }} onKeyDown={e => { if (e.key === "Escape") { e.currentTarget.open = false; e.currentTarget.querySelector("summary")?.focus(); } }}>
        <summary aria-label={`Actions for ${name}`} onClick={e => { e.currentTarget.focus(); e.currentTarget.parentElement?.classList.toggle("above", e.currentTarget.getBoundingClientRect().bottom > window.innerHeight - 220); }}><MoreHorizontal size={15} /></summary>
        <div className="project-menu" onClick={closeMenu}>
          {!gone && <button type="button" className="menu-item" onClick={() => onReview(row)}>Open review</button>}
          <button type="button" className="menu-item" onClick={() => onHistory(row)}>Commit history</button>
          <button type="button" className="menu-item" onClick={() => void copyText(name)}>Copy name</button>
          <button type="button" className="menu-item" onClick={() => void copyText(identity)}>{kind === "branch" ? "Copy full ref" : "Copy path"}</button>
          {head && <button type="button" className="menu-item" onClick={() => void copyText(head)}>Copy commit hash</button>}
          {onPin && <button type="button" className="menu-item" onClick={() => onPin(row)}>{pinLabel}</button>}
        </div>
      </details>
    </div>;
  }
  return <>
    <div className="overview-tabs" role="tablist" aria-label="Project inventory">{tabs.map(t =>
      <button key={t.id} role="tab" type="button" aria-selected={tab === t.id} className={`overview-tab ${tab === t.id ? "active" : ""}`} onClick={() => update({ tab: t.id, pinned: t.id !== "archived" && pinned })}>{t.label}<span className="tab-count">{!inventory && (t.id === "branches" || t.id === "remote") ? "…" : scoped.filter(row => row.source === t.id).length}</span></button>)}</div>
    <div className="overview-filter">
      <label className="overview-filter-input"><Search size={14} />
        <input type="text" aria-label={active.filter} placeholder={active.filter} value={query} onChange={event => update({ query: event.currentTarget.value })} />
        {query && <button type="button" aria-label="Clear filter" onClick={() => update({ query: "" })}><X size={14} /></button>}
      </label>
      {onPin && tab !== "archived" && <div className="inventory-scope">
        <button type="button" aria-pressed={!pinned} onClick={() => update({ pinned: false })}>All</button>
        <button ref={pinDrop} type="button" aria-pressed={pinned} title="Show pins or drop a row here to pin it" onClick={() => update({ pinned: true })}><Pin size={12} />Pinned</button>
      </div>}
      <button className="inventory-threads" type="button" onClick={onThreads}><MessageSquare size={13} />Threads</button>
      <button className="icon-button" type="button" aria-label={expanded ? "Restore sidebar" : "Expand list"} title={expanded ? "Restore sidebar" : "Expand list"} onClick={() => onChange({ ...state, expanded: !expanded })}>{expanded ? <Minimize2 size={14} /> : <Maximize2 size={14} />}</button>
    </div>
    <div className="inventory-scroll" ref={list}>
      <div className="table-header" aria-hidden="true"><span>{tab === "archived" ? "Archived surface" : tab === "worktrees" ? "Worktree" : "Branch"}</span><span>{tab === "archived" ? "" : "Status"}</span><span>{tab === "archived" ? "Commit" : "Last commit"}</span><span>{tab === "archived" ? "Last seen" : "Age"}</span></div>
      <div className="worktree-list">{visible.map(renderRow)}
        {!items.length && <div className="filter-empty">{branchPending ? inventory === null ? "Branch inventory unavailable" : "Loading branch inventory..." : pinned ? <button className="link-button" type="button" onClick={() => update({ pinned: false })}>Show unpinned {emptyLabel}</button> : needle ? `No ${emptyLabel} match "${query}"` : tab === "remote" ? <>No remote branches yet. <button className="link-button" type="button" disabled={fetching} onClick={onFetch}>Fetch remote</button></> : `No ${emptyLabel}`}</div>}
      </div>
    </div>
    <footer className="inventory-footer">
      <span>{items.length} {emptyLabel}</span><UpdatedStamp at={updated} />
      {pages > 1 && <div className="inventory-pages">
        <button type="button" className="icon-button" disabled={!page} aria-label="First page" onClick={() => update({ page: 0 })}><ChevronsLeft size={14} /></button>
        <Pager label={active.pager} page={page} pages={pages} total={items.length} size={size} onPage={page => update({ page })} />
        <button type="button" className="icon-button" disabled={page === pages - 1} aria-label="Last page" onClick={() => update({ page: pages - 1 })}><ChevronsRight size={14} /></button>
      </div>}
    </footer>
  </>;
}

export function BranchName({ name }: { name: string }) {
  const split = name.lastIndexOf("/") + 1;
  return <span className="branch-name"><span>{name.slice(0, split)}</span><b>{name.slice(split)}</b></span>;
}
