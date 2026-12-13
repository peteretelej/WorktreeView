# Agent submissions

Agents collaborate with WorktreeView over one loopback listener with two
faces: the stateless MCP face at `/mcp` (discovery, reads, comment
collaboration, review requests, refresh ping) and the raw JSON-RPC face
at `/` for delivering review submissions. This page is the client
contract for both: the submission schema, the delivery transport
(authentication, discovery file, the `post_review`, `refresh_repo`, and
`announce_review` methods, arrival cue), and the MCP endpoint with its
tool surface.

## Submission schema

A submission is a JSON object against a review identity. Unknown fields are
rejected anywhere in the payload (strict schema).

| Field | Type | Rules |
| --- | --- | --- |
| `agent_name` | string | required, non-empty, at most 200 characters |
| `agent_model` | string | required, non-empty, at most 200 characters |
| `command_context` | string or null | optional, at most 500 characters |
| `sections` | array | at most 32 entries, see [Sections](#sections) |
| `findings` | array | at most 200 entries, see [Findings](#findings) |

Size caps: the whole serialized payload is at most 2 MiB; any `html`
section body is at most 1 MiB; every other section body and every finding
body is at most 256 KiB. The ingest cap is authoritative: the transport
adds only a coarser pre-parse guard, so a submission accepted here is never
size-rejected by the transport.

## Sections

A section is `{ "kind": string, "title": string, "body": string }`. The
kind vocabulary is app-owned; the body carries the content.

- `brief`, `walkthrough`, `notes`: markdown bodies, rendered through the
  app's sanitized markdown renderer (GFM extensions such as tables, task
  lists, and strikethrough render; scripts and raw HTML never reach the
  DOM).
- `html`: static client HTML, rendered in a sandboxed iframe with
  `sandbox=""`, `referrerPolicy="no-referrer"`, and a prepended strict
  Content Security Policy (`default-src 'none'; style-src 'unsafe-inline';
  img-src data:; font-src data:; connect-src 'none'; form-action 'none';
  base-uri 'none'`). The sandbox and CSP allow inline styles plus `data:`
  images and fonts while denying scripts, forms, base-URI overrides, and
  network connections. The frame is visibly badged as client content.
- Any other kind: stored as sent and rendered through the same safe
  generic card under its raw kind label. Unknown kinds are never rejected;
  they keep submissions forward-compatible.

## Findings

A finding is `{ "title": string, "body": string, "file": string?, "start":
integer?, "end": integer?, "priority": string }`. The title is required
(non-empty, at most 500 characters) and validated as part of the schema;
the stored comment body is the finding body. The priority must be `P0`,
`P1`, `P2`, or `P3` and becomes the comment's severity label.

Findings do not duplicate into a separate store: each one materializes as
an ordinary comment authored by the agent (name and model from the
submission), tagged with its priority and a reference to the submission,
in the review's merged comment stream. Ingested findings are also
attributed to the calling token, so the agent owns its comments: only
that token (or a human) can later edit or delete them. The submission's
`agent_name` stays the display name; it is not tied to the token.

Anchors mirror human comments:

- no `file`: review-level;
- `file` without `start`: file-level;
- `file` with `start` (and optional `end`): line-anchored. Findings carry
  no side field: line anchors are always the RIGHT (new) side.

A malformed anchor (a line number without a file, an end before its start,
a line 0) is rejected.

## Rejection

The ingest validates schema, vocabulary, and caps before writing anything,
and the submission plus all finding comments commit atomically. Violations
are rejected with one of two error codes:

- `invalid_submission`: any submission-shape violation (unknown field,
  missing or empty required string, cap breach, unknown priority,
  malformed anchor);
- `unknown_review_target`: the `repo_path` has no row in the store, so
  there is no review to attach to.

## Rendering

The review surface lists each submission in a reviews strip as an
expandable agent card (name, model, timestamp, command context) holding
its section cards. Finding comments render inline and in the stream like
human comments, with their P0-P3 severity badge; the author filter
separates agent authors.

## Delivery

Agents deliver submissions over JSON-RPC 2.0 to an HTTP endpoint served
inside the WorktreeView process. The listener binds the address and port
configured in the Settings Agent API section (loopback `127.0.0.1:9888`
by default) at app start, and again whenever the endpoint is restarted
from that section; nothing is reachable from outside the
machine unless the listen address is changed there. A bind failure, such
as a port already in use, never blocks app startup: the Settings section
shows the error and no config file is written. One caveat on
restarting with an unchanged port: connections the endpoint closed
recently can keep the port busy for a while after activity (up to a
couple of minutes depending on the platform), so an immediate same-port
restart can report a bind error; waiting a little, or restarting onto a
different port, succeeds.
Transport internals
(HTTP semantics, head and body caps, the hyper h1 bypass) are described
in [architecture.md](architecture.md).

### Authentication

Every request carries `Authorization: Bearer <token>`. Tokens are
per-agent rows minted in the Settings Agent API section (see
[connect-an-agent.md](connect-an-agent.md) for the setup flow): the
secret carries a `wv` prefix followed by 32 random bytes hex-encoded,
shown once at creation, and only
its SHA-256 hash is stored. A token's activity is recorded as a last-used timestamp,
so agent calls are attributable. Deleting a token refuses it immediately;
the endpoint answers a missing, wrong, or deleted secret identically, and
comments the token authored stay visible as history but can no longer be
mutated by any agent.

One designated default token is provisioned fresh at every listener
start, an app start or a restart from Settings (exactly like the per-boot
secret this token model replaced): its secret
goes only into the config file, so zero-config discovery clients keep
working across restarts without any secret persisting. The built-in default token
cannot be deleted; it renews at the next start, replacing the previous
default. Named tokens persist across restarts.

### Discovery

After a successful bind the app writes `config.json` into its app home
(`~/.worktreeview/` on every OS; `~` is the user profile, launch with
`--home <dir>` or set `WORKTREEVIEW_DATA_DIR` to relocate it; dev
builds use `~/.worktreeview-dev/`):

```json
{ "port": 54321, "token": "wv<64 lowercase hex chars>" }
```

The token is the current listener's default agent token: a `wv` prefix
followed by 32 random bytes hex-encoded, generated fresh per listener
start and never persisted
across restarts. When the endpoint is disabled in Settings, or its bind
fails,
no config file is written or refreshed. Debug builds use the separate dev
home, so with default homes a dev instance and an installed
release never claim each other's registration (a shared `--home` or
`WORKTREEVIEW_DATA_DIR` override removes that separation). Clients read the config
file on startup and re-read it whenever the endpoint refuses their token.
Parallel dev instances (separate worktree checkouts) share that dev
config file and the last-started instance owns it, so a submission can
land in a different checkout's instance; per-checkout isolation of the
registration is not part of this contract yet.

### Calling post_review

POST to `http://127.0.0.1:<port>/` with an `Authorization: Bearer <token>`
header and a JSON-RPC 2.0 request whose `params` combine the review
identity fields with the submission schema above:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "post_review",
  "params": {
    "repo_path": "/repos/demo",
    "base_sha": "3f2a...",
    "target_key": "/repos/demo",
    "target_kind": "worktree",
    "agent_name": "my-agent",
    "agent_model": "model-id",
    "command_context": null,
    "sections": [{ "kind": "brief", "title": "Summary", "body": "All good." }],
    "findings": []
  }
}
```

`target_kind` is `"worktree"` (`target_key` is then the worktree path) or
`"head"` (`target_key` is then the resolved target SHA). `base_sha` is the
resolved base the review keys on, or the literal `empty-tree` for
all-files reviews; a computed empty-tree hash keys the same review as the
literal. Unknown fields are rejected anywhere in `params`, as in the
schema.

Delivery is synchronous: a successful response returns the submission id
after the submission and its finding comments are stored, and the app
announces the arrival with a visible cue naming the agent. On the desktop app, the response also carries an additive `"url"` field pointing at the review (`worktreeview://review?...`); headless `worktreeview-server` omits `"url"`.

```json
{ "jsonrpc": "2.0", "id": 1, "result": { "submission_id": 12, "url": "worktreeview://review?path=/repos/demo&base=3f2a..." } }
```

### Calling refresh_repo

The endpoint accepts a second method, `refresh_repo`: a ping that asks
the app to refresh one open repository's remote-tracking refs. The ping
reuses the app's own refresh path unchanged (remote-tracking refs only,
a 300 second deadline, bounded output) and the app owns the operation;
agents never drive Git themselves.

POST to the same URL with the same authorization header and strict
params: unknown fields are rejected.

```json
{ "jsonrpc": "2.0", "id": 2, "method": "refresh_repo", "params": { "repo_path": "/repos/demo" } }
```

`repo_path` must match an open repository exactly as the app displays it.
A successful fetch, including the no-remote no-op, answers:

```json
{ "jsonrpc": "2.0", "id": 2, "result": { "ok": true } }
```

A fetch failure (offline, rejected credentials) returns `-32603` with the
Git error message; an unknown `repo_path` returns `-32002`. The call is
attributable like any other request: it requires a valid token and its
use is recorded on the token row.

### Calling announce_review

The endpoint accepts a third method, `announce_review`: it records that
the calling agent is reviewing one review identity at a recorded head.
The request enters the lifecycle directly `in_review` with the calling
token as the requester, so a later `post_review` delivery settles it like
a claim would. Use it when a verbal ask (or your own open request) starts
your review; to pick up someone else's queue request, claim it through
the MCP face's `update_review_request` instead - announcing keys on your
own token and would stack a second open row beside another party's
pickup.

POST to the same URL with the same authorization header and strict
params: unknown fields are rejected.

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "announce_review",
  "params": {
    "repo_path": "/repos/demo",
    "base_sha": "3f2a...",
    "target_key": "/repos/demo",
    "target_kind": "worktree",
    "head_sha": "9c1b...",
    "note": "optional context for the review"
  }
}
```

`target_kind` is `"worktree"` (`target_key` is then the worktree path) or
`"head"` (`target_key` is then the resolved target SHA). `note` is
optional and capped at 2000 characters. Dedup follows the request rules
keyed on the calling token: the same head on your open request updates it
in place and moves it to `in_review`, the same head on a
`changes_requested` request is refused (`-32602`; record a new head and
re-request instead), and the same head on an `approved` request returns
that row unchanged. Your never-claimed request refreshes into `in_review`
under the announced head, so an announce is also a self-claim. A
successful announce answers the stored request row (with an additive `"url"` field on the desktop app; omitted on headless `worktreeview-server`):

```json
{
  "jsonrpc": "2.0", "id": 3,
  "result": { "request": { "id": 4, "status": "in_review", "head_sha": "9c1b...", "url": "worktreeview://request/4" } }
}
```

### Errors

Error responses carry `{ "code", "message" }`:

| Code | Meaning |
| --- | --- |
| `-32700` | the body is not valid JSON |
| `-32600` | the request is not JSON-RPC 2.0 |
| `-32601` | method other than `post_review`, `refresh_repo`, or `announce_review` |
| `-32602` | invalid params or submission-shape violation (store message passes through) |
| `-32603` | internal error, such as a storage or fetch failure |
| `-32001` | missing, wrong, or deleted bearer token |
| `-32002` | unknown review target: `repo_path` has no open repository |
| `-32003` | request body exceeds the 3 MiB transport guard |

HTTP status mirrors the transport-level outcomes: 401 for auth failures
and 413 for oversized bodies, both with a JSON-RPC body; 400 Bad Request
for malformed or conflicting `Content-Length` headers or requests combining
`Transfer-Encoding` and `Content-Length`, 501 Not Implemented for
unsupported transfer-codings, 405 for non-POST methods, 404 for unknown
paths, and 503 Service Unavailable on `GET /events` when SSE subscriber
capacity is full, all with short plain-text bodies. Bounded
`Transfer-Encoding: chunked` request bodies are decoded up to the 3 MiB
transport guard. All JSON-RPC-framed outcomes otherwise use 200.

### Size caps and stale tokens

The schema's ingest caps are authoritative; the transport adds only a
coarse 3 MiB pre-parse guard, so a schema-legal submission is never
transport-rejected. A 401 means the presented secret is missing, wrong,
or deleted. Discovery clients should first re-read the config file:
each boot or endpoint restart renews the default token, and another
instance may own the
registration. Agents using a named token paste a new one from the
Settings Agent API section; a deleted token stays refused.
Connection refusal simply means the app is not running.

## The MCP face at /mcp

The same listener serves a stateless MCP (Model Context Protocol) face at
`POST /mcp`: the full agent tool surface over the same shared
implementation the raw face uses. Authentication is the same single
listener evaluation (same bearer tokens, same config file, same
`401`/`-32001` shape); there is no second auth layer. The face implements
the stateless subset of the MCP `2026-07-28` revision plus the
legacy-client shim described under Stateless shape. It is validated
end-to-end with Codex 0.130; OpenCode 1.1.34 connects through the same
shim (its revision predates per-request `_meta` versions).

### Stateless shape

There is no session: every request is independent and nothing is stored
between requests. Tools requests carry their protocol version in params
`_meta`:

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "method": "tools/list",
  "params": {
    "_meta": { "io.modelcontextprotocol/protocolVersion": "2026-07-28" }
  }
}
```

The face supports `2026-07-28`. A request carrying any other explicit
version is refused with `-32022`; a missing `_meta` field is accepted and
treated as `2026-07-28` (clients on older revisions never send it).
Responses are JSON; the face offers no SSE stream and nothing subscribes
(`GET /mcp` answers `405`). Batching is not implemented: a batch request
(a JSON array body) answers with a single `-32600`.

Clients on pre-`2026-07-28` revisions negotiate a session at connect
time; the face answers the handshake statelessly so they can proceed:

- `initialize` answers
  `{ "protocolVersion", "capabilities": { "tools": {} }, "serverInfo" }`.
  A requested `params.protocolVersion` that is a well-formed revision
  string (for example `2024-11-05`, `2025-06-18`, or `2025-11-25`) is
  echoed; an absent or malformed one gets `2026-07-28`. No session id is
  issued.
- `ping` answers the standard empty result `{}`.
- Any notification (a request without an `id`) answers HTTP `202` with an
  empty body and no JSON-RPC response.

### server/discover

`server/discover` is the version probe; it needs no `_meta` version and
answers with what the face supports:

```json
{
  "jsonrpc": "2.0", "id": 1,
  "result": {
    "protocolVersions": ["2026-07-28"],
    "capabilities": { "tools": {} },
    "serverInfo": { "name": "worktreeview", "version": "0.1.0" }
  }
}
```

### tools/list

`tools/list` returns the static tool catalog in deterministic order
(reads, writes, action). Each descriptor carries `name`, `description`,
`inputSchema` (JSON Schema), and the cache fields `ttlMs` (3600000) and
`"cacheScope": "private"`: the tool set is static per boot, so a generous
client-side cache is honest.

### tools/call

`tools/call` takes `{ "name", "arguments" }` and answers a complete
result whose `content` carries the JSON payload as text:

```json
{
  "jsonrpc": "2.0", "id": 2,
  "result": {
    "resultType": "complete",
    "isError": false,
    "content": [{ "type": "text", "text": "[{\"path\": \"/repos/demo\"}]" }],
    "_meta": {
      "io.modelcontextprotocol/serverInfo": { "name": "worktreeview", "version": "0.1.0" }
    }
  }
}
```

Malformed calls never execute: an unknown tool or arguments that fail the
tool's schema answer `-32602`, and an unknown protocol method answers
`-32601`. Once a call executes, every failure is an `isError: true` result
with the failure message in `content`, never a JSON-RPC error: ownership
refusals, unknown repositories, and fetch failures are outcomes of the
call itself. Authentication never appears as a tool result; it stays at
the transport layer (HTTP 401, `-32001`).

### Tools

| Tool | Params (required bold) | Result payload | Execution failures |
| --- | --- | --- | --- |
| `list_repos` | none | array of repo rows: `path`, `name`, `created_at`, `last_opened_at`, `pinned_at` | - |
| `list_review_targets` | `repo_path` | `worktrees` (`path`, `branch`, `head`), `branches` and `remote_branches` (`ref_name`, `head`, `author`, `subject`, `commit_date`, `upstream`, `ahead`, `behind`, `merged`) | unknown repo |
| `list_comments` | `repo_path`, `base_sha`, `target_key`, `target_kind` | array of stored comments with anchor fields as stored (canvas documents carry their `kind` slug) | - |
| `list_submissions` | `repo_path`, `base_sha`, `target_key`, `target_kind` | array of stored submissions with typed `sections` | - |
| `list_canvas_docs` | `repo_path` | array of canvas documents: kind-marked root comments (`walkthrough`, `notes`, ...) newest first, each flattened with the pinned review identity (`base_sha`, `target_key`, `target_kind`) its references resolve against | unknown repo |
| `create_comment` | `repo_path`, `base_sha`, `target_key`, `target_kind`, `body`; optional `severity` (`P0`-`P3`), `author_model`, `file_path`, `side` (`LEFT`/`RIGHT`), `start_line`, `end_line`, `kind` | the stored comment | unknown repo; shape violations (empty body, bad severity, malformed anchor, invalid kind) |
| `reply_comment` | `parent_comment_id`, `body`; optional `author_model` | the stored reply | unknown comment; replying to a reply |
| `resolve_thread` | `root_comment_id`, `resolved` | the updated root comment | unknown comment; resolving a reply |
| `edit_own_comment` | `comment_id`, `body` | the updated comment | unknown comment; not your comment |
| `delete_own_comment` | `comment_id` | `{ "deleted": true }`; a root delete also removes its replies | unknown comment; not your comment |
| `add_repo` | `path` | the stored repo row; the open app's sidebar follows the announce | invalid path; not a Git repository |
| `request_review` | `repo_path`, `base_sha`, `target_key`, `target_kind`, `head_sha`; optional `note`, `lenses`, `reviewers`, `max_rounds` (an absent note is a general review ask) | the stored request row with a `requester` display | unknown repo; over-2000-character note; unknown or duplicate lens; unknown or duplicate reviewer; `max_rounds` outside 1-3; empty `head_sha`; same-head create against a `changes_requested` request |
| `announce_review` | `repo_path`, `base_sha`, `target_key`, `target_kind`, `head_sha`; optional `note` (no lenses, reviewers, or round budget: the announce is not an ask) | the stored request row with a `requester` display, entered `in_review` with your token as requester | unknown repo; over-2000-character note; empty `head_sha`; same-head announce against a `changes_requested` request |
| `list_review_requests` | optional `repo_path`, `status` | array of request rows plus derived `age_ms`, `comment_count`, `unresolved_finding_counts` (per severity), and `requester` | unknown `status` value |
| `update_review_request` | `id`, `action` (`claim`/`approve`/`request_changes`/`withdraw`/`re_request`); optional `note` and `head_sha`, both only with `re_request` (`head_sha` is required there) | the updated request row | unknown request id; actor-rule violations (claim gating, requester-only withdraw and re-request); round budget exhausted; `re_request` with the same `head_sha`; invalid refreshed `note` |
| `list_threads` | optional `repo_path`, `state` (`open`/`resolved`), `since` (epoch ms on last activity), `participant` (exact name) | array of thread groups, one per change (`repo_path`, `target_key`, `target_kind`, `change_label`, `open_count`), each with its thread rows: `root_comment_id`, `excerpt`, `severity`, `kind` (canvas-document slug when the root is one), `anchor`, `participants`, `reply_count`, `resolved_at`, `last_activity_at`, `head_moved` | unknown `state` value; unknown repo |
| `list_activity` | optional `since_id` (event-id cursor, default 0), `repo_path`, `limit` (default 100, capped) | `{ "events": [...], "next_cursor": <last answered id> }`, events ascending by id: each carries `id`, `repo_path`, `kind`, optional `base_sha`, `target_key`, `target_kind`, `request_id`, `comment_id`, `actor_kind` (`human`/`agent`), `actor_name`, a short human-readable `summary`, and `created_at` | unknown repo |
| `refresh_repo` | `repo_path` | `{ "ok": true }` | unknown repo; fetch failure |

Reads are find-only: a review identity with no comments yet answers an
empty array and never creates a review row. Writes accept exactly the
inputs the human app accepts: the same validators, the same caps, the same
anchor shapes (no `file` for review-level, `file` only for file-level,
`file` with `side` and `start_line` for line-level). Tool line anchors
carry no line content, so nothing is hashed at write time and drift
matching does not apply to them, exactly like ingested findings.
`list_comments` reports anchor data as stored; it does not recompute drift
against live Git (that runs only on the human review path). `list_threads`
follows the same rule: anchors and snippets are reported as stored, and
`head_moved` is only the store-level comparison of the identity's latest
request head against the surface's last recorded head, never a Git
recomputation. Omitting `state` answers open threads; group membership
keys on the change, so threads survive base changes.

### Deep-link URLs in desktop responses

When served by the local desktop app, MCP and JSON-RPC responses include an additive `"url": "worktreeview://..."` field that agents can paste into chat, notes, comments, or Canvas documents to open the target directly in WorktreeView:

| Method / Tool | Location & URL shape |
| --- | --- |
| `post_review` (JSON-RPC) | `result.url`: `worktreeview://review?path=...&base=...` (adds `&scope=committed` for `empty-tree` worktree reviews, or `&commit=<sha>` for `head` reviews) |
| `announce_review` (JSON-RPC and MCP) | `result.request.url` (JSON-RPC) / `url` (MCP): `worktreeview://request/<id>` |
| `request_review`, `list_review_requests`, `update_review_request` | `url` on every request row: `worktreeview://request/<id>` |
| `create_comment` | `url`: `worktreeview://canvas/<id>` when `kind` is set, else `worktreeview://thread/<id>` |
| `list_canvas_docs` | `url` on every document row: `worktreeview://canvas/<id>` |
| `list_threads` | `url` on every thread row: `worktreeview://thread/<root_comment_id>` |

Headless `worktreeview-server` omits `"url"` from all MCP and JSON-RPC responses so remote server numeric IDs cannot collide with local desktop SQLite IDs.

### Canvas documents

A comment created with a `kind` slug (1-32 lowercase letters, digits, or
inner dashes; e.g. `walkthrough`, `notes`) is a canvas document: the app
collects them per repository in the Canvas tab, rendered wide with
sanitized markdown, ```mermaid fences drawn as diagrams, and jump chips
for `path:line`, `path:start-end`, and `path:line@sha` references.
Documents are pinned: their references resolve against the review
identity they were posted with, so post a codebase tour against the
current head (`target_kind: "head"` with `base_sha` set to the empty
tree) and serve a moved-on codebase with a fresh document instead of
editing the old one. `list_canvas_docs` enumerates a repository's
documents newest first; replies on a document are ordinary comments.

### Review requests

Agents coordinate review pickups through four tools over the request
lifecycle: `request_review` asks for a review, `announce_review` records
that you are reviewing an identity at a head (the request enters
`in_review` under your token), `list_review_requests` reads the queue,
and `update_review_request` advances one request (claim, verdict,
withdraw, re-request). Every result row carries the review
identity, the stored fields (`status`, `note`, `lenses`, `reviewers`,
`max_rounds`, `round`, `head_sha`, timestamps), and a `requester` display
(the token name, or `human` for human-keyed rows). All tools follow the
shared envelope: unknown fields and malformed arguments are `-32602`
before anything executes, and every refusal below is an `isError` result
carrying the engine's message, never a JSON-RPC error.

The actor rules the tools enforce (the same engine the human app drives):

- `request_review` records your token as the requester and dedups per
  identity: the same head on your open request updates it in place, and
  optional fields you omit (note, lenses, reviewers, `max_rounds`) keep
  their stored values; the same head
  on a `changes_requested` request is
  refused (record a new head and `re_request` instead); the same head on
  an `approved` request returns that row unchanged. A new head on your
  never-claimed request refreshes it in place instead of stacking a
  duplicate pickup. `announce_review` follows the same ladder keyed on
  your token, with the entry state moved: the same head on your open
  request updates it in place and moves it to `in_review` without
  narrating, a never-claimed request refreshes into `in_review` under the
  announced head (an announce is also a self-claim), and a fresh announce
  inserts a row already `in_review` whose delivery settles like a claim's.
- Claiming is the only named-list gate: when `reviewers` names tokens,
  only those tokens can claim; when it is empty, any agent can claim the
  open pickup. Humans never claim; their verdict is the signal.
- Verdicts (`approve`, `request_changes`) are valid only while the
  request is in review, from any agent token or the human, and they are
  sticky within a round: later submissions cannot undo them; only the
  requester's `re_request` resets them.
- `withdraw` and `re_request` are requester-only for agents (a human can
  act on any request). `re_request` requires a `head_sha` different from
  the head that received the changes, increments the round, and may
  carry a replacement `note`. A re-request past the round budget (1-3,
  default 2) is refused: the request stays `changes_requested` at its
  cap and a human needs to take over.

Discovery is poll-based: the face has no subscriptions, so agents poll
`list_review_requests` on a sparse cadence, and calling it with no
filters is the attention feed: the cross-repo open queue (every status
except `approved` and `withdrawn`) with derived `age_ms`, `comment_count`,
and `unresolved_finding_counts` by severity, so one call answers "is
anything waiting on me and how badly". This tool with its status filter
remains the documented "has this been reviewed" path for agents (W2);
the human app mirrors it with the Reviews tab in Pulse, which is a
frontend surface over the same store and adds no agent tool. The running
app does not poll: it is pushed a `review-request-changed` event on every
successful request mutation, so the human sees agent actions live. That
event stays app-internal; the synchronous tool result remains the only
thing a client depends on.

### The activity cursor

`list_activity` is the bounded alternative to poll-everything: it answers
the review activity log as an append-only feed, ascending by event id.
Keep one cursor per client: pass the last event id you have seen as
`since_id`, and the answer is exactly the events you have not seen,
bounded by `limit`, with `next_cursor` to carry forward (your own cursor
when nothing is new, so an empty poll never moves it backward). Kinds
cover the request lifecycle (`request_created`, `request_claimed`,
`review_announced`, `request_verdict`, `request_re_requested`,
`request_withdrawn`),
deliveries (`submission_delivered`), comments (`comment_posted`,
`comment_replied`, `comment_resolved`, `comment_reopened`), and store
narration (`surface_head_moved`, `repo_added`), each attributed with
`actor_kind` and `actor_name` for both human and agent actions. The list
is closed: edits and deletions have no kind, so existing events keep
narrating and a replayed poll answers nothing new.

### Identity and ownership

Every MCP call is attributed to its bearer token: created comments record
the token's name and id. Registering a repository (`add_repo`) is the one
state-writing operation agents have; removing a repository stays a
human action in the UI. A write may also carry an optional self-reported
`author_model` label (at most 200 characters, whitespace-trimmed) that
renders next to the agent name, so one token can attribute comments to the
different models it runs ("codex (GPT Luna medium)"). The label is
display-only: it is never authenticated and never affects ownership. An agent edits and deletes only comments authored
through its own token; human comments and legacy comments with no owning
token are never agent-mutable. The refusal is an `isError` result carrying
"Only the agent token that authored a comment can edit or delete it."
Resolving or reopening a thread is visible and reversible, so any agent
may resolve any thread. Threads are one root plus flat replies: only a
root accepts a reply, and only a root can be resolved.

### Reactivity

The app keeps its own UI current when agents act. After a successful
comment mutation the running app refreshes the loaded review's comment
stream, so an agent's create, reply, resolve, edit, or delete becomes
visible to a human without a manual reload; after a completed
`refresh_repo` the open repository's surfaces re-list, so a
push-then-ping shows up the same way; and successful request mutations
reach the review header the same way. Tool comments render under the
token's agent name with the agent badge, like ingested findings, and the
stream's author filter separates them. This reactivity is app behavior,
not client-facing surface: there is no event stream or subscription for
agents, and the synchronous tool result remains the only thing a client
depends on.

### Conformance notes

- SEP-2243: the `Mcp-Method`/`Mcp-Name` request headers are required on
  Streamable HTTP POSTs by the spec, but they exist for intermediaries.
  This face routes from the JSON body and neither requires nor validates
  them; revisit only if a real client or intermediary is shown to require
  validation.
- The `initialize`/`ping`/notification answers exist only to let
  pre-2026-07-28 clients connect. The face still holds no sessions and
  issues no `Mcp-Session-Id`: a legacy client must tolerate stateless
  per-request connections and must not require an SSE stream (`GET`
  answers `405`).
- Connections are served concurrently up to bounded limits (128 total
  connections, with a 64-connection SSE sub-limit), with a 30 s per-phase
  I/O stall limit and a 420 s handler execution ceiling (above the 360 s
  worst-case sequential remote probe and fetch budget). Agents doing parallel work should still keep calls small
  and avoid tight poll loops.
- The endpoint binds the address and port configured in the Settings Agent
  API section (loopback `127.0.0.1:9888` by default); nothing is reachable
  from outside the machine unless the listen address is changed there.
