import { test } from "node:test";
import assert from "node:assert/strict";
import {
  HUNK_TOKENIZE_LINE_LIMIT,
  hunkSideSources,
  languageForPath,
  resetHighlightForTest,
  sideContent,
  splitWhitespace,
  tokenizeHunk,
  tokenizeHunkSides,
  type HighlightHunk,
  type TokenLine,
  type TokenizeRequest,
  type TokenizeResponse,
} from "./highlight.ts";

function line(text: string) {
  return { text, oldLine: null, newLine: null };
}

test("file extensions map to the supported language set", () => {
  assert.equal(languageForPath("src/App.tsx"), "tsx");
  assert.equal(languageForPath("src/diff.ts"), "typescript");
  assert.equal(languageForPath("bin/cli.mjs"), "javascript");
  assert.equal(languageForPath("web/comp.jsx"), "jsx");
  assert.equal(languageForPath("main.go"), "go");
  assert.equal(languageForPath("Program.cs"), "csharp");
  assert.equal(languageForPath("alloc.c"), "c");
  assert.equal(languageForPath("alloc.h"), "c");
  assert.equal(languageForPath("graph.cc"), "cpp");
  assert.equal(languageForPath("graph.CPP"), "cpp");
  assert.equal(languageForPath("graph.hpp"), "cpp");
  assert.equal(languageForPath("tool.pyi"), "python");
  assert.equal(languageForPath("Main.kt"), "kotlin");
  assert.equal(languageForPath("Lib.kts"), "kotlin");
  assert.equal(languageForPath("App.java"), "java");
  assert.equal(languageForPath("src-tauri/src/store.rs"), "rust");
  assert.equal(languageForPath("styles/main.css"), "css");
  assert.equal(languageForPath("notes.md"), "markdown");
  assert.equal(languageForPath("config/settings.json"), "json");
  assert.equal(languageForPath("deploy/app.yml"), "yaml");
  assert.equal(languageForPath("Cargo.toml"), "toml");
  assert.equal(languageForPath("review.patch"), "diff");
  assert.equal(languageForPath("scripts/bootstrap.sh"), "shellscript");
});

test("extensionless tool files map by filename", () => {
  assert.equal(languageForPath("deploy/Dockerfile"), "dockerfile");
  assert.equal(languageForPath("Makefile"), "makefile");
  assert.equal(languageForPath("src/Makefile.am"), null);
});

test("files without a supported extension stay unhighlighted", () => {
  assert.equal(languageForPath(".gitignore"), null);
  assert.equal(languageForPath("README"), null);
  assert.equal(languageForPath(""), null);
});

test("windows-style path separators still expose the extension", () => {
  assert.equal(languageForPath("src\\app\\Main.kt"), "kotlin");
});

test("hunk sides split by marker and keep order", () => {
  const context = line(" unchanged");
  const removal = line("-removed");
  const addition = line("+added");
  const meta = line("\\ No newline at end of file");
  const sides = hunkSideSources([context, removal, addition, meta]);
  assert.deepEqual(sides.old, [context, removal]);
  assert.deepEqual(sides.new, [context, addition]);
});

test("hunk side content strips the diff marker", () => {
  assert.equal(sideContent(line("+const x = 1;")), "const x = 1;");
  assert.equal(sideContent(line(" keep")), "keep");
});

test("splitWhitespace keeps plain text untouched as one part", () => {
  assert.deepEqual(splitWhitespace("hello", true, 0), { parts: [{ text: "hello" }], endColumn: 5 });
  assert.deepEqual(splitWhitespace("", true, 0), { parts: [], endColumn: 0 });
});

test("splitWhitespace renders line-final spaces as glyphs", () => {
  assert.deepEqual(splitWhitespace("x  ", true, 0), { parts: [{ text: "x" }, { glyph: "··" }], endColumn: 3 });
  assert.deepEqual(splitWhitespace("a  b  ", true, 0), { parts: [{ text: "a  b" }, { glyph: "··" }], endColumn: 6 });
});

test("splitWhitespace only glyphs spaces before the line end", () => {
  assert.deepEqual(splitWhitespace("x  ", false, 0), { parts: [{ text: "x  " }], endColumn: 3 });
});

test("splitWhitespace renders trailing spaces before CR on CRLF lines", () => {
  assert.deepEqual(
    splitWhitespace("const x = 1;  \r", true, 0),
    { parts: [{ text: "const x = 1;" }, { glyph: "··" }, { text: "\r" }], endColumn: 15 },
  );
  assert.deepEqual(
    splitWhitespace("x  \r", false, 0),
    { parts: [{ text: "x  \r" }], endColumn: 4 },
  );
  assert.deepEqual(
    splitWhitespace("\tx  \r", true, 0),
    { parts: [{ glyph: "→   " }, { text: "x" }, { glyph: "··" }, { text: "\r" }], endColumn: 8 },
  );
});

test("splitWhitespace pads tabs to the next 4-column stop", () => {
  assert.deepEqual(splitWhitespace("\t", true, 0), { parts: [{ glyph: "→   " }], endColumn: 4 });
  assert.deepEqual(splitWhitespace("\t", true, 1), { parts: [{ glyph: "→  " }], endColumn: 4 });
  assert.deepEqual(splitWhitespace("\t", true, 3), { parts: [{ glyph: "→" }], endColumn: 4 });
  assert.deepEqual(splitWhitespace("\t", true, 4), { parts: [{ glyph: "→   " }], endColumn: 8 });
});

test("splitWhitespace pads consecutive tabs from the running column", () => {
  assert.deepEqual(
    splitWhitespace("a\t\tb", true, 0),
    { parts: [{ text: "a" }, { glyph: "→  " }, { glyph: "→   " }, { text: "b" }], endColumn: 9 },
  );
  assert.deepEqual(splitWhitespace("\t\t", true, 1), { parts: [{ glyph: "→  " }, { glyph: "→   " }], endColumn: 8 });
});

test("splitWhitespace threads the column across a line with tabs", () => {
  const first = splitWhitespace("a\tb", true, 0);
  assert.deepEqual(first, { parts: [{ text: "a" }, { glyph: "→  " }, { text: "b" }], endColumn: 5 });
  const second = splitWhitespace("\tc", true, first.endColumn);
  assert.deepEqual(second, { parts: [{ glyph: "→  " }, { text: "c" }], endColumn: 9 });
});

test("hunks past the line cap tokenize to nothing instead of burning the engine", async () => {
  const oversized = [{ text: "@@ -1,2 +1,2 @@" }];
  for (let i = 0; i < 10_001; i++) oversized.push(line(`+line ${i}`));
  const result = await tokenizeHunk(oversized, "typescript");
  assert.equal(result, null);
});

function withStubWorker(
  run: (harness: { posted: TokenizeRequest[]; reply: (response: TokenizeResponse) => void }) => Promise<void>,
  onPost?: (message: TokenizeRequest) => void,
) {
  const originalWorker = globalThis.Worker;
  const posted: TokenizeRequest[] = [];
  let onmessage: ((event: MessageEvent<TokenizeResponse>) => void) | null = null;
  class StubWorker {
    set onmessage(handler: ((event: MessageEvent<TokenizeResponse>) => void) | null) { onmessage = handler; }
    get onmessage() { return onmessage; }
    onerror: ((event: Event) => void) | null = null;
    postMessage(message: TokenizeRequest) {
      onPost?.(message);
      posted.push(message);
    }
  }
  resetHighlightForTest();
  globalThis.Worker = StubWorker as unknown as typeof Worker;
  return run({
    posted,
    reply(response) {
      onmessage?.({ data: response } as MessageEvent<TokenizeResponse>);
    },
  }).finally(() => {
    globalThis.Worker = originalWorker;
    resetHighlightForTest();
  });
}

test("cancelling the first requester does not poison co-requesters or future cache hits", async () => {
  await withStubWorker(async ({ posted, reply }) => {
    const hunk = [line("+const x = 1;")];
    const expected: HighlightHunk = {
      old: [],
      new: [[{ content: "const x = 1;", italic: false, bold: false, underline: false }]],
    };
    let aCancelled = false;
    const pA = tokenizeHunk(hunk, "typescript", () => aCancelled);
    const pB = tokenizeHunk(hunk, "typescript", () => false);
    assert.equal(posted.length, 1);

    aCancelled = true;
    reply({ id: posted[0].id, result: expected });

    assert.equal(await pA, null);
    assert.deepEqual(await pB, expected);

    const pC = tokenizeHunk(hunk, "typescript");
    assert.equal(posted.length, 1);
    assert.deepEqual(await pC, expected);
  });
});

test("a pre-cancelled caller never inserts a null entry that blocks a same-tick caller", async () => {
  await withStubWorker(async ({ posted, reply }) => {
    const hunk = [line("+const y = 2;")];
    const expected: HighlightHunk = {
      old: [],
      new: [[{ content: "const y = 2;", italic: false, bold: false, underline: false }]],
    };
    const pA = tokenizeHunk(hunk, "typescript", () => true);
    const pB = tokenizeHunk(hunk, "typescript", () => false);
    assert.equal(posted.length, 1);

    reply({ id: posted[0].id, result: expected });

    assert.equal(await pA, null);
    assert.deepEqual(await pB, expected);
  });
});

test("a synchronous postMessage throw resolves null, evicts the cache entry, and allows a retry", async () => {
  let shouldThrow = true;
  await withStubWorker(
    async ({ posted, reply }) => {
      const hunk = [line("+const z = 3;")];
      const expected: HighlightHunk = {
        old: [],
        new: [[{ content: "const z = 3;", italic: false, bold: false, underline: false }]],
      };
      assert.equal(await tokenizeHunk(hunk, "typescript"), null);
      assert.equal(posted.length, 0);

      shouldThrow = false;
      const retry = tokenizeHunk(hunk, "typescript");
      assert.equal(posted.length, 1);
      reply({ id: posted[0].id, result: expected });
      assert.deepEqual(await retry, expected);
    },
    () => {
      if (shouldThrow) throw new Error("postMessage failed");
    },
  );
});

test("tokenizeHunkSides deduplicates identical sides, skips empty sides, and enforces the line cap", async () => {
  const fakeTokenize = (calls: string[]) => async (code: string): Promise<TokenLine[]> => {
    calls.push(code);
    return code.split("\n").map((content) => [{ content, italic: false, bold: false, underline: false }]);
  };

  const contextCalls: string[] = [];
  const contextResult = await tokenizeHunkSides([line(" const a = 1;"), line(" const b = 2;")], fakeTokenize(contextCalls));
  assert.deepEqual(contextCalls, ["const a = 1;\nconst b = 2;"]);
  assert.ok(contextResult !== null);
  assert.strictEqual(contextResult.old, contextResult.new);
  assert.equal(contextResult.new.length, 2);

  const addCalls: string[] = [];
  const addResult = await tokenizeHunkSides([line("+added one"), line("+added two")], fakeTokenize(addCalls));
  assert.deepEqual(addCalls, ["added one\nadded two"]);
  assert.ok(addResult !== null);
  assert.deepEqual(addResult.old, []);
  assert.equal(addResult.new.length, 2);

  const delCalls: string[] = [];
  const delResult = await tokenizeHunkSides([line("-removed")], fakeTokenize(delCalls));
  assert.deepEqual(delCalls, ["removed"]);
  assert.ok(delResult !== null);
  assert.equal(delResult.old.length, 1);
  assert.deepEqual(delResult.new, []);

  const diffCalls: string[] = [];
  const diffResult = await tokenizeHunkSides([line(" keep"), line("-old"), line("+new")], fakeTokenize(diffCalls));
  assert.deepEqual(diffCalls, ["keep\nold", "keep\nnew"]);
  assert.ok(diffResult !== null);
  assert.notStrictEqual(diffResult.old, diffResult.new);

  const emptyCalls: string[] = [];
  const emptyResult = await tokenizeHunkSides([], fakeTokenize(emptyCalls));
  assert.deepEqual(emptyCalls, []);
  assert.deepEqual(emptyResult, { old: [], new: [] });

  const capCalls: string[] = [];
  const oversized = Array.from({ length: HUNK_TOKENIZE_LINE_LIMIT + 1 }, (_, i) => line(`+line ${i}`));
  const capResult = await tokenizeHunkSides(oversized, fakeTokenize(capCalls));
  assert.deepEqual(capCalls, []);
  assert.equal(capResult, null);
});
