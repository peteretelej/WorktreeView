import { defaultSchema } from "rehype-sanitize";
import { defaultUrlTransform, type UrlTransform } from "react-markdown";
import { isDeepLinkHref } from "./markdownLinks.ts";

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
