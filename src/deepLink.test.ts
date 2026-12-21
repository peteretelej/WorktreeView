import assert from "node:assert/strict";
import test from "node:test";
import {
  buildCanvasDeepLink,
  buildReviewDeepLink,
  buildThreadDeepLink,
  encodeDeepLinkValue,
  normalizeDeepLinkPath,
  portalFiltersFromDeepLink,
  portalLocationFromDeepLink,
  qualifyRemoteWorktreePath,
  serverQueryValue,
  shouldProcessDeepLinkEvent,
} from "./deepLink.ts";
import { DEFAULT_PORTAL_FILTERS } from "./navigation.ts";

test("encodeDeepLinkValue matches Rust shared canonical encoding vectors", () => {
  assert.equal(
    encodeDeepLinkValue(normalizeDeepLinkPath("C:\\My Repos (v2)\\app [1]|pipe")),
    "C:/My%20Repos%20%28v2%29/app%20%5B1%5D%7Cpipe",
  );
  assert.equal(encodeDeepLinkValue("feat/c++"), "feat/c%2B%2B");
  assert.equal(encodeDeepLinkValue("caf\u00E9"), "caf%C3%A9");
  assert.equal(encodeDeepLinkValue("a?b=c&d#e%f+g\"h<i"), "a%3Fb%3Dc%26d%23e%25f%2Bg%22h%3Ci");
  // POSIX literal backslashes stay intact and percent-encode as %5C; Windows verbatim drive prefixes strip cleanly.
  assert.equal(normalizeDeepLinkPath("/repos/team\\demo"), "/repos/team\\demo");
  assert.equal(encodeDeepLinkValue(normalizeDeepLinkPath("/repos/team\\demo")), "/repos/team%5Cdemo");
  assert.equal(normalizeDeepLinkPath("\\\\?\\C:\\Repos\\Demo"), "C:/Repos/Demo");
});

test("qualifyRemoteWorktreePath qualifies SSH remote worktrees while leaving local paths alone", () => {
  assert.equal(qualifyRemoteWorktreePath("user@host:/srv/app", "/srv/app-wt"), "user@host:/srv/app-wt");
  assert.equal(qualifyRemoteWorktreePath("ssh://user@host:2222/srv/app", "/srv/app-wt"), "ssh://user@host:2222/srv/app-wt");
  assert.equal(qualifyRemoteWorktreePath("ssh://user@host:2222/srv/app", "/~demo"), "ssh://user@host:2222//~demo");
  assert.equal(qualifyRemoteWorktreePath("ssh://user@host:2222/srv/app", "/~/demo"), "ssh://user@host:2222//~/demo");
  assert.equal(qualifyRemoteWorktreePath("ssh://user@host:2222/srv/app", "/home/dev/my repo "), "ssh://user@host:2222/home/dev/my repo ");
  assert.equal(qualifyRemoteWorktreePath("user@[::1]:/srv/app", "/srv/app-wt"), "user@[::1]:/srv/app-wt");
  assert.equal(qualifyRemoteWorktreePath("user@host:/srv/app", "user@host:/srv/app-wt"), "user@host:/srv/app-wt");
  assert.equal(qualifyRemoteWorktreePath("/local/app", "/local/app-wt"), "/local/app-wt");
  assert.equal(qualifyRemoteWorktreePath("C:\\local\\app", "C:\\local\\app-wt"), "C:\\local\\app-wt");
});

test("serverQueryValue prefers unique trimmed label and falls back to full URL", () => {
  assert.equal(serverQueryValue(null), null);
  assert.equal(serverQueryValue(undefined), null);
  assert.equal(serverQueryValue({ label: "  staging  ", url: "https://wt.example.com" }), "staging");
  assert.equal(serverQueryValue({ label: "   ", url: "https://wt.example.com:8443" }), "https://wt.example.com:8443");
  assert.equal(serverQueryValue({ label: null, url: "http://127.0.0.1:4100" }), "http://127.0.0.1:4100");
  // Duplicate case-insensitive labels fall back to the unambiguous server URL.
  const connA = { id: 1, label: "Staging", url: "https://a.example.com" };
  const connB = { id: 2, label: "staging", url: "https://b.example.com" };
  const connC = { id: 3, label: "Prod", url: "https://c.example.com" };
  assert.equal(serverQueryValue(connA, [connA, connB, connC]), "https://a.example.com");
  assert.equal(serverQueryValue(connB, [connA, connB, connC]), "https://b.example.com");
  assert.equal(serverQueryValue(connC, [connA, connB, connC]), "Prod");
  // A URL-shaped label always emits the connection's actual URL (even alone or uppercase),
  // matching Rust's URL-only matching for URL-shaped `server=` values.
  const connD = { id: 4, label: "https://a.example.com", url: "https://d.example.com" };
  assert.equal(serverQueryValue(connD, [connA, connD]), "https://d.example.com");
  assert.equal(serverQueryValue(connD, [connD]), "https://d.example.com");
  assert.equal(serverQueryValue({ id: 5, label: "HTTPS://OLD.EXAMPLE.COM/", url: "https://new.example.com" }), "https://new.example.com");
});

test("buildReviewDeepLink formats worktree, empty-tree, ref, commit, file, and server URLs", () => {
  assert.equal(
    buildReviewDeepLink({
      repoPath: "C:\\My Repos (v2)\\app [1]|pipe",
      worktreePath: "C:\\My Repos (v2)\\app [1]|pipe",
      base: "main",
      scope: "all",
    }),
    "worktreeview://review?path=C:/My%20Repos%20%28v2%29/app%20%5B1%5D%7Cpipe&base=main",
  );

  // empty-tree on a worktree requires explicit committed scope so Rust accepts it.
  assert.equal(
    buildReviewDeepLink({
      repoPath: "/repos/demo",
      worktreePath: "/repos/demo",
      base: "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
      scope: "all",
    }),
    "worktreeview://review?path=/repos/demo&base=empty-tree&scope=committed",
  );

  assert.equal(
    buildReviewDeepLink({
      repoPath: "/repos/demo",
      worktreePath: "/repos/demo-wt",
      base: "main",
      scope: "working",
      reversed: true,
      file: "src\\app (v2).tsx",
      line: 42,
      view: "file",
      server: "staging",
    }),
    "worktreeview://review?path=/repos/demo-wt&base=main&scope=working&reversed=1&file=src/app%20%28v2%29.tsx&line=42&view=file&server=staging",
  );

  // Ref and commit reviews omit default committed scope and default diff view.
  assert.equal(
    buildReviewDeepLink({
      repoPath: "/repos/demo",
      base: "main",
      targetRef: "feat/c++",
      scope: "committed",
      view: "diff",
    }),
    "worktreeview://review?path=/repos/demo&base=main&ref=feat/c%2B%2B",
  );

  assert.equal(
    buildReviewDeepLink({
      repoPath: "/repos/demo",
      base: "empty-tree",
      commit: "abcdef1234567",
      scope: "committed",
    }),
    "worktreeview://review?path=/repos/demo&base=empty-tree&commit=abcdef1234567",
  );

  // Leading/trailing spaces in filenames are preserved while blank filenames are omitted.
  assert.equal(
    buildReviewDeepLink({
      repoPath: "/repos/team\\demo",
      base: "main",
      file: " notes.md ",
    }),
    "worktreeview://review?path=/repos/team%5Cdemo&base=main&file=%20notes.md%20",
  );
  assert.equal(
    buildReviewDeepLink({
      repoPath: "ssh://dev@host.example:2200/home/dev/repos/my repo ",
      worktreePath: "ssh://dev@host.example:2200/home/dev/repos/my repo ",
      base: "main",
    }),
    "worktreeview://review?path=ssh://dev%40host.example:2200/home/dev/repos/my%20repo%20&base=main",
  );
  assert.equal(
    buildReviewDeepLink({
      repoPath: "/repos/demo",
      base: "main",
      file: "   ",
    }),
    "worktreeview://review?path=/repos/demo&base=main",
  );
});

test("buildThreadDeepLink and buildCanvasDeepLink format local and server URLs", () => {
  assert.equal(buildThreadDeepLink(42), "worktreeview://thread/42");
  assert.equal(buildThreadDeepLink(42, "staging"), "worktreeview://thread/42?server=staging");
  assert.equal(
    buildThreadDeepLink(42, "https://wt.example.com:8443"),
    "worktreeview://thread/42?server=https://wt.example.com:8443",
  );

  assert.equal(buildCanvasDeepLink(7), "worktreeview://canvas/7");
  assert.equal(buildCanvasDeepLink(7, "team server"), "worktreeview://canvas/7?server=team%20server");
  assert.equal(buildCanvasDeepLink(7, "   "), "worktreeview://canvas/7");
});

test("thread links resolve server-only paths and honor local precedence and explicit servers", () => {
  const path = "/srv/demo";
  const server = { id: 2, url: "https://demo.example", label: null, token: "", created_at: 0,
    projects: [{ id: 1, repo_path: path, connection_id: 2, pinned: false, created_at: 0 }] };
  const link = { kind: "open_portal", tab: "threads", repo: path, state: "resolved", connection_id: null } as const;
  const inferred = portalLocationFromDeepLink(link, [], [server]);
  assert.equal(inferred.connectionId, null);
  assert.deepEqual(inferred.filters.threadsProject, { path, connectionId: 2 });
  const local = portalLocationFromDeepLink(link, [path], [server]);
  assert.deepEqual(local.filters.threadsProject, { path, connectionId: null });
  const explicit = portalLocationFromDeepLink({ ...link, connection_id: 2 }, [path], [server]);
  assert.equal(explicit.connectionId, 2);
  assert.deepEqual(explicit.filters.threadsProject, { path, connectionId: 2 });
  assert.equal(explicit.filters.threadsState, "resolved");
});

test("portalFiltersFromDeepLink maps tab, repo, and validated state onto PortalFilters", () => {
  assert.deepEqual(
    portalFiltersFromDeepLink("inbox", null, "in_flight"),
    { ...DEFAULT_PORTAL_FILTERS, category: "in_flight" },
  );
  assert.deepEqual(
    portalFiltersFromDeepLink("inbox", null, "recent"),
    { ...DEFAULT_PORTAL_FILTERS, category: "recent" },
  );
  assert.deepEqual(
    portalFiltersFromDeepLink("inbox", null, "waiting_on_you"),
    { ...DEFAULT_PORTAL_FILTERS, category: "waiting_on_you" },
  );
  assert.deepEqual(
    portalFiltersFromDeepLink("inbox", null, "invalid"),
    DEFAULT_PORTAL_FILTERS,
  );

  assert.deepEqual(
    portalFiltersFromDeepLink("reviews", "/repos/demo", "no_request"),
    { ...DEFAULT_PORTAL_FILTERS, reviewsProject: "/repos/demo", reviewsState: "no_request" },
  );
  assert.deepEqual(
    portalFiltersFromDeepLink("threads", "/repos/demo", "resolved"),
    { ...DEFAULT_PORTAL_FILTERS, threadsProject: { path: "/repos/demo", connectionId: null }, threadsState: "resolved" },
  );
  assert.deepEqual(
    portalFiltersFromDeepLink("activity", "/repos/demo", "ignored"),
    { ...DEFAULT_PORTAL_FILTERS, activityProject: "/repos/demo" },
  );
});

test("shouldProcessDeepLinkEvent enforces strict monotonic deduplication", () => {
  assert.equal(shouldProcessDeepLinkEvent(0, 1), true);
  assert.equal(shouldProcessDeepLinkEvent(1, 1), false);
  assert.equal(shouldProcessDeepLinkEvent(2, 1), false);
  assert.equal(shouldProcessDeepLinkEvent(2, 3), true);
});
