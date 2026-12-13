import { parseCodeRef, type CodeRef } from "./comments.ts";

// Any absolute scheme (https, mailto, irc, ...) hands off to the OS, except
// `worktreeview://` which resolves inside the app (malformed `worktreeview:`
// without `//` stays inert rather than handing off externally); scheme-less
// repo-relative links resolve against the active review.
const HREF_SCHEME = /^[a-zA-Z][a-zA-Z0-9+.-]*:/;
const DEEP_LINK_SCHEME = /^worktreeview:\/\//i;
const ANY_DEEP_LINK_SCHEME = /^worktreeview:/i;
const HREF_LINE_FRAGMENT = /^([^#]+)#L(\d+)(?:-L(\d+))?$/;

export function isDeepLinkHref(href: string): boolean {
  return DEEP_LINK_SCHEME.test(href.trim());
}

export function isExternalHref(href: string): boolean {
  const trimmed = href.trim();
  if (!trimmed || ANY_DEEP_LINK_SCHEME.test(trimmed)) return false;
  // Root-level `file.ext:line` code references (e.g. `Cargo.toml:12`) look like
  // dotted RFC 3986 schemes; keep them out of the external-URL branch.
  if (!trimmed.startsWith("/") && !trimmed.startsWith("..") && parseCodeRef(trimmed)) return false;
  return HREF_SCHEME.test(trimmed);
}

// Markdown links to repo files jump in-app like the backticked `path:line`
// spans: `src/auth.rs`, `src/auth.rs:18`, `src/auth.rs#L12-L20`. Schemes,
// absolute paths, traversal, and bare fragments never resolve.
export function parseHrefCodeRef(href: string): CodeRef | null {
  const trimmed = href.trim();
  if (!trimmed || trimmed.startsWith("#") || trimmed.startsWith("/") || trimmed.startsWith("..")) return null;
  // Check `file.ext:line` before scheme rejection so root-level paths like
  // `Cargo.toml:12` are not misread as dotted URI schemes.
  const colon = parseCodeRef(trimmed);
  if (colon) return colon;
  if (HREF_SCHEME.test(trimmed)) return null;
  const fragment = HREF_LINE_FRAGMENT.exec(trimmed);
  if (fragment) {
    const path = fragment[1];
    if (!/[./]/.test(path) || path.endsWith(".")) return null;
    return { path, start: parseInt(fragment[2], 10), end: fragment[3] ? parseInt(fragment[3], 10) : null, sha: null };
  }
  // A bare repo path links the file's first line.
  if (/[./]/.test(trimmed) && !trimmed.endsWith(".")) return { path: trimmed, start: 1, end: null, sha: null };
  return null;
}
