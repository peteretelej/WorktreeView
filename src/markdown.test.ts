import { test } from "node:test";
import assert from "node:assert/strict";
import { createRequire } from "node:module";
import { unified } from "unified";
import remarkParse from "remark-parse";
import remarkRehype from "remark-rehype";
import rehypeSanitize from "rehype-sanitize";
import {
  buildMermaidConfig,
  classifyMermaidHref,
  createMermaidQueue,
  markdownSchema,
  markdownUrlTransform,
  MERMAID_CACHE_LIMIT,
  prepareMermaidDeepLinks,
  preserveMermaidAllowlistedHref,
  rehypeNormalizeDeepLinkScheme,
  scrubMermaidSvgElements,
  setBoundedCacheEntry,
  withMermaidPurifyHook,
  type MermaidPurifyAttrHookEvent,
  type MermaidPurifyHookHost,
  type MermaidSvgElement,
} from "./markdown-schema.ts";

const tagNames = markdownSchema.tagNames ?? [];
const allAttributes = Object.values(markdownSchema.attributes ?? {}).flat();
const allProtocols = Object.values(markdownSchema.protocols ?? {}).flat();

test("the sanitize schema never allows script or iframe elements", () => {
  assert.equal(tagNames.includes("script"), false);
  assert.equal(tagNames.includes("iframe"), false);
});

test("the sanitize schema never allows event handler attributes", () => {
  const handlers = allAttributes.filter((attribute) => typeof attribute === "string" && attribute.toLowerCase().startsWith("on"));
  assert.deepEqual(handlers, []);
});

test("the sanitize schema never allows javascript, data, or file URLs", () => {
  assert.equal(allProtocols.includes("javascript"), false);
  assert.equal(allProtocols.includes("data"), false);
  assert.equal(allProtocols.includes("file"), false);
  assert.ok(allProtocols.includes("https"));
});

test("the sanitize schema keeps links, emphasis, code, and worktreeview deep links", () => {
  for (const tag of ["a", "em", "strong", "code", "pre"]) {
    assert.ok(tagNames.includes(tag), `expected ${tag} to survive`);
  }
  const hrefProtocols = (markdownSchema.protocols as { href?: string[] } | undefined)?.href ?? [];
  assert.ok(hrefProtocols.includes("https"));
  assert.ok(hrefProtocols.includes("worktreeview"));
  assert.equal(hrefProtocols.includes("javascript"), false);
  assert.equal(hrefProtocols.includes("data"), false);
  assert.equal(hrefProtocols.includes("file"), false);
});

test("markdownUrlTransform preserves worktreeview links only on anchor hrefs", () => {
  const makeNode = (tagName: string): Parameters<typeof markdownUrlTransform>[2] => ({
    type: "element",
    tagName,
    properties: {},
    children: [],
  });
  const anchor = makeNode("a");
  const image = makeNode("img");
  const area = makeNode("area");

  assert.equal(markdownUrlTransform("worktreeview://portal/reviews", "href", anchor), "worktreeview://portal/reviews");
  assert.equal(markdownUrlTransform("  WORKTREEVIEW://review?repo=/tmp/a  ", "href", anchor), "WORKTREEVIEW://review?repo=/tmp/a");
  assert.equal(markdownUrlTransform("worktreeview:portal/reviews", "href", anchor), "");
  assert.equal(markdownUrlTransform("WORKTREEVIEW:portal/reviews", "href", anchor), "");
  assert.equal(markdownUrlTransform("worktreeview://portal/reviews", "src", image), "");
  assert.equal(markdownUrlTransform("worktreeview://portal/reviews", "href", area), "");
  assert.equal(markdownUrlTransform("javascript:alert(1)", "href", anchor), "");
  assert.equal(markdownUrlTransform("data:text/html,<h1>x</h1>", "href", anchor), "");
  assert.equal(markdownUrlTransform("file:///etc/passwd", "href", anchor), "");
  assert.equal(markdownUrlTransform("https://example.com/a", "href", anchor), "https://example.com/a");
  assert.equal(markdownUrlTransform("src/app.ts:12", "href", anchor), "src/app.ts:12");
});

test("rendered sanitize pipeline preserves lowercase and uppercase worktreeview schemes while stripping unsafe schemes", async () => {
  type ElementNode = { type?: string; tagName?: string; properties?: Record<string, unknown>; children?: ElementNode[] };
  async function runPipeline(markdown: string): Promise<ElementNode> {
    const processor = unified()
      .use(remarkParse)
      .use(remarkRehype)
      .use(rehypeNormalizeDeepLinkScheme)
      .use(rehypeSanitize, markdownSchema);
    const parsed = processor.parse(markdown);
    return (await processor.run(parsed)) as ElementNode;
  }
  function firstAnchorHref(tree: ElementNode): unknown {
    const paragraph = tree.children?.[0];
    const anchor = paragraph?.children?.[0];
    return anchor?.properties?.href;
  }

  assert.equal(
    firstAnchorHref(await runPipeline("[lo](worktreeview://portal/reviews)")),
    "worktreeview://portal/reviews",
  );
  assert.equal(
    firstAnchorHref(await runPipeline("[hi](WORKTREEVIEW://portal/reviews)")),
    "worktreeview://portal/reviews",
  );
  assert.equal(
    firstAnchorHref(await runPipeline("[mixed](WorktreeView://thread/42)")),
    "worktreeview://thread/42",
  );
  assert.equal(
    firstAnchorHref(await runPipeline("[no-slashes](worktreeview:xxportal/reviews)")),
    undefined,
  );
  assert.equal(
    firstAnchorHref(await runPipeline("[no-slashes-hi](WORKTREEVIEW:xxportal/reviews)")),
    undefined,
  );
  assert.equal(
    firstAnchorHref(await runPipeline("[bad](JAVASCRIPT:alert(1))")),
    undefined,
  );
  assert.equal(
    firstAnchorHref(await runPipeline("[file](FILE:///etc/passwd)")),
    undefined,
  );
});

test("code reference parsing accepts file-like path:line spans and rejects the rest", async () => {
  const { parseCodeRef } = await import("./comments.ts");
  assert.deepEqual(parseCodeRef("middleware.ts:14"), { path: "middleware.ts", start: 14, end: null, sha: null });
  assert.deepEqual(parseCodeRef("src/auth/tokens.ts:31-58"), { path: "src/auth/tokens.ts", start: 31, end: 58, sha: null });
  assert.deepEqual(parseCodeRef("auth.go:18@f0c3d21"), { path: "auth.go", start: 18, end: null, sha: "f0c3d21" });
  assert.equal(parseCodeRef("deny(\"no session\")"), null);
  assert.equal(parseCodeRef("localhost:5173"), null);
  assert.equal(parseCodeRef(""), null);
});

class FakeSvgElement implements MermaidSvgElement {
  readonly localName: string;
  readonly attrs = new Map<string, string>();
  readonly nsAttrs = new Map<string, string>();
  readonly children: FakeSvgElement[] = [];
  parent: FakeSvgElement | null = null;

  constructor(localName: string, attrs: Record<string, string> = {}, nsAttrs: Record<string, string> = {}) {
    this.localName = localName;
    for (const [k, v] of Object.entries(attrs)) this.attrs.set(k, v);
    for (const [k, v] of Object.entries(nsAttrs)) this.nsAttrs.set(k, v);
  }

  append(...nodes: FakeSvgElement[]): this {
    for (const node of nodes) {
      node.parent = this;
      this.children.push(node);
    }
    return this;
  }

  getAttribute(name: string): string | null {
    return this.attrs.has(name) ? this.attrs.get(name)! : null;
  }

  getAttributeNS(namespace: string | null, localName: string): string | null {
    const key = `${namespace ?? ""}|${localName}`;
    return this.nsAttrs.has(key) ? this.nsAttrs.get(key)! : null;
  }

  setAttribute(name: string, value: string): void {
    this.attrs.set(name, value);
  }

  removeAttribute(name: string): void {
    this.attrs.delete(name);
  }

  removeAttributeNS(namespace: string | null, localName: string): void {
    this.nsAttrs.delete(`${namespace ?? ""}|${localName}`);
  }

  remove(): void {
    if (!this.parent) return;
    const index = this.parent.children.indexOf(this);
    if (index >= 0) this.parent.children.splice(index, 1);
    this.parent = null;
  }
}

test("buildMermaidConfig locks htmlLabels off and pins secure keys for both themes", () => {
  for (const theme of ["default", "dark"] as const) {
    const config = buildMermaidConfig(theme);
    assert.equal(config.startOnLoad, false);
    assert.equal(config.securityLevel, "strict");
    assert.equal(config.suppressErrorRendering, true);
    assert.equal(config.theme, theme);
    assert.equal(config.htmlLabels, false);
    assert.equal(config.flowchart.htmlLabels, false);
    assert.ok(config.secure.includes("htmlLabels"));
    assert.ok(config.secure.includes("flowchart.htmlLabels"));
    assert.ok(config.secure.includes("securityLevel"));
    assert.ok(config.secure.includes("suppressErrorRendering"));
    assert.ok(config.secure.includes("secure"));
  }
});

test("classifyMermaidHref allowlists deep links, http(s)/mailto, and repo paths while rejecting unsafe schemes", () => {
  assert.deepEqual(classifyMermaidHref("worktreeview://thread/42"), { kind: "deepLink", href: "worktreeview://thread/42" });
  assert.deepEqual(classifyMermaidHref("  WORKTREEVIEW://review?path=/tmp/a  "), { kind: "deepLink", href: "WORKTREEVIEW://review?path=/tmp/a" });
  assert.deepEqual(classifyMermaidHref("https://example.com/docs"), { kind: "external", href: "https://example.com/docs" });
  assert.deepEqual(classifyMermaidHref("HTTPS://Example.com/Docs"), { kind: "external", href: "https://Example.com/Docs" });
  assert.deepEqual(classifyMermaidHref("http://example.com/docs"), { kind: "external", href: "http://example.com/docs" });
  assert.deepEqual(classifyMermaidHref("HTTP://example.com/Docs"), { kind: "external", href: "http://example.com/Docs" });
  assert.deepEqual(classifyMermaidHref("mailto:dev@example.com"), { kind: "external", href: "mailto:dev@example.com" });
  assert.deepEqual(classifyMermaidHref("MAILTO:Dev@example.com"), { kind: "external", href: "mailto:Dev@example.com" });
  assert.deepEqual(classifyMermaidHref("src/auth.rs:18"), {
    kind: "codeRef",
    raw: "src/auth.rs:18",
    ref: { path: "src/auth.rs", start: 18, end: null, sha: null },
  });
  assert.deepEqual(classifyMermaidHref("Cargo.toml:12"), {
    kind: "codeRef",
    raw: "Cargo.toml:12",
    ref: { path: "Cargo.toml", start: 12, end: null, sha: null },
  });
  assert.deepEqual(classifyMermaidHref("src/auth.rs#L12-L20"), {
    kind: "codeRef",
    raw: "src/auth.rs#L12-L20",
    ref: { path: "src/auth.rs", start: 12, end: 20, sha: null },
  });

  for (const rejected of [
    "",
    "   ",
    "javascript:alert(1)",
    "data:text/html,<script>alert(1)</script>",
    "file:///etc/passwd",
    "vbscript:msgbox(1)",
    "irc://chat.example/#room",
    "http:foo",
    "https:foo",
    "HTTP:example.com",
    "worktreeview:missing-slashes",
    "../secret.txt",
    "/etc/passwd",
    "#section",
  ]) {
    assert.equal(classifyMermaidHref(rejected), null, `expected ${rejected} to be rejected`);
  }
});

test("preserveMermaidAllowlistedHref sets forceKeepAttr only for allowlisted anchor deep links and code refs", () => {
  const run = (localName: string, attrName: string, attrValue: string): boolean | undefined => {
    const event: MermaidPurifyAttrHookEvent = { attrName, attrValue };
    preserveMermaidAllowlistedHref({ localName }, event);
    return event.forceKeepAttr;
  };

  assert.equal(run("a", "href", "worktreeview://thread/42"), true);
  assert.equal(run("A", "xlink:href", "WORKTREEVIEW://review?path=/tmp/a"), true);
  assert.equal(run("a", "href", "Cargo.toml:12"), true);
  assert.equal(run("a", "xlink:href", "auth.rs:18"), true);
  assert.equal(run("a", "href", "src/auth.rs:18"), true);

  // External schemes already survive DOMPurify's default IS_ALLOWED_URI.
  assert.equal(run("a", "href", "https://example.com/docs"), undefined);
  assert.equal(run("a", "xlink:href", "mailto:dev@example.com"), undefined);

  // Unsafe schemes, non-anchor elements, and non-href attributes must never be force-kept.
  assert.equal(run("a", "href", "javascript:alert(1)"), undefined);
  assert.equal(run("a", "xlink:href", "data:text/html,<script>alert(1)</script>"), undefined);
  assert.equal(run("a", "href", "file:///etc/passwd"), undefined);
  assert.equal(run("a", "href", "worktreeview:missing-slashes"), undefined);
  assert.equal(run("image", "href", "worktreeview://thread/42"), undefined);
  assert.equal(run("use", "xlink:href", "Cargo.toml:12"), undefined);
  assert.equal(run("a", "onclick", "worktreeview://thread/42"), undefined);
  assert.equal(run("a", "data-href", "Cargo.toml:12"), undefined);
});

test("withMermaidPurifyHook registers and removes only its own hook on success and error", async () => {
  type HookFn = (currentNode: Element, data: MermaidPurifyAttrHookEvent) => void;
  const foreignHook: HookFn = () => {};
  const hooks: HookFn[] = [foreignHook];
  const host: MermaidPurifyHookHost = {
    addHook(entryPoint, fn) {
      assert.equal(entryPoint, "uponSanitizeAttribute");
      hooks.push(fn);
    },
    removeHook(entryPoint, fn) {
      assert.equal(entryPoint, "uponSanitizeAttribute");
      const index = fn ? hooks.lastIndexOf(fn) : hooks.length - 1;
      return index >= 0 ? hooks.splice(index, 1)[0] : undefined;
    },
  };

  let insideHookCount = 0;
  const result = await withMermaidPurifyHook(host, async () => {
    insideHookCount = hooks.length;
    assert.ok(hooks.includes(preserveMermaidAllowlistedHref));
    return "svg";
  });
  assert.equal(result, "svg");
  assert.equal(insideHookCount, 2);
  assert.deepEqual(hooks, [foreignHook]);

  await assert.rejects(
    withMermaidPurifyHook(host, async () => {
      assert.equal(hooks.length, 2);
      throw new Error("render failed");
    }),
    /render failed/,
  );
  assert.deepEqual(hooks, [foreignHook]);
});

test("scrubMermaidSvgElements removes foreignObject, strips spoofed data-mermaid-href, and rewrites anchors safely", () => {
  const XLINK_NS = "http://www.w3.org/1999/xlink";
  const svg = new FakeSvgElement("svg");
  const fo1 = new FakeSvgElement("foreignObject");
  const fo2 = new FakeSvgElement("foreignObject");
  const spoofedGroup = new FakeSvgElement("g", { "data-mermaid-href": "https://spoof.example" });
  const externalLink = new FakeSvgElement(
    "a",
    { target: "_blank", ping: "https://track.example/ping", "xlink:href": "https://example.com/guide" },
    { [`${XLINK_NS}|href`]: "https://example.com/guide" },
  );
  const deepLink = new FakeSvgElement("a", { href: "worktreeview://thread/9" });
  const codeLink = new FakeSvgElement("a", { href: "src/auth.rs:18" });
  const rootCodeLink = new FakeSvgElement("a", { href: "Cargo.toml:12" });
  const badInnerNode = new FakeSvgElement("g", { class: "node default clickable" });
  const badInnerOnlyClickable = new FakeSvgElement("rect", { class: "clickable" });
  badInnerNode.append(badInnerOnlyClickable);
  const badLink = new FakeSvgElement(
    "a",
    {
      href: "javascript:alert(1)",
      target: "_top",
      ping: "https://track.example/bad",
      class: "clickable custom",
      role: "link",
      tabindex: "0",
      "aria-label": "old",
    },
  ).append(badInnerNode);

  svg.append(fo1, fo2, spoofedGroup, externalLink, deepLink, codeLink, rootCodeLink, badLink);
  scrubMermaidSvgElements(svg);

  assert.equal(svg.children.some((child) => child.localName.toLowerCase() === "foreignobject"), false);
  assert.equal(spoofedGroup.getAttribute("data-mermaid-href"), null);

  assert.equal(externalLink.getAttribute("href"), null);
  assert.equal(externalLink.getAttribute("xlink:href"), null);
  assert.equal(externalLink.getAttributeNS(XLINK_NS, "href"), null);
  assert.equal(externalLink.getAttribute("target"), null);
  assert.equal(externalLink.getAttribute("ping"), null);
  assert.equal(externalLink.getAttribute("data-mermaid-href"), "https://example.com/guide");
  assert.equal(externalLink.getAttribute("role"), "link");
  assert.equal(externalLink.getAttribute("tabindex"), "0");
  assert.equal(externalLink.getAttribute("aria-label"), "https://example.com/guide (opens in your browser)");

  assert.equal(deepLink.getAttribute("href"), null);
  assert.equal(deepLink.getAttribute("data-mermaid-href"), "worktreeview://thread/9");
  assert.equal(deepLink.getAttribute("aria-label"), "worktreeview://thread/9");

  assert.equal(codeLink.getAttribute("href"), null);
  assert.equal(codeLink.getAttribute("data-mermaid-href"), "src/auth.rs:18");
  assert.equal(codeLink.getAttribute("aria-label"), "Jump to src/auth.rs:18");

  assert.equal(rootCodeLink.getAttribute("href"), null);
  assert.equal(rootCodeLink.getAttribute("data-mermaid-href"), "Cargo.toml:12");
  assert.equal(rootCodeLink.getAttribute("aria-label"), "Jump to Cargo.toml:12");

  assert.equal(badLink.getAttribute("href"), null);
  assert.equal(badLink.getAttribute("target"), null);
  assert.equal(badLink.getAttribute("ping"), null);
  assert.equal(badLink.getAttribute("data-mermaid-href"), null);
  assert.equal(badLink.getAttribute("role"), null);
  assert.equal(badLink.getAttribute("tabindex"), null);
  assert.equal(badLink.getAttribute("aria-label"), null);
  assert.equal(badLink.getAttribute("class"), "custom");
  assert.equal(badInnerNode.getAttribute("class"), "node default");
  assert.equal(badInnerOnlyClickable.getAttribute("class"), null);
});

test("createMermaidQueue serializes tasks, skips pre-cancelled work, and recovers from errors", async () => {
  const queue = createMermaidQueue();
  const events: string[] = [];
  let releaseFirst!: () => void;
  const firstGate = new Promise<void>((resolve) => { releaseFirst = resolve; });

  const first = queue.enqueue(async () => {
    events.push("start:1");
    await firstGate;
    events.push("end:1");
    return "svg-1";
  }, () => false);

  let secondCancelled = false;
  const second = queue.enqueue(async () => {
    events.push("start:2");
    return "svg-2";
  }, () => secondCancelled);
  secondCancelled = true;

  const third = queue.enqueue(async () => {
    events.push("start:3");
    throw new Error("render boom");
  }, () => false);

  const fourth = queue.enqueue(async () => {
    events.push("start:4");
    return "svg-4";
  }, () => false);

  releaseFirst();
  assert.equal(await first, "svg-1");
  assert.equal(await second, null);
  await assert.rejects(third, /render boom/);
  assert.equal(await fourth, "svg-4");
  assert.deepEqual(events, ["start:1", "end:1", "start:3", "start:4"]);
});

test("setBoundedCacheEntry caps entries at MERMAID_CACHE_LIMIT and evicts oldest keys", () => {
  assert.equal(MERMAID_CACHE_LIMIT, 128);
  const cache = new Map<string, string>();
  for (let i = 0; i < MERMAID_CACHE_LIMIT + 10; i++) {
    setBoundedCacheEntry(cache, `k${i}`, `v${i}`);
  }
  assert.equal(cache.size, MERMAID_CACHE_LIMIT);
  assert.equal(cache.has("k0"), false);
  assert.equal(cache.has("k9"), false);
  assert.equal(cache.has("k10"), true);
  assert.equal(cache.has(`k${MERMAID_CACHE_LIMIT + 9}`), true);

  // Updating an existing key refreshes its recency before evicting the next oldest.
  setBoundedCacheEntry(cache, "k10", "v10-updated");
  setBoundedCacheEntry(cache, "newest", "v-newest");
  assert.equal(cache.size, MERMAID_CACHE_LIMIT);
  assert.equal(cache.get("k10"), "v10-updated");
  assert.equal(cache.has("k11"), false);
});

test("prepareMermaidDeepLinks preserves percent-encoded worktreeview URLs through Mermaid's sanitize-url and DOMPurify stages", () => {
  const localRequire = createRequire(import.meta.url);
  const mermaidRequire = createRequire(localRequire.resolve("mermaid"));
  const { sanitizeUrl } = mermaidRequire("@braintree/sanitize-url") as { sanitizeUrl: (url?: string) => string };

  const ampHashUrl = "worktreeview://review?path=/tmp/a%26b&file=src/foo%23bar.ts";
  const pctQuerySlashUrl = "worktreeview://review?path=/tmp/a%25b&file=src/a%3Fb%5Cc%20d.ts";
  const upperSchemeUrl = "WORKTREEVIEW://review?path=/tmp/x%26y";
  const seqLinkUrl = "worktreeview://review?path=/tmp/seq%26link&file=src/a%23b.ts";
  const seqJsonUrl = "worktreeview://review?path=/tmp/seq%25json&file=src/c%3Fd.ts";

  // Confirm installed @braintree/sanitize-url actually corrupts these when unshielded.
  assert.notEqual(sanitizeUrl(ampHashUrl), ampHashUrl);
  assert.notEqual(sanitizeUrl(pctQuerySlashUrl), pctQuerySlashUrl);

  const flowchart = [
    "flowchart LR",
    `  A["Open ${ampHashUrl}"]; click A "${ampHashUrl}" "Review link"`,
    `  click B href "${pctQuerySlashUrl}" "Other" _blank`,
    `  click C "${upperSchemeUrl}"`,
    `  click D "https://example.com/a%26b"`,
    `  click E "javascript:alert(1)"`,
    `  click F "worktreeview:missing-slashes"`,
  ].join("\n");

  const preparedFlow = prepareMermaidDeepLinks(flowchart);
  assert.equal(preparedFlow.restore.size, 3);
  // Node label text must stay verbatim and never be replaced with a placeholder.
  assert.ok(preparedFlow.code.includes(`A["Open ${ampHashUrl}"];`));
  // Non-deep-links remain untouched in the source.
  assert.ok(preparedFlow.code.includes('click D "https://example.com/a%26b"'));
  assert.ok(preparedFlow.code.includes('click E "javascript:alert(1)"'));
  assert.ok(preparedFlow.code.includes('click F "worktreeview:missing-slashes"'));

  const sequence = [
    "sequenceDiagram",
    `  link Alice: Open @ ${seqLinkUrl}`,
    `  links Bob: {"Review": "${seqJsonUrl}", "Docs": "https://example.com/a%26b"}`,
  ].join("\r\n");

  const preparedSeq = prepareMermaidDeepLinks(sequence);
  assert.equal(preparedSeq.restore.size, 2);
  assert.ok(preparedSeq.code.includes('"Docs":"https://example.com/a%26b"'));

  const expectedByRun: Array<{ restore: ReadonlyMap<string, string>; expected: string[] }> = [
    { restore: preparedFlow.restore, expected: [ampHashUrl, pctQuerySlashUrl, upperSchemeUrl] },
    { restore: preparedSeq.restore, expected: [seqLinkUrl, seqJsonUrl] },
  ];

  for (const { restore, expected } of expectedByRun) {
    const svg = new FakeSvgElement("svg");
    const restoredOutputs: string[] = [];
    for (const token of restore.keys()) {
      const afterMermaidSanitize = sanitizeUrl(token);
      assert.equal(afterMermaidSanitize, token);

      const hookEvent: MermaidPurifyAttrHookEvent = {
        attrName: "xlink:href",
        attrValue: afterMermaidSanitize,
      };
      preserveMermaidAllowlistedHref({ localName: "a" }, hookEvent);
      assert.equal(hookEvent.forceKeepAttr, true);

      const anchor = new FakeSvgElement("a", { "xlink:href": afterMermaidSanitize });
      svg.append(anchor);
    }

    scrubMermaidSvgElements(svg, restore);
    for (const child of svg.children) {
      assert.equal(child.getAttribute("href"), null);
      assert.equal(child.getAttribute("xlink:href"), null);
      restoredOutputs.push(child.getAttribute("data-mermaid-href") ?? "");
    }
    assert.deepEqual(restoredOutputs, expected);
  }
});

test("prepareMermaidDeepLinks and scrubMermaidSvgElements reject spoofed or non-deepLink placeholder restorations", () => {
  const plain = "flowchart LR\n  A --> B\n  click A \"https://example.com\"";
  const preparedPlain = prepareMermaidDeepLinks(plain);
  assert.equal(preparedPlain.code, plain);
  assert.equal(preparedPlain.restore.size, 0);

  // Control characters inside a deep link are never stashed.
  const withCtrl = "flowchart LR\n  click A \"worktreeview://review?path=/tmp/a\u0007b\"";
  const preparedCtrl = prepareMermaidDeepLinks(withCtrl);
  assert.equal(preparedCtrl.code, withCtrl);
  assert.equal(preparedCtrl.restore.size, 0);

  // Even if a restore map were given a non-deepLink or control-char target,
  // scrubMermaidSvgElements validates through classifyMermaidHref and strips it.
  const tamperedRestore = new Map<string, string>([
    ["worktreeview://__wtv-mermaid-link-fake-0__", "javascript:alert(1)"],
    ["worktreeview://__wtv-mermaid-link-fake-1__", "https://spoof.example/phish"],
    ["worktreeview://__wtv-mermaid-link-fake-2__", "worktreeview://review?path=/tmp/a\u0000b"],
  ]);
  const svg = new FakeSvgElement("svg");
  const links = Array.from(tamperedRestore.keys()).map((token) =>
    new FakeSvgElement("a", { href: token, class: "clickable" }),
  );
  svg.append(...links);
  scrubMermaidSvgElements(svg, tamperedRestore);

  for (const link of links) {
    assert.equal(link.getAttribute("href"), null);
    assert.equal(link.getAttribute("data-mermaid-href"), null);
    assert.equal(link.getAttribute("role"), null);
    assert.equal(link.getAttribute("class"), null);
  }
});
