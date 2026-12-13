import { createContext, memo, useContext, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import Markdown, { type Components, type Options } from "react-markdown";
import remarkGfm from "remark-gfm";
import rehypeSanitize from "rehype-sanitize";
import {
  buildMermaidConfig,
  classifyMermaidHref,
  createMermaidQueue,
  markdownSchema,
  markdownUrlTransform,
  MERMAID_CACHE_LIMIT,
  prepareMermaidDeepLinks,
  rehypeNormalizeDeepLinkScheme,
  scrubMermaidSvgElements,
  setBoundedCacheEntry,
  withMermaidPurifyHook,
} from "./markdown-schema.ts";
import { parseCodeRef, type CodeRef } from "./comments.ts";
import { openExternalLink } from "./external.ts";
import { isDeepLinkHref, isExternalHref, parseHrefCodeRef } from "./markdownLinks.ts";

// Shared sanitized markdown renderer for comment bodies; GFM extensions
// (tables, strikethrough, task lists) match what agents routinely emit, and
// the schema is the audited default, so raw HTML and event handlers never
// reach the DOM.
//
// Two rich-value extensions layer on top of the plain render:
// - fenced ```mermaid blocks render serially through the lazy-loaded
//   mermaid engine in strict mode with htmlLabels locked off and SVG links
//   scrubbed into allowlisted delegated actions;
// - inline `path:line`, `path:start-end`, and `path:line@sha` spans that
//   look like file references become jump chips when a handler is given.

export type { CodeRef };

// Rendered diagrams are cached per theme+code (bounded to MERMAID_CACHE_LIMIT):
// the canvas surface re-renders documents on unrelated state updates, and
// re-running the async mermaid render would flash the placeholder and churn
// the SVG each time.
const mermaidCache = new Map<string, string>();
const mermaidRenderQueue = createMermaidQueue();

// The components map must keep a stable identity: react-markdown hands these
// functions to React as element types, so rebuilding the map per render would
// remount every `pre` and `code` (diagrams included) on each parent render.
// Values that vary per call site (the jump-chip handler) arrive by context.
const MARKDOWN_COMPONENTS: Components = {
  pre({ children }) {
    const child = Array.isArray(children) ? children[0] : children;
    const className = (child as { props?: { className?: string } })?.props?.className ?? "";
    if (className.includes("language-mermaid")) {
      const code = String((child as { props?: { children?: unknown } })?.props?.children ?? "");
      return <MermaidBlock code={code.replace(/\n$/, "")} />;
    }
    return <pre>{children}</pre>;
  },
  code: MarkdownCode,
  a: MarkdownLink,
};

const CodeRefContext = createContext<((ref: CodeRef, raw: string) => void) | null>(null);
const DeepLinkContext = createContext<((url: string) => void) | null>(null);

export const DeepLinkProvider = DeepLinkContext.Provider;

function MarkdownCode({ className, children }: { className?: string; children?: ReactNode }) {
  const onCodeRef = useContext(CodeRefContext);
  const raw = String(children);
  if (!className && onCodeRef) {
    const ref = parseCodeRef(raw);
    if (ref) {
      return <button type="button" className="code-ref" title={`Jump to ${ref.path}:${ref.start}`} onClick={() => onCodeRef(ref, raw)}>{raw}</button>;
    }
  }
  return <code className={className}>{children}</code>;
}

// Anchors never navigate the webview: `worktreeview:` links route through the
// app's deep-link resolver, other scheme links open in the user's browser,
// repo-relative links jump like code spans, and anything else stays inert.
function MarkdownLink({ href, children }: { href?: string; children?: ReactNode }) {
  const onCodeRef = useContext(CodeRefContext);
  const onDeepLink = useContext(DeepLinkContext);
  if (!href) return <a>{children}</a>;
  if (isDeepLinkHref(href)) {
    if (onDeepLink) {
      return <a href={href} className="deep-link" title={href} onClick={(event) => { event.preventDefault(); onDeepLink(href); }} onAuxClick={(event) => event.preventDefault()}>{children}</a>;
    }
    return <a title="This link does not resolve here">{children}</a>;
  }
  if (isExternalHref(href)) {
    // auxclick is guarded too: middle-click must not hand the page to the
    // webview's window machinery instead of the browser handoff.
    return <a href={href} title={`${href} (opens in your browser)`} onClick={(event) => { event.preventDefault(); void openExternalLink(href); }} onAuxClick={(event) => event.preventDefault()}>{children}</a>;
  }
  const ref = parseHrefCodeRef(href);
  if (ref && onCodeRef) {
    return <button type="button" className="code-ref" title={`Jump to ${ref.path}:${ref.start}`} onClick={() => onCodeRef(ref, href)}>{children}</button>;
  }
  return <a title="This link does not resolve here">{children}</a>;
}

// Diagram palettes are baked into each cached SVG, so a theme flip must
// reach MermaidBlock even where memoization skips unrelated re-renders;
// applyTheme pings this store after the root attribute lands.
type DiagramTheme = "dark" | "default";

function readDiagramTheme(): DiagramTheme {
  return document.documentElement.dataset.theme === "dark" ? "dark" : "default";
}
let diagramTheme = readDiagramTheme();
const diagramThemeListeners = new Set<() => void>();

export function diagramThemeChanged() {
  const next = readDiagramTheme();
  if (next === diagramTheme) return;
  diagramTheme = next;
  diagramThemeListeners.forEach((listener) => listener());
}

function useDiagramTheme(): DiagramTheme {
  return useSyncExternalStore((listener) => {
    diagramThemeListeners.add(listener);
    return () => diagramThemeListeners.delete(listener);
  }, () => diagramTheme);
}

function MermaidBlock({ code }: { code: string }) {
  const [svg, setSvg] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  const theme = useDiagramTheme();
  const onCodeRef = useContext(CodeRefContext);
  const onDeepLink = useContext(DeepLinkContext);
  // useLayoutEffect so a cached diagram is applied before the browser
  // paints: a remount would otherwise flash the placeholder for a frame.
  useLayoutEffect(() => {
    const cacheKey = `${theme}:${code}`;
    const cached = mermaidCache.get(cacheKey);
    if (cached) {
      setSvg(cached);
      setFailed(false);
      return;
    }
    let cancelled = false;
    // A fresh id per run keeps a superseded render from colliding with the
    // live one inside mermaid's global registry.
    const figureId = `mermaid-${Math.random().toString(36).slice(2)}`;
    setSvg(null);
    setFailed(false);
    void (async () => {
      try {
        const sanitizedSvg = await mermaidRenderQueue.enqueue(async () => {
          const cachedAfterWait = mermaidCache.get(cacheKey);
          if (cachedAfterWait) return cachedAfterWait;
          // Renders run serially because mermaid mutates global config across
          // awaits. buildMermaidConfig locks htmlLabels off even against
          // %%{init}%% directives, and scrubMermaidSvgElements strips
          // foreignObject and native SVG link navigation before DOM insertion.
          const [{ default: mermaid }, { default: DOMPurify }] = await Promise.all([
            import("mermaid"),
            import("dompurify"),
          ]);
          mermaid.initialize(buildMermaidConfig(theme));
          const prepared = prepareMermaidDeepLinks(code);
          const { svg: rendered } = await withMermaidPurifyHook(
            DOMPurify,
            () => mermaid.render(figureId, prepared.code),
          );
          const doc = new DOMParser().parseFromString(rendered, "text/html");
          const svgEl = doc.body.firstElementChild;
          if (doc.body.children.length !== 1 || !svgEl || svgEl.localName.toLowerCase() !== "svg") {
            throw new Error("Unexpected Mermaid render output");
          }
          scrubMermaidSvgElements(svgEl, prepared.restore);
          return svgEl.outerHTML;
        }, () => cancelled);
        if (!cancelled && sanitizedSvg !== null) {
          setBoundedCacheEntry(mermaidCache, cacheKey, sanitizedSvg, MERMAID_CACHE_LIMIT);
          setSvg(sanitizedSvg);
        }
      } catch {
        if (!cancelled) setFailed(true);
      }
    })();
    return () => { cancelled = true; };
  }, [code, theme]);

  function activateMermaidLink(href: string) {
    const action = classifyMermaidHref(href);
    if (!action) return;
    if (action.kind === "deepLink") {
      if (onDeepLink) onDeepLink(action.href);
      return;
    }
    if (action.kind === "external") {
      void openExternalLink(action.href);
      return;
    }
    if (onCodeRef) onCodeRef(action.ref, action.raw);
  }

  if (failed) return <pre className="mermaid-fallback"><code>{code}</code></pre>;
  return svg === null
    ? <div className="mermaid-loading">Rendering diagram…</div>
    : <div
      className="mermaid-figure"
      onClick={(event) => {
        const link = event.target instanceof Element ? event.target.closest("[data-mermaid-href]") : null;
        if (!link) return;
        event.preventDefault();
        activateMermaidLink(link.getAttribute("data-mermaid-href") ?? "");
      }}
      onAuxClick={(event) => {
        if (event.target instanceof Element && event.target.closest("[data-mermaid-href]")) {
          event.preventDefault();
        }
      }}
      onKeyDown={(event) => {
        if (event.key !== "Enter" || event.defaultPrevented) return;
        const link = event.target instanceof Element ? event.target.closest("[data-mermaid-href]") : null;
        if (!link) return;
        event.preventDefault();
        activateMermaidLink(link.getAttribute("data-mermaid-href") ?? "");
      }}
      dangerouslySetInnerHTML={{ __html: svg }}
    />;
}

const REMARK_PLUGINS: Options["remarkPlugins"] = [remarkGfm];
const REHYPE_PLUGINS: Options["rehypePlugins"] = [rehypeNormalizeDeepLinkScheme, [rehypeSanitize, markdownSchema]];

function CommentBodyImpl({ text, onCodeRef }: { text: string; onCodeRef?: (ref: CodeRef, raw: string) => void }) {
  // Read through a ref so the memo below can compare text alone; the
  // wrapper identity stays stable across renders.
  const handlerRef = useRef(onCodeRef);
  handlerRef.current = onCodeRef;
  const hasHandler = onCodeRef !== undefined;
  const handler = useMemo(() => (hasHandler
    ? (ref: CodeRef, raw: string) => handlerRef.current?.(ref, raw)
    : null), [hasHandler]);
  return <div className="comment-body"><CodeRefContext.Provider value={handler}><Markdown
    remarkPlugins={REMARK_PLUGINS}
    rehypePlugins={REHYPE_PLUGINS}
    urlTransform={markdownUrlTransform}
    components={MARKDOWN_COMPONENTS}
  >{text}</Markdown></CodeRefContext.Provider></div>;
}

// Comment bodies re-render on every unrelated app state update; equal text
// must skip the markdown re-parse and everything under it.
export const CommentBody = memo(CommentBodyImpl, (a, b) => a.text === b.text && (a.onCodeRef !== undefined) === (b.onCodeRef !== undefined));
