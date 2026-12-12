import { test } from "node:test";
import assert from "node:assert/strict";
import { unified } from "unified";
import remarkParse from "remark-parse";
import remarkRehype from "remark-rehype";
import rehypeSanitize from "rehype-sanitize";
import { markdownSchema, markdownUrlTransform, rehypeNormalizeDeepLinkScheme } from "./markdown-schema.ts";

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
