# Architecture

WorktreeView is a Tauri 2 desktop app: a React webview for presentation and
interaction, a Rust backend for everything native. Git semantics and
filesystem access stay out of the React layer; the webview receives
normalized domain data through narrow, typed Tauri commands.

## Backend (`src-tauri/src`)

- `commands.rs`: thin typed IPC adapters. The full command surface is 66 commands: `open_repo`, `open_remote_repo`, `list_repos`, `list_worktrees`, `list_worktree_status`, `remove_repo`, `get_branch_inventory`, `fetch_project`, `fetch_review_objects`, `set_repo_pinned`, `set_repo_default_base`, `set_surface_pinned`, `list_refs`, `list_commits`, `describe_commit`, `list_review_changes`, `list_surfaces`, `list_attention`, `list_portal_reviews`, `list_portal_threads`, `get_portal_thread`, `search_portal`, `list_portal_activity`, `mark_activity_seen`, `list_requests`, `create_review_request`, `update_review_request`, `read_review_patch`, `read_review_file`, `read_review_file_bytes`, `open_review_file`, `open_url`, `open_log_dir`, `get_settings`, `set_settings`, `get_autostart_enabled`, `set_autostart_enabled`, `get_update_status`, `check_for_updates`, `install_update`, `restart_app`, `list_server_connections`, `save_server_connection`, `delete_server_connection`, `add_server_project`, `remove_server_project`, `set_server_project_pinned`, `list_agent_tokens`, `create_agent_token`, `delete_agent_token`, `get_mcp_status`, `restart_mcp`, `list_skill_targets`, `install_skill_target`, `set_skill_prompt`, `create_comment`, `list_comments`, `list_canvas_docs`, `list_submissions`, `reply_comment`, `set_comment_resolved`, `edit_comment`, `delete_comment`, `match_comment_anchors`, `take_pending_deep_link`, `resolve_deep_link`. The shared implementations behind these adapters run without the app and are what the command API dispatches to for the commands it routes; `restart_app` and the autostart commands need the Tauri app handle and have no endpoint route. The six server-connection commands are purely local store operations (connection rows and project references in the desktop's own store); no server call runs from Rust, and the crate gains no HTTP client.
- `deep_link.rs`: authoritative parser, validator, ingress buffer, resolver, and canonical URL builder for `worktreeview://` deep links. `PendingDeepLink` holds cold-start CLI/OS URLs and warm-start single-instance bursts until the webview drains them via `take_pending_deep_link`, after which warm arrivals emit `deep-link-received` with a monotonic event ID. `resolve_deep_link` validates untrusted URLs in Rust, resolves local repositories, worktrees, retrospected surfaces, and store IDs without running Git or SSH on unregistered paths, resolves `server=` targets purely against the local SQLite `server_connections` and `server_projects` rows (no HTTP client in Rust), and returns typed confirmation or fetch-recovery payloads when a local path is unregistered or a ref is unfetched. The same module builds canonical Markdown-safe `worktreeview://` URLs for desktop MCP and JSON-RPC responses (omitted on headless `worktreeview-server`).
- `agents.rs`: the token store: per-agent tokens as table rows with only
  their SHA-256 hex hash persisted. Secrets carry a `wv` prefix followed
  by 32 random bytes hex, generated once at creation and never stored or
  logged; authentication
  hashes the presented secret and matches a non-revoked row, recording a
  last-used timestamp. Deletion is immediate and refuses the current
  default token, which the listener's startup path provisions fresh
  per listener start, boot or restart (deleting the previous default in
  the same transaction) and publishes only through the config file.
- `identity.rs`: the server's named human accounts and their bearer
  tokens: `users` and `user_tokens` rows that reuse the agent token
  secret mechanism (same generation, hashing, and verify path). Exactly
  the first created user is admin: `create_first_admin_in_pool`
  bootstraps that admin and their initial token in one transaction and
  refuses once any user exists, which is the no-open-registration gate;
  the `worktreeview-server create-admin <name>` subcommand drives it and
  prints the token exactly once. The admin API rides this module:
  `create_user_in_pool` registers a member with a first token (printed
  once), `delete_user_in_pool` cascades tokens and refuses to remove the
  last admin, `list_user_tokens_in_pool` / `create_user_token_in_pool` /
  `delete_user_token_in_pool` cover the rotation and revocation lifecycle,
  and `verify_user_token_in_pool` is the human half of the transport's
  bearer resolution. User deletion cascades their tokens while authored
  history stays behind as attribution; created-token values redact their
  secret through `Debug` while serialization carries it to the creating
  client for the one display.
- `git/exec.rs`: spawns Git with explicit argument arrays, bounded output
  (16 MiB per stream), a deadline (30 seconds for local probes, 300 for the
  fetch the refresh action runs), and kill-on-drop cancellation.
  Repository-scoped runs share one hardened builder; no-index diffs get
  their own isolated stdin command.
- `git/remote.rs`: the remote runner for SSH-hosted projects. Remote
  identities are canonical `user@host:path` strings (a non-default port
  renders as `ssh://[user@]host:port/path` and accepts `~/...` home
  paths as `ssh://[user@]host:port/~/...`; IPv6 literals are strictly
  validated and stay bracketed in the stored identity while `ssh`
  receives the unbracketed destination), parsed and normalized in Rust;
  adding a remote project resolves `~/...` and relative paths to the
  host's absolute work-tree path before storing. One allowlist choke
  point decides which git argv may run on the host, mirroring the local
  read-only plumbing set; anything not matched is refused with a typed
  error. Spawns go to the user's own `ssh` (inheriting its config,
  agent, and ProxyJump) with explicit argument arrays (`-T`,
  `BatchMode=yes`, and `--` before the destination so passphrase and
  host-key prompts fail fast with actionable errors pointing at
  ssh-agent and host-key acceptance), bounded output, deadlines sized to
  include connection setup, and kill-on-drop. Every repo- or
  user-derived argv slot passes one tested POSIX shell-quoting helper
  before entering a composed command; sentinel-framed fragments let one
  ssh invocation carry several commands with per-fragment exit codes
  (consumed by the batched remote reads), and remote `check-attr`
  queries stream NUL-delimited paths over piped stdin with framed
  stdout. ControlMaster multiplexing options are built behind a
  non-Windows gate (Windows OpenSSH has no ControlMaster) using a
  private `0700` socket directory and a short `ControlPath` capped at
  85 bytes with `%%` escaping.
- `git/validate.rs`: path, ref, scope, and flag-combination validation, plus
  repository classification through `git rev-parse --is-inside-work-tree`.
- `git/filters.rs`: detects configured clean and process filters and
  neutralizes them so review data never executes repository-defined
  filters.
- `git/parse.rs`: parses Git porcelain output (name-status, numstat,
  commits, branch records, worktrees, untracked paths) into typed domain
  structs.
- `overview.rs`: assembles the project page's branch inventory from one
  `for-each-ref refs/heads refs/remotes` pass (per-branch head,
  last-commit identity, upstream and its ahead/behind track), the origin
  URL, and a bounded ahead/behind fallback against the default branch for
  local worktree branches without an upstream. Remote-tracking branches
  ride the same pass and skip the fallback probe.
- `portal.rs`: the Pulse portal's store-backed listing of review
  identities. `list_portal_reviews_in_pool` lists every identity carrying
  a review request or any comment/submission activity (including settled
  and request-less ones) as one row per identity with the backend-owned
  state classification (open, settled, stale from the attention queue's
  changed-since-review comparison, or no request), the identity's
  unresolved severity counts, and last-activity ordering under a fixed
  row cap; the optional text needle matches as an ASCII-case-insensitive
  substring. No Git runs on the path.
- `review.rs`: assembles review data (changed files, patches, commits,
  refs) from Git results, plus the new-side file content that context
  expansion and the full-file view render (worktree read or blob at a rev,
  bounded and binary-sniffed like patches).
- `reviews.rs`: owns the comment substrate: review identity
  resolve-or-create, comment storage and threads, write-time anchor hash
  (FNV-1a over marker-free line content) and snippet capture, and the
  drift matcher. `match_comment_anchors` is one batched command that takes
  the loaded file's parsed lines and returns per-comment statuses
  (current, moved with the nearest re-anchored line, outdated); the
  frontend only maps display sides to logical sides and places the
  results. Anchor-shape validation lives here and is authoritative for
  the package. Every mutating comment operation takes an explicit actor
  carrying a display name (`Human(name)` for the human IPC commands and
  the command API's authenticated user, `Agent(identity)` at the
  endpoint), and ownership is enforced exactly here in one site: any human
  may edit or delete any comment (human-authored or agent-authored; the
  team's all-members-equal decision), while an agent edits or deletes only
  comments carrying its own `author_token_id`; replies and resolve toggles
  are open to any actor. It
  also owns the submission
  ingest: one `ingest_submission_in_pool` validates schema, vocabulary,
  and size caps against the [client contract](agent-submissions.md),
  reuses the anchor validator, stores sections as sent, and materializes
  findings as agent comments with severity, submission reference, and the
  calling token's ownership in one transaction. `list_submissions`
  returns stored sections as typed entries, never raw JSON.
- `dispatch.rs`: the human command API: one dispatch table serving the typed command surface over uniform `POST /api/<command>` routes for authenticated human actors. Coverage is classified once from the IPC surface: 36 of the 66 commands ride HTTP (33 straight routes any member may call, 3 admin-only agent-token routes), alongside 6 admin-only user/user-token management routes over `identity.rs` that are not IPC commands. Of the rest, 17 are excluded with recorded reasons, from client-local preferences and viewer-local server connections to desktop-only OS and SSH actions (`open_remote_repo` is a desktop affordance and the server reviews repositories on their own disks), and 13 stay off HTTP: 12 are desktop app operations (updates, start-at-login, agent-skill install, `open_url`, `take_pending_deep_link`, `resolve_deep_link`) and `list_canvas_docs` is served on the MCP face; the module doc is the classification of record. Route bodies are JSON objects in the webview's camelCase argument convention, results serialize exactly as IPC returns them, and command errors keep the IPC `{code, message}` shape at HTTP 400; transport-level refusals are 401 `unauthorized`, 403 `forbidden`, and 400 `invalid_arguments` in the same shape.
- `events.rs`: owns the activity-log SQL: `record_event` takes the
  caller's executor (connection or transaction) so an event commits with
  the mutation it narrates, and `list_events_in_pool` serves both order
  directions under a fixed row cap with the `since_id` cursor and
  `repo_path` filters. Mutation modules call it from their own production
  mutation functions; no emission lives in a handler layer or announce
  sink.
- `requests.rs`: the review-request store and lifecycle engine over the
  `review_requests` table: strict schema validation (note cap, lens
  vocabulary, reviewer token names, 1-3 round budget), the state machine
  with sticky verdicts (the first blocking verdict in a round wins and
  only the requester's re-request resets it) and full human parity (the
  human actor performs any reviewer transition, never gated by a request's
  named reviewers list), same-requester dedup on (identity, requester,
  head), and the round budget whose exhaustion leaves the request for the
  human. The P0/P1 blocking definition lives once here as a constant: the
  submission ingest computes its observation flag from it, while the
  attention and triage queries restate `P0`/`P1` inline in SQL (same
  vocabulary, two spellings). A submission observed through the ingest
  implicitly claims open requests on the identity and applies the
  verdict, except the requester's own submissions, which never settle
  their own request; a submitter's token id gates that check. Status
  transitions carry their status precondition in the UPDATE, so racing
  writers resolve first-writer-wins. Mutations announce through the
  injected `RequestChangeSink` exactly once per successful mutation.
- `transport.rs`: the agent endpoint, the app's one inbound network
  surface. A `TcpListener` binds the address and port configured in
  Settings (loopback `127.0.0.1:9888` by default) inside the app process;
  a bind failure is a normal condition that updates a shared status
  handle the `get_mcp_status` command reads and the Settings Agent API
  section shows, never a startup failure, and it writes no config
  file or default token for a dead endpoint. The process is resident:
  closing the last window hides it to the tray (the tray menu's Quit is
  the in-app exit, alongside the standard macOS app-menu Quit) so the
  endpoint outlives the UI, and the
  single-instance plugin forwards a second launch to the running process
  (dev builds carry a distinct identifier via the dev config overlay, so
  a dev checkout and the installed release register separately); exactly
  one process owns the endpoint. Bearer authentication is
  evaluated only here, once per request: the presented secret is hashed
  and matched against `agent_tokens` first, then `user_tokens`, so every
  request resolves to exactly one actor kind and the resolved identity
  flows into every handler. The faces split by actor kind after that one
  evaluation: the JSON-RPC and MCP faces require agent tokens (a human
  token there gets the unchanged 401/-32001 refusal), the command API's
  `POST /api/<command>` routes require human tokens (an agent token is
  refused), and SSE accepts both kinds. Requests and
  responses use axum's HTTP semantics over a raw tokio connection loop
  whose request heads are parsed with httparse (hyper's own parser);
  hyper's h1 connection layer is bypassed because it does not deliver
  responses on the current Windows host (upstream-report candidate). It
  owns transport concerns only: bearer auth, JSON-RPC 2.0 framing with
  the documented error-code matrix, the command API's route gate
  (dispatching in `dispatch.rs`), bearer authentication before reading
  request bodies, bounded `Transfer-Encoding: chunked` framing, and a
  coarse 3 MiB pre-parse body guard. Connections are served concurrently,
  one task each on the listener's runtime, capped at 128 total connections
  (with a 64-connection sub-limit for SSE streams so long-lived subscribers
  cannot starve RPC or command-API traffic); heads are capped at 64 KiB and
  64 headers, each I/O phase carries a 30 s stall limit, and handler
  execution carries a 420 s ceiling (above the 360 s sequential remote
  probe and fetch budgets). On
  the server (`server.rs`), `GET /events` answers under the same bearer
  evaluation (with reflected CORS headers on 401 responses for webview
  origins) with the push events as server-sent events, fanned out through
  a broadcast channel the injected sinks feed; each SSE write carries a
  bounded 30 s write timeout with 15 s keepalive comments so stalled
  subscribers are cut cleanly, and the desktop listener, whose sinks feed
  the webview instead, keeps its generic answer for the path. The methods
  `post_review`, `refresh_repo`, and `announce_review` delegate to the
  shared implementations (`ingest_submission_in_pool`, `refresh_repo`,
  `announce_review_in_pool`) with the authenticated actor; after a
  successful ingest the endpoint pushes a `submission-received` event,
  after a successful refresh (including the no-remote no-op, which the
  shared path announces) or repository open (`add_repo` on MCP or
  `open_repo` on `dispatch.rs`) a `project-refreshed` event, and after each
  successful comment mutation on either the MCP face or the human command
  API (`dispatch.rs`) a `comment-changed` event, all via injected sinks so
  the handler matrix is testable without an app; the webview
  never listens on a socket. On a successful bind the startup path
  provisions the default token and writes the config file;
  exit shutdown is best-effort and removes the file only when still
  owned. A stale config file may be left behind; clients tolerate
  that by re-reading the file when their token is refused. The
  `restart_mcp` command (the Settings Agent API Restart action) stops
  the running listener and waits for its thread, freeing the socket,
  then binds a fresh one from the settings as persisted right now
  through the same start path and the same shared status handle; the
  default token renews on every start.
- `server.rs`: the headless server face behind the `worktreeview-server`
  bin (a launcher; the desktop `run()` is never on its path). It
  resolves its own home (`~/.worktreeview-server/`, relocated by
  `WORKTREEVIEW_SERVER_HOME` or `--home`), opens `worktreeview-server.sqlite3`
  there under the same migrations, wires the four push sinks to a
  `tokio::sync::broadcast` channel where the desktop wires them to the
  webview, and starts the listener through the same start path with a
  loopback default of `127.0.0.1:9890`; a bind failure is fatal and
  exits nonzero with the reason, since a headless server has nothing
  else to do. Deployment and operations live in [server.md](server.md).
- `cache.rs`: SQLite-backed history cache for commit pages, repo-scoped
  commit decorations (`log_pages.commit_refs`), and ancestry marks,
  keyed by resolved SHAs for both local and remote projects; writes
  commit transactionally and keep shared `commits` rows immutable.
- `retrospection.rs`: records reviewed worktree and branch identities
  (last resolved head, last-seen time) at open time and lists surfaces that
  have disappeared from the live worktree and ref inventory. It also owns
  per-surface pins: pinning a recorded surface updates its row in place,
  and pinning a never-reviewed surface validates branch refs against
  `refs/heads/` and `refs/remotes/` (excluding `/HEAD`), resolves with
  `^{commit}` using matching local and remote error classification, and
  writes through a conflict-safe upsert so concurrent opens keep review
  origin. Startup normalization also strips Windows verbatim `\\?\`
  prefixes from local worktree keys during repo re-keying and an
  idempotent startup sweep.
- `store.rs`: SQLite persistence (sqlx) for repositories, pins, settings,
  remote project rows (the canonical identity string plus a `remote`
  marker, that POSIX identity never canonicalized locally), and the
  desktop's server connections (`server_connections` rows holding
  the configured URL, optional label, and the account's bearer token;
  `server_projects` rows holding one project reference per connection,
  keyed on the path on the server host, with a local presentation pin),
  plus path canonicalization and normalization of stored Windows verbatim
  paths. Migrations live in `src-tauri/migrations`.
- `skill_targets.rs`: installs the bundled agent skill into agents' skill
  directories under the user profile (the shared `~/.agents/skills/` and
  Claude Code's `~/.claude/skills/`; a folder only counts once the agent
  app created it). Detection and staleness are pure content comparisons
  against the embedded bundle, and installs write only the target's own
  `worktreeview` folder on the user's explicit click; this is the app's
  one write surface outside its home. The companion `set_skill_prompt`
  command records the dismissed prompt state under the same sole-writer
  rule as the activity watermark.
- `updates.rs`: the user-driven updater over `tauri-plugin-updater`
  (EdDSA-signed artifacts from the GitHub releases endpoint). One check
  flow serves both surfaces, the Settings About row (which mirrors the
  `update-status` event) and a tray menu item (which reports through
  dialogs); checks only run on request, downloads install in place, and
  Store/MSIX installs are detected and left to the Store.

## Git as the semantic authority

The native Git CLI is the only Git engine; there is no libgit2. The CLI
matches each user's installed Git exactly (repo formats, ref semantics,
diff behavior), streams output that can be bounded and cancelled, and keeps
Git crashes in a child process instead of the app. Queries use stable
porcelain formats, and invocations whose stderr or porcelain stdout is
machine-parsed pin the locale to C.

## Frontend (`src/`)

A flat React + Vite app: `App.tsx` (shell, project overview, state and
effects, the agent submission arrival cue and endpoint event listeners:
`submission-received` queues the arrival cue, `comment-changed` refetches
the loaded review's comments when the change names it, and
`project-refreshed` re-lists the open repository's surfaces; the same
four handler paths are fed per connection by the webview's server event
streams; the shell also drains cold-start deep links via
`take_pending_deep_link`, subscribes to warm-start `deep-link-received`
events, renders inline missing-repo confirmation and missing-ref fetch
recovery banners, and renders the skill-install prompt from the
`skillTargets.ts` target-state helper),
`deepLink.ts` (mirrors the Rust deep-link IPC types, builds synchronous
Markdown-safe canonical `worktreeview://` URLs for Copy link buttons,
maps portal deep-link filters, and deduplicates monotonic deep-link event
IDs),
`remote.ts` (the one dispatch seam: an invoke-shaped `call` that routes a
command to the local backend or, for a server-backed repo path resolved
from the local `server_projects` rows, to that server's command API with
its bearer token; global Pulse listings fan out over every source and
merge client-side, with thread and activity rows carrying the owning
connection id so id-keyed detail opens land on the right backend; the
same module holds the fetch-stream SSE reader that keeps one
authenticated event stream per connection with backoff reconnects), and
`format.ts` (shared formatting and error-message helpers),
`ui.tsx` (shared widgets: copy button, empty state, pager, brand mark,
top bar), `review.tsx` (the review surface: review view, changed-file
tree and diff panes, ref picker, review request bar and forms),
`history.tsx` (the commit-history quick look),
`settings.tsx`,
`diff.ts` (diff presentation helpers),
`highlight.ts` (progressive diff token highlighting over Shiki),
`navigation.ts` (back and forward review history), `reviewPresets.ts`
(review base and worktree scope preset helpers), `surfaces.ts` (surface
pin and archive helpers), `comments.ts` (comment mirror types and
logical-side helpers) with `comments.tsx` (comment hook, stream panel,
and inline composers), `canvas.ts` (submission mirror types and section
view mapping) with `canvas.tsx` (section cards, the sandboxed html block,
and the reviews strip), and `markdown.tsx` rendering comment bodies through
`react-markdown` with `rehype-sanitize`'s default schema extended to
allow `worktreeview:` links (`markdown-schema.ts` keeps the schema
constant unit-testable) so in-app `worktreeview://` links route directly
into `resolve_deep_link`. Unit tests for the utilities run with
`npm run test:unit`.

## Persistence

SQLite stores repositories, pin order, settings, retrospected surface
identities, review sessions with their comments and agent submissions,
review requests, the server's named human accounts and their bearer
tokens, plus a commit history cache shared by local and remote projects:
for named refs, `list_commits` resolves the start ref with one fresh
`git rev-parse`, then serves log pages and default-base ancestry marks
from the cache when the resolved SHAs match what was fetched before;
for literal SHAs, warm cache hits are served without spawning Git when
no comparison is requested or the comparison's ancestry marks are
already cached, while misses resolve via `git rev-parse` and fetch via
`git log`. Pages key on
`(repo_path, start_sha, against_sha, skip, limit)` and store repo-scoped
decorations in `log_pages.commit_refs`, while shared `commits` rows stay
immutable content-addressed metadata keyed by SHA and ancestry marks key
on `(commit_sha, against_sha)`; a branch move changes the resolved SHA,
so stale pages are never served. Cache writes commit transactionally and
remain best-effort, never failing an open.

Reviews key on `(repo_path, base_sha, target_key, target_kind)` where the
SHAs are resolved (the worktree path for live worktree targets), so a moved
branch naturally starts a new comment session. Comments reference their
review, optionally a parent comment (one root plus flat replies), and
optionally a file or logical line range; line comments carry the write-time
anchor hash and bounded snippet that drift detection needs later.
Submissions reference their review and store the agent identity and their
sections as JSON; findings are never stored separately, they are comment
rows authored by the agent with a severity and a submission reference.
Comments may carry an `author_token_id` naming the agent token that owns
them. All three tables cascade from the `repos` row, as do the older
repo-scoped caches. Review requests key on the same review identity and
cascade from the `repos` row too; their requester token reference is set
null when the token is deleted, which makes the request human-keyed from
then on. The schema is one consolidated `0001` migration plus
append-only additive migrations (`0002` adds the `agent_tokens` table and
comment ownership; `0003` adds review requests; `0004` adds the `events`
table; `0005` rebuilds it with an extended kind vocabulary; `0006` marks
remote project rows; `0007` adds the `users` and `user_tokens` tables;
`0008` adds the desktop's `server_connections` and `server_projects`
tables; `0009` adds `comments.kind` for canvas document slugs; `0010`
adds `repo_default_base` for per-project base branch overrides; `0011`
adds a partial unique index on live `agent_tokens.name`; `0012` adds
`log_pages.commit_refs` for repo-scoped commit decorations and clears
legacy decorations from shared `commits` rows); migration
divergence handling is described at the end of this section.

The `events` table is the append-only activity log: every review-relevant
mutation (request lifecycle, submission delivery, comment posts and
resolutions, surface head moves, repository registrations) writes one row
at the shared store-layer mutation function, so human IPC, command API,
and agent endpoint paths narrate identically and emission never sits in a
handler layer. Rows carry the review identity when one exists (nullable
`base_sha`/`target_key`/`target_kind`, `request_id`, `comment_id`), the
actor (`actor_kind`/`actor_name`; human actions carry the acting
account's display name), a short human-readable `summary`, and
a closed `kind` vocabulary enforced by CHECK. `repo_path` carries no
foreign key by design: removing a repository cascades its reviews and
requests but the event narration survives in the activity feed. Events
are never deleted or rewritten (no edit or deletion kinds exist), there
is no backfill (the feed starts when emission activates), and retention
is deferred until volume demands it.

Retrospected surfaces key on `(repo_path, kind, identity_key)` and carry the
recorded label, head, pin state, and row origin (`review` for recorded
opens, `pin` for surfaces created by pinning). The repo-scoped tables
(`log_pages`, `retrospected_surfaces`) declare
`REFERENCES repos(path) ON DELETE CASCADE`, so deleting a repo's row prunes
its cached pages and surface rows automatically; the shared `commits` and
`ancestry_marks` content is keyed by SHA and is never cascaded. Pruning is a
store-level property: the remove-project flow (`remove_repo`) deletes the
registry row and the cascade prunes that repo's cache and retrospection
rows; nothing on disk is touched.

Opening a worktree's or branch's history (or its review) records the
surface's identity and resolved head in `retrospected_surfaces`; recording
runs only after the ref resolves, so only surfaces that exist get recorded,
and it never records raw-SHA, tag, or rev-expression opens. `list_surfaces`
compares recorded identities against the live `worktree list` and
`for-each-ref` inventory on every call and reports surfaces that are no
longer present; nothing about the live inventory is cached. A gone surface's
history reopens from the cache, or re-derives from Git while the objects
exist; when Git can no longer resolve a recorded head, `commit_page`
degrades to `content_unavailable` instead of evicting anything.
Migration handling is non-destructive: when the embedded migration set
diverges from a store (as after the 0.0.1 consolidation), startup moves the
store files to `worktreeview.sqlite3.bak`, overwriting any previous backup,
and rebuilds the store; a store recording a migration version the running
binary does not know also keeps its files untouched, but startup asks
whether to set it aside as the same backup and rebuild, or to quit so the
app can be updated instead. Everything lives in one app home under the
user profile, `~/.worktreeview/` (the store, `config.json` carrying
the endpoint's `{port, token}`, and the published agent skill under
`skills/worktreeview/`, embedded in the binary and refreshed on every
launch so the copy always matches the running app), so agents and
the Settings UI find it at the same documented path on every OS. Debug
builds (`npm run dev`) use `~/.worktreeview-dev/` instead and keep their
own store per checkout, named from the checkout's target directory
(`worktreeview-dev-<label>-<hash>.sqlite3`); installed releases use
`worktreeview.sqlite3`, and the separate home pairs each channel's
registration the same way unless a `WORKTREEVIEW_DATA_DIR` or `--home`
override points both channels at the same directory.
`WORKTREEVIEW_DATA_DIR` or a `--home <dir>` launch argument relocates the
home. A first run after an upgrade copies the store once from the old
per-OS app data directory, leaving it as a backup. Migrations are
append-only
(CONTRIBUTING.md), so divergence is not expected on normal upgrades; desktop
e2e containers rebuild their database on every run. The suite's
remote-project spec exercises the full remote path against a throwaway
sshd on loopback inside the container, with the fixture's keys and
repositories under the per-run fixture root. Review flows remain
read-only; the refresh action's fetch is the one Git write, and it touches
remote-tracking refs only. Comment and submission data lives only in the
app store, so a set-aside backup retains it. See
[safety-model.md](safety-model.md).
