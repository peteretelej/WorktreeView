import { defaultSchema } from "rehype-sanitize";
import { defaultUrlTransform, type UrlTransform } from "react-markdown";
import type { CodeRef } from "./comments.ts";
import { isDeepLinkHref, isExternalHref, parseHrefCodeRef } from "./markdownLinks.ts";

// Comment bodies render through rehype-sanitize with its default schema plus
// the app's own deep-link scheme so in-app `worktreeview://` links survive
// sanitization while dangerous schemes stay stripped. The constants live in a
// plain .ts module so node --test (no JSX transform) can assert on the shipped
// security surface directly.
export const markdownSchema = {
  ...defaultSchema,
  protocols: {
    ...defaultSchema.protocols,
    href: [...(defaultSchema.protocols?.href ?? []), "worktreeview"],
  },
};

// rehype-sanitize compares href protocol names case-sensitively; normalize only
// the `worktreeview://` scheme prefix on anchor hrefs before sanitization so
// uppercase variants survive while every other protocol stays strict.
type HastNode = { type?: string; tagName?: string; properties?: Record<string, unknown>; children?: HastNode[] };

function normalizeDeepLinkHrefs(node: HastNode) {
  if (node.type === "element" && node.tagName === "a" && node.properties && typeof node.properties.href === "string") {
    const trimmed = node.properties.href.trim();
    if (/^worktreeview:\/\//i.test(trimmed)) {
      node.properties.href = `worktreeview://${trimmed.slice("worktreeview://".length)}`;
    } else if (/^worktreeview:/i.test(trimmed)) {
      delete node.properties.href;
    }
  }
  if (Array.isArray(node.children)) {
    for (const child of node.children) normalizeDeepLinkHrefs(child);
  }
}

export function rehypeNormalizeDeepLinkScheme() {
  return (tree: HastNode) => {
    normalizeDeepLinkHrefs(tree);
  };
}

// react-markdown runs defaultUrlTransform after rehype-sanitize and only
// allows http(s)/irc(s)/mailto/xmpp; preserve `worktreeview:` strictly on
// anchor hrefs and delegate every other URL and attribute to the default.
export const markdownUrlTransform: UrlTransform = (url, key, node) => {
  if (key === "href" && node.tagName === "a" && isDeepLinkHref(url)) {
    return url.trim();
  }
  return defaultUrlTransform(url);
};

export const MERMAID_CACHE_LIMIT = 128;

// Mermaid's default secure list omits htmlLabels and flowchart.htmlLabels, so
// a diagram %%{init}%% directive could re-enable <foreignObject> HTML labels
// even under securityLevel: "strict" unless both keys stay pinned here.
export const MERMAID_SECURE_KEYS = [
  "secure",
  "securityLevel",
  "startOnLoad",
  "maxTextSize",
  "suppressErrorRendering",
  "maxEdges",
  "htmlLabels",
  "flowchart.htmlLabels",
] as const;

export function buildMermaidConfig(theme: "dark" | "default") {
  return {
    startOnLoad: false,
    securityLevel: "strict" as const,
    suppressErrorRendering: true,
    theme,
    htmlLabels: false,
    flowchart: { htmlLabels: false },
    secure: [...MERMAID_SECURE_KEYS],
  };
}

export type MermaidLinkAction =
  | { kind: "deepLink"; href: string }
  | { kind: "external"; href: string }
  | { kind: "codeRef"; ref: CodeRef; raw: string };

const MERMAID_EXTERNAL_SCHEME = /^(?:https?:\/\/|mailto:)/i;
const MERMAID_DEEP_LINK_SCHEME = /worktreeview:\/\//i;
const MERMAID_CONTROL_CHAR = /[\u0000-\u001f\u007f]/;
const MERMAID_QUOTED_LINK_DIRECTIVE =
  /(^|\r?\n|;)([ \t]*(?:click|link)[ \t]+[^\r\n":;()]+?(?:[ \t]+href)?[ \t]+)"([^"\r\n]+)"/gi;
const MERMAID_SEQUENCE_LINK_DIRECTIVE =
  /(^|\r?\n)([ \t]*link[ \t]+[^\r\n:]+:[^\r\n@]+@[ \t]*)([^\r\n]+)/gi;
const MERMAID_SEQUENCE_LINKS_DIRECTIVE =
  /(^|\r?\n)([ \t]*links[ \t]+[^\r\n:]+:[ \t]*)(\{[^\r\n]*\})([ \t]*)(?=$|\r?\n)/gi;
const EMPTY_MERMAID_LINK_MAP: ReadonlyMap<string, string> = new Map();
const XLINK_NS = "http://www.w3.org/1999/xlink";

export type PreparedMermaidDeepLinks = {
  code: string;
  restore: ReadonlyMap<string, string>;
};

function randomMermaidTokenNonce(): string {
  if (typeof globalThis.crypto?.randomUUID === "function") {
    return globalThis.crypto.randomUUID().replace(/-/g, "");
  }
  return `${Math.random().toString(36).slice(2)}${Date.now().toString(36)}`;
}

// Mermaid's strict mode passes link targets through formatUrl ->
// @braintree/sanitize-url before DOMPurify, which repeatedly decodes %XX
// escapes and rewrites backslashes, breaking percent-encoded delimiters
// (%26, %23, %25, %3F, %5C) in worktreeview:// query parameters. Replace
// allowlisted deep links inside Mermaid link directives with opaque per-render
// placeholders and restore them after DOMPurify in scrubMermaidSvgElements.
export function prepareMermaidDeepLinks(code: string): PreparedMermaidDeepLinks {
  if (!MERMAID_DEEP_LINK_SCHEME.test(code)) {
    return { code, restore: EMPTY_MERMAID_LINK_MAP };
  }
  let tokenPrefix = `worktreeview://__wtv-mermaid-link-${randomMermaidTokenNonce()}-`;
  while (code.includes(tokenPrefix)) {
    tokenPrefix = `worktreeview://__wtv-mermaid-link-${randomMermaidTokenNonce()}-`;
  }
  const restore = new Map<string, string>();
  const stash = (raw: string): string | null => {
    const action = classifyMermaidHref(raw);
    if (!action || action.kind !== "deepLink" || MERMAID_CONTROL_CHAR.test(action.href)) {
      return null;
    }
    const token = `${tokenPrefix}${restore.size}__`;
    restore.set(token, action.href);
    return token;
  };

  let rewritten = code.replace(
    MERMAID_QUOTED_LINK_DIRECTIVE,
    (match, lead: string, prefix: string, rawHref: string) => {
      const token = stash(rawHref);
      return token ? `${lead}${prefix}"${token}"` : match;
    },
  );
  rewritten = rewritten.replace(
    MERMAID_SEQUENCE_LINK_DIRECTIVE,
    (match, lead: string, prefix: string, rawHref: string) => {
      const token = stash(rawHref);
      return token ? `${lead}${prefix}${token}` : match;
    },
  );
  rewritten = rewritten.replace(
    MERMAID_SEQUENCE_LINKS_DIRECTIVE,
    (match, lead: string, prefix: string, jsonText: string, trail: string) => {
      try {
        const parsed: unknown = JSON.parse(jsonText);
        if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return match;
        let changed = false;
        const next: Record<string, unknown> = {};
        for (const [label, value] of Object.entries(parsed as Record<string, unknown>)) {
          if (typeof value === "string") {
            const token = stash(value);
            if (token) {
              next[label] = token;
              changed = true;
              continue;
            }
          }
          next[label] = value;
        }
        return changed ? `${lead}${prefix}${JSON.stringify(next)}${trail}` : match;
      } catch {
        return match;
      }
    },
  );

  return { code: rewritten, restore };
}

export function classifyMermaidHref(rawHref: string): MermaidLinkAction | null {
  const trimmed = rawHref.trim();
  if (!trimmed) return null;
  if (isDeepLinkHref(trimmed)) return { kind: "deepLink", href: trimmed };
  if (isExternalHref(trimmed) && MERMAID_EXTERNAL_SCHEME.test(trimmed)) {
    const href = trimmed.replace(MERMAID_EXTERNAL_SCHEME, (prefix) => prefix.toLowerCase());
    return { kind: "external", href };
  }
  const ref = parseHrefCodeRef(trimmed);
  if (ref) return { kind: "codeRef", ref, raw: trimmed };
  return null;
}

export type MermaidPurifyAttrHookEvent = {
  attrName: string;
  attrValue: string;
  forceKeepAttr?: boolean | undefined;
};

export type MermaidPurifyHookHost = {
  addHook?(entryPoint: "uponSanitizeAttribute", hookFunction: (currentNode: Element, data: MermaidPurifyAttrHookEvent) => void): void;
  removeHook?(entryPoint: "uponSanitizeAttribute", hookFunction?: (currentNode: Element, data: MermaidPurifyAttrHookEvent) => void): unknown;
};

// Mermaid's strict sanitizer runs DOMPurify with default IS_ALLOWED_URI, which
// strips custom `worktreeview://` links and root-level `file.ext:line` refs
// before scrubMermaidSvgElements inspects the SVG. Preserve only those
// allowlisted anchor hrefs during mermaid.render(); scrubMermaidSvgElements
// immediately moves them to data-mermaid-href and removes href/xlink:href.
export function preserveMermaidAllowlistedHref(
  currentNode: { localName?: string | null },
  data: MermaidPurifyAttrHookEvent,
): void {
  if (currentNode.localName?.toLowerCase() !== "a") return;
  const attrName = data.attrName.toLowerCase();
  if (attrName !== "href" && attrName !== "xlink:href") return;
  const action = classifyMermaidHref(data.attrValue);
  if (action && (action.kind === "deepLink" || action.kind === "codeRef")) {
    data.forceKeepAttr = true;
  }
}

export async function withMermaidPurifyHook<T>(
  purify: MermaidPurifyHookHost,
  run: () => Promise<T>,
): Promise<T> {
  purify.addHook?.("uponSanitizeAttribute", preserveMermaidAllowlistedHref);
  try {
    return await run();
  } finally {
    purify.removeHook?.("uponSanitizeAttribute", preserveMermaidAllowlistedHref);
  }
}

export type MermaidSvgElement = {
  readonly localName: string;
  readonly children: ArrayLike<MermaidSvgElement>;
  getAttribute(name: string): string | null;
  getAttributeNS(namespace: string | null, localName: string): string | null;
  setAttribute(name: string, value: string): void;
  removeAttribute(name: string): void;
  removeAttributeNS(namespace: string | null, localName: string): void;
  remove(): void;
};

function stripClickableClass(node: MermaidSvgElement) {
  const raw = node.getAttribute("class");
  if (!raw) return;
  const tokens = raw.trim().split(/\s+/).filter(Boolean);
  if (!tokens.includes("clickable")) return;
  const remaining = tokens.filter((token) => token !== "clickable");
  if (remaining.length === 0) node.removeAttribute("class");
  else node.setAttribute("class", remaining.join(" "));
}

function ariaLabelForMermaidLink(action: MermaidLinkAction): string {
  if (action.kind === "external") return `${action.href} (opens in your browser)`;
  if (action.kind === "deepLink") return action.href;
  return `Jump to ${action.ref.path}:${action.ref.start}`;
}

function resolveMermaidHref(
  rawHref: string,
  deepLinkMap?: ReadonlyMap<string, string>,
): MermaidLinkAction | null {
  const trimmed = rawHref.trim();
  if (deepLinkMap && deepLinkMap.has(trimmed)) {
    const restored = deepLinkMap.get(trimmed)!;
    if (MERMAID_CONTROL_CHAR.test(restored)) return null;
    const action = classifyMermaidHref(restored);
    return action?.kind === "deepLink" ? action : null;
  }
  return classifyMermaidHref(trimmed);
}

function scrubElement(
  node: MermaidSvgElement,
  stripClickable: boolean,
  deepLinkMap?: ReadonlyMap<string, string>,
) {
  const name = node.localName.toLowerCase();
  if (name === "foreignobject") {
    node.remove();
    return;
  }
  node.removeAttribute("data-mermaid-href");
  if (stripClickable) stripClickableClass(node);
  let stripDescendantClickable = stripClickable;
  if (name === "a") {
    const rawHref = node.getAttribute("href")
      ?? node.getAttributeNS(XLINK_NS, "href")
      ?? node.getAttribute("xlink:href")
      ?? "";
    node.removeAttribute("href");
    node.removeAttribute("xlink:href");
    node.removeAttributeNS(XLINK_NS, "href");
    node.removeAttribute("target");
    node.removeAttribute("ping");
    const action = resolveMermaidHref(rawHref, deepLinkMap);
    if (action) {
      node.setAttribute("data-mermaid-href", action.kind === "codeRef" ? action.raw : action.href);
      node.setAttribute("role", "link");
      node.setAttribute("tabindex", "0");
      node.setAttribute("aria-label", ariaLabelForMermaidLink(action));
    } else {
      node.removeAttribute("data-mermaid-href");
      node.removeAttribute("role");
      node.removeAttribute("tabindex");
      node.removeAttribute("aria-label");
      stripClickableClass(node);
      stripDescendantClickable = true;
    }
  }
  for (const child of Array.from(node.children)) {
    scrubElement(child, stripDescendantClickable, deepLinkMap);
  }
}

export function scrubMermaidSvgElements(
  root: MermaidSvgElement,
  deepLinkMap?: ReadonlyMap<string, string>,
): void {
  scrubElement(root, false, deepLinkMap);
}

export function createMermaidQueue() {
  let tail: Promise<unknown> = Promise.resolve();
  return {
    enqueue<T>(task: () => Promise<T>, isCancelled: () => boolean): Promise<T | null> {
      const run = tail.then(() => {
        if (isCancelled()) return null;
        return task();
      });
      tail = run.then(() => undefined, () => undefined);
      return run;
    },
  };
}

export function setBoundedCacheEntry<K, V>(
  cache: Map<K, V>,
  key: K,
  value: V,
  limit = MERMAID_CACHE_LIMIT,
): void {
  if (limit <= 0) {
    cache.clear();
    return;
  }
  if (cache.has(key)) cache.delete(key);
  cache.set(key, value);
  while (cache.size > limit) {
    const oldest = cache.keys().next();
    if (oldest.done) break;
    cache.delete(oldest.value);
  }
}
