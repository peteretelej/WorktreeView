import { useLayoutEffect, useMemo, useRef, useState, type MouseEvent, type RefObject } from "react";
import { ChevronsLeft, ChevronsRight, GitBranch, Maximize2, MessageSquare, Minimize2, MoreHorizontal, Pin, Search, X } from "lucide-react";
import { copyText } from "./clipboard";
import { changesLabel, isDefaultRow, isMainBranchRow, relativeTime, shortToken, STALE_AFTER_SECONDS } from "./format";
import type { BranchInventory, ReviewScope, SurfaceListing, Worktree } from "./navigation";
import { workingChangesBase } from "./reviewPresets";
import { inventoryRowKey, inventoryRows, matchInventory, scopeInventory, searchOverview, type InventoryRow, type Overview } from "./surfaces";
import { CopyButton, Pager, UpdatedStamp } from "./ui";

const tabs = [
  { id: "worktrees", label: "Worktrees", pager: "Worktree pages" },
  { id: "branches", label: "Branches", pager: "Branch pages" },
  { id: "remote", label: "Remote", pager: "Remote branch pages" },
  { id: "archived", label: "Archived", pager: "Archived pages" },
] as const;
const results = { id: "results", label: "Results", pager: "Result pages" } as const;
const sources = { worktrees: "Worktree", branches: "Local", remote: "Remote", archived: "Archived" };

function placeRowMenu(list: HTMLDivElement) {
  const details = list.querySelector<HTMLDetailsElement>(".inventory-menu[open]");
  if (!details) return;
  const menu = details.querySelector<HTMLElement>(".project-menu")!;
  const top = list.getBoundingClientRect().top + 4;
  const bottom = top + list.clientHeight - 8;
  const anchor = details.getBoundingClientRect();
  menu.style.maxHeight = `${bottom - top}px`;
  const height = menu.offsetHeight;
  menu.style.right = "";
  if (anchor.bottom + 2 + height <= bottom) {
    menu.style.top = "calc(100% + 2px)";
  } else if (anchor.top - height - 2 >= top) {
    menu.style.top = `-${height + 2}px`;
  } else {
    menu.style.right = "calc(100% + 4px)";
    menu.style.top = `${Math.max(top, Math.min(anchor.top, bottom - height)) - anchor.top}px`;
  }
}

function highlight(text: string, needle: string) {
  const at = needle ? text.toLowerCase().indexOf(needle) : -1;
  if (at < 0) return text;
  return <>{text.slice(0, at)}<mark>{text.slice(at, at + needle.length)}</mark>{text.slice(at + needle.length)}</>;
}
export type InventoryPosition = { key: string; scrollTop: number };

type Props = {
  state: Overview;
  position: RefObject<InventoryPosition | null>;
  onChange: (next: Overview) => void;
  worktrees: Worktree[];
  inventory: BranchInventory | null | undefined;
  listing?: SurfaceListing;
  statuses: Record<string, number | null>;
  selected: string | null;
  updated?: number;
  onPin?: (row: InventoryRow) => void;
  onReview: (row: InventoryRow, base?: string, scope?: ReviewScope) => void;
  onHistory: (row: InventoryRow, commit?: string) => void;
  onThreads: () => void;
  onFetch: () => void;
  fetching: boolean;
};

export function ProjectInventory({ state, position, onChange, worktrees, inventory, listing, statuses, selected, updated, onPin, onReview, onHistory, onThreads, onFetch, fetching }: Props) {
  const { tab, query, expanded } = state;
  const rows = useMemo(() => inventoryRows(worktrees, inventory, listing), [worktrees, inventory, listing]);
  const needle = query.trim().toLowerCase();
  const matches = useMemo(() => matchInventory(rows, needle), [rows, needle]);
  const pinned = state.pinned && tab !== "archived" && !!onPin;
  const { items, counts } = useMemo(() => scopeInventory(matches, { ...state, pinned }), [matches, tab, pinned, state.includeArchived]);
  const activeTabs = needle ? [results, ...tabs] : tabs;
  const active = activeTabs.find(t => t.id === tab)!;
  const filter = tab === "archived" ? "Filter archived" : "Search branches and worktrees";
  const [cursorKey, setCursorKey] = useState(() => position.current?.key ?? null);
  const input = useRef<HTMLInputElement>(null);
  const list = useRef<HTMLDivElement>(null);
  const size = tab === "worktrees" ? 100 : 50;
  const pages = Math.max(1, Math.ceil(items.length / size));
  const page = Math.min(state.page, pages - 1);
  const visible = items.slice(page * size, (page + 1) * size);
  const cursor = !needle || cursorKey === null ? -1 : visible.findIndex(row => inventoryRowKey(row) === cursorKey);
  useLayoutEffect(() => {
    const scroll = list.current!;
    if (position.current) {
      scroll.scrollTop = position.current.scrollTop;
      input.current?.focus({ preventScroll: true });
    }
    return () => {
      if (position.current) position.current.scrollTop = scroll.scrollTop;
    };
  }, [position]);
  useLayoutEffect(() => {
    const scroll = list.current!;
    const observer = new ResizeObserver(() => placeRowMenu(scroll));
    observer.observe(scroll);
    return () => observer.disconnect();
  }, []);
  useLayoutEffect(() => {
    if (cursor >= 0) document.getElementById(`inventory-row-${cursor}`)?.scrollIntoView({ block: "nearest" });
  }, [cursor]);
  const pinDrop = useRef<HTMLButtonElement>(null);
  const drag = useRef<{ x: number; y: number; id: number } | null>(null);
  function selectResult(row: InventoryRow) {
    const key = inventoryRowKey(row);
    position.current = { key, scrollTop: 0 };
    setCursorKey(key);
  }
  const update = (patch: Partial<Overview>) => {
    position.current = null;
    setCursorKey(null);
    onChange({ ...state, page: 0, ...patch });
    list.current?.scrollTo(0, 0);
  };
  const branchPending = !inventory && (tab === "results" || tab === "branches" || tab === "remote");
  const emptyLabel = tab === "archived" ? "archived surfaces" : tab === "remote" ? "remote branches" : tab;
  const defaultBranch = inventory?.default_branch;
  function open(row: InventoryRow) {
    if (needle) selectResult(row);
    if (row.gone) onHistory(row);
    else onReview(row);
  }

  function changeQuery(value: string) {
    update(searchOverview(state, value));
  }

  function renderRow(row: InventoryRow, index: number) {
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
    const current = needle ? cursor === index : !!worktree && identity === selected;
    const label = `${gone ? "Open history for archived" : "Review"} ${kind} ${name} (${identity})`;
    return <div id={`inventory-row-${index}`} key={inventoryRowKey(row)} className={`worktree-row ${current ? "selected" : ""}`} title={identity}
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
      {tab === "results" && <span className="inventory-source">{sources[row.source]}</span>}
      <div className="worktree-cell">
        <div className="branch-title">
          <button id={`inventory-target-${index}`} type="button" aria-label={label} aria-current={current || undefined} onClick={() => open(row)}><GitBranch size={13} /><strong><BranchName name={name} needle={needle} /></strong></button>
          {isMainBranchRow(ref, defaultBranch) && <span className="main-badge">main</span>}
          {detached && <span className="detached-badge">detached</span>}
          {worktree && branch && Date.now() / 1000 - branch.commit_date > STALE_AFTER_SECONDS && <span className="stale-badge">stale</span>}
          {(row.checkedOut || gone?.kind === "worktree") && <span className="in-worktree-badge">worktree</span>}
          {gone && <span className="gone-badge">gone</span>}
        </div>
        <div className="worktree-path"><span className="path-text">{highlight(gone?.detail ?? identity, needle)}</span><CopyButton ghost value={identity} label={kind === "worktree" ? "Copy worktree path" : "Copy branch ref"} /></div>
      </div>
      <div className="status-cell">
        {branch?.merged && !isDefaultRow(ref, defaultBranch) && <span className="status-chip merged" title={`Every commit is already in ${shortToken(defaultBranch ?? "")}`}>Merged</span>}
        {worktree && changes != null && (changes ? <button className="status-chip dirty" type="button" title="Review working changes: the uncommitted diff against HEAD" onClick={() => onReview(row, workingChangesBase(worktree), "all")}>{changesLabel(changes)}</button> : <span className="status-chip clean">Clean</span>)}
        {base && (ahead > 0 || behind > 0) && <button className="status-chip sync" type="button" title={`Review committed changes vs ${shortToken(base)}`} onClick={() => onReview(row, base, "committed")}>{ahead > 0 ? `↑${ahead}` : ""}{ahead > 0 && behind > 0 ? " " : ""}{behind > 0 ? `↓${behind}` : ""}</button>}
      </div>
      <div className="last-commit-cell">
        {branch && <button className="row-commit-subject" title={branch.subject} type="button" onClick={() => onHistory(row, branch.head)}>{highlight(branch.subject, needle)}</button>}
        <div className="row-commit-age">{head && <span className="commit-hash"><code title={head}>{detached && "HEAD "}{shortToken(head)}</code><CopyButton ghost value={head} label={`Copy commit hash ${shortToken(head)}`} /></span>}<span className="path-text">{highlight(branch?.author ?? "", needle)}</span></div>
      </div>
      <span className="inventory-age">{date ? relativeTime(date) : ""}</span>
      <details className="inventory-menu" onToggle={e => { if (e.currentTarget.open) placeRowMenu(list.current!); }}
        onBlur={e => { if (!e.currentTarget.contains(e.relatedTarget)) e.currentTarget.open = false; }}
        onKeyDown={e => { if (e.key === "Escape") { e.stopPropagation(); e.currentTarget.open = false; e.currentTarget.querySelector("summary")?.focus(); } }}>
        <summary aria-label={`Actions for ${name}`} onClick={e => e.currentTarget.focus()}><MoreHorizontal size={15} /></summary>
        {/* WebKit blurs the summary before a button click, closing the menu over the row underneath. */}
        <div className="project-menu" onMouseDown={e => e.preventDefault()} onClick={closeMenu}>
          {!gone && <button type="button" className="menu-item" onClick={() => open(row)}>Open review</button>}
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
    <div className="overview-tabs" role="tablist" aria-label="Project inventory">{activeTabs.map(t =>
      <button key={t.id} role="tab" type="button" aria-selected={tab === t.id} className={`overview-tab ${tab === t.id ? "active" : ""}`} onClick={() => { update({ tab: t.id, pinned: t.id !== "archived" && pinned }); if (needle) input.current?.focus(); }}>{t.label}<span className="tab-count">{!inventory && (t.id === "branches" || t.id === "remote") ? "…" : counts[t.id]}</span></button>)}</div>
    <div className="overview-filter">
      <label className="overview-filter-input"><Search size={14} />
        <input ref={input} type="text" aria-label={filter} placeholder={filter} value={query}
          aria-controls="inventory-rows" aria-activedescendant={cursor >= 0 ? `inventory-target-${cursor}` : undefined}
          onChange={event => changeQuery(event.currentTarget.value)}
          onKeyDown={event => {
            if (event.nativeEvent.isComposing || !needle) return;
            if (!visible.length) return;
            if (event.key === "Enter") {
              event.preventDefault();
              // A refresh may have removed the chosen target or moved it off this page.
              if (cursorKey === null) open(visible[0]);
              else if (cursor >= 0) open(visible[cursor]);
            }
            if (event.key === "ArrowDown" || event.key === "ArrowUp") {
              event.preventDefault();
              const next = event.key === "ArrowDown" ? Math.min(cursor + 1, visible.length - 1) : Math.max(cursor - 1, 0);
              selectResult(visible[next]);
            }
          }} />
        {query && <button type="button" aria-label="Clear search" onClick={() => { changeQuery(""); input.current?.focus(); }}><X size={14} /></button>}
      </label>
      {onPin && tab !== "archived" && <div className="inventory-scope">
        <button type="button" aria-pressed={!pinned} onClick={() => update({ pinned: false })}>All</button>
        <button ref={pinDrop} type="button" aria-pressed={pinned} title="Show pins or drop a row here to pin it" onClick={() => update({ pinned: true })}><Pin size={12} />Pinned</button>
      </div>}
      {tab === "results" && !pinned && (counts.archived > 0 || state.includeArchived) && <label className="include-archived"><input type="checkbox" checked={state.includeArchived} onChange={event => update({ includeArchived: event.currentTarget.checked })} />Include archived ({counts.archived})</label>}
      <button className="inventory-threads" type="button" onClick={onThreads}><MessageSquare size={13} />Threads</button>
      <button className="icon-button" type="button" aria-label={expanded ? "Restore sidebar" : "Expand list"} title={expanded ? "Restore sidebar" : "Expand list"} onClick={() => onChange({ ...state, expanded: !expanded })}>{expanded ? <Minimize2 size={14} /> : <Maximize2 size={14} />}</button>
    </div>
    {branchPending && items.length > 0 && <div className="inventory-notice" role="status">{inventory === null ? "Branch inventory unavailable. Showing available matches." : "Loading branches..."}</div>}
    {needle && cursorKey !== null && cursor < 0 && visible.length > 0 && <div className="inventory-notice" role="status">Results changed. Select a row to open it.</div>}
    <div className={`inventory-scroll ${tab === "results" ? "combined" : ""}`} ref={list} onScroll={e => {
      e.currentTarget.querySelector(".inventory-menu[open]")?.removeAttribute("open");
    }}>
      <div className="table-header" aria-hidden="true">{tab === "results" && <span className="inventory-source">Source</span>}<span>{tab === "archived" ? "Archived surface" : tab === "worktrees" ? "Worktree" : tab === "results" ? "Name" : "Branch"}</span><span>{tab === "archived" ? "" : "Status"}</span><span>{tab === "archived" ? "Commit" : "Last commit"}</span><span>{tab === "archived" ? "Last seen" : "Age"}</span></div>
      <div className="worktree-list" id="inventory-rows">{visible.map(renderRow)}
        {!items.length && <div className="filter-empty">{branchPending ? inventory === null ? "Branch inventory unavailable" : "Loading branch inventory..." : pinned ? <button className="link-button" type="button" onClick={() => update({ pinned: false })}>Show unpinned {emptyLabel}</button> : needle ? `No ${emptyLabel} match "${query}"` : tab === "remote" ? <>No remote branches yet. <button className="link-button" type="button" disabled={fetching} onClick={onFetch}>Fetch remote</button></> : `No ${emptyLabel}`}</div>}
      </div>
    </div>
    <footer className="inventory-footer">
      <span role="status">{branchPending && !items.length ? "…" : items.length} {emptyLabel}</span><UpdatedStamp at={updated} />
      {pages > 1 && <div className="inventory-pages">
        <button type="button" className="icon-button" disabled={!page} aria-label="First page" onClick={() => update({ page: 0 })}><ChevronsLeft size={14} /></button>
        <Pager label={active.pager} page={page} pages={pages} total={items.length} size={size} onPage={page => update({ page })} />
        <button type="button" className="icon-button" disabled={page === pages - 1} aria-label="Last page" onClick={() => update({ page: pages - 1 })}><ChevronsRight size={14} /></button>
      </div>}
    </footer>
  </>;
}

export function BranchName({ name, needle = "" }: { name: string; needle?: string }) {
  const split = name.lastIndexOf("/") + 1;
  if (needle && name.toLowerCase().includes(needle) && needle.includes("/")) return <span>{highlight(name, needle)}</span>;
  return <span className="branch-name"><span>{highlight(name.slice(0, split), needle)}</span><b>{highlight(name.slice(split), needle)}</b></span>;
}
