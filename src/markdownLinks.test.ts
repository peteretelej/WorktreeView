import assert from "node:assert/strict";
import test from "node:test";
import { isDeepLinkHref, isExternalHref, parseHrefCodeRef } from "./markdownLinks.ts";

test("isDeepLinkHref requires the worktreeview:// prefix case-insensitively", () => {
  assert.equal(isDeepLinkHref("worktreeview://review?path=/repos/demo"), true);
  assert.equal(isDeepLinkHref("WORKTREEVIEW://portal/inbox"), true);
  assert.equal(isDeepLinkHref("  worktreeview:malformed  "), false);
  assert.equal(isDeepLinkHref("https://github.com/git/git"), false);
  assert.equal(isDeepLinkHref("javascript:alert(1)"), false);
  assert.equal(isDeepLinkHref("src/auth.rs"), false);
  assert.equal(isDeepLinkHref(""), false);
});

test("isExternalHref classifies non-deep-link scheme links as external", () => {
  assert.equal(isExternalHref("https://github.com/git/git"), true);
  assert.equal(isExternalHref("http://example.com"), true);
  assert.equal(isExternalHref("mailto:someone@example.com"), true);
  assert.equal(isExternalHref("irc://chat.example/#room"), true);
  assert.equal(isExternalHref("worktreeview://thread/42"), false);
  assert.equal(isExternalHref("worktreeview:malformed"), false);
  assert.equal(isExternalHref("WORKTREEVIEW:bad"), false);
});

test("isExternalHref keeps repo-relative and empty hrefs internal", () => {
  assert.equal(isExternalHref("src/auth.rs"), false);
  assert.equal(isExternalHref("./src/auth.rs"), false);
  assert.equal(isExternalHref("Cargo.toml:12"), false);
  assert.equal(isExternalHref("auth.rs:18-25"), false);
  assert.equal(isExternalHref("#L12"), false);
  assert.equal(isExternalHref(""), false);
  assert.equal(isExternalHref("  "), false);
});

test("parseHrefCodeRef resolves bare repo paths to the first line", () => {
  assert.deepEqual(parseHrefCodeRef("src/auth.rs"), { path: "src/auth.rs", start: 1, end: null, sha: null });
  assert.deepEqual(parseHrefCodeRef("./README.md"), { path: "./README.md", start: 1, end: null, sha: null });
});

test("parseHrefCodeRef resolves line and range forms", () => {
  assert.deepEqual(parseHrefCodeRef("src/auth.rs:18"), { path: "src/auth.rs", start: 18, end: null, sha: null });
  assert.deepEqual(parseHrefCodeRef("Cargo.toml:12"), { path: "Cargo.toml", start: 12, end: null, sha: null });
  assert.deepEqual(parseHrefCodeRef("auth.rs:18"), { path: "auth.rs", start: 18, end: null, sha: null });
  assert.deepEqual(parseHrefCodeRef("src/auth.rs:18-25"), { path: "src/auth.rs", start: 18, end: 25, sha: null });
  assert.deepEqual(parseHrefCodeRef("src/auth.rs#L12"), { path: "src/auth.rs", start: 12, end: null, sha: null });
  assert.deepEqual(parseHrefCodeRef("src/auth.rs#L12-L20"), { path: "src/auth.rs", start: 12, end: 20, sha: null });
  assert.deepEqual(parseHrefCodeRef("src/auth.rs:18@f0c3d21"), { path: "src/auth.rs", start: 18, end: null, sha: "f0c3d21" });
});

test("parseHrefCodeRef rejects schemes, absolute paths, traversal, and junk", () => {
  assert.equal(parseHrefCodeRef("https://github.com/git/git"), null);
  assert.equal(parseHrefCodeRef("mailto:someone@example.com"), null);
  assert.equal(parseHrefCodeRef("C:\\repo\\auth.rs"), null);
  assert.equal(parseHrefCodeRef("/etc/passwd"), null);
  assert.equal(parseHrefCodeRef("../sibling/README.md"), null);
  assert.equal(parseHrefCodeRef("#L12"), null);
  assert.equal(parseHrefCodeRef("justword"), null);
  assert.equal(parseHrefCodeRef(""), null);
});
