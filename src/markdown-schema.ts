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

// react-markdown runs defaultUrlTransform after rehype-sanitize and only
// allows http(s)/irc(s)/mailto/xmpp; preserve `worktreeview:` strictly on
// anchor hrefs and delegate every other URL and attribute to the default.
export const markdownUrlTransform: UrlTransform = (url, key, node) => {
  if (key === "href" && node.tagName === "a" && isDeepLinkHref(url)) {
    return url.trim();
  }
  return defaultUrlTransform(url);
};
