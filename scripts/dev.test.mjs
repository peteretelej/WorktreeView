import { test } from "node:test";
import assert from "node:assert/strict";
import { isCheckoutDevBinary, parseLsofTextPaths, parsePidList, targetDirPrefix } from "./dev.mjs";

test("matches Windows dev binaries literally even with quotes, brackets, and wildcards in the path", () => {
  const checkout = "D:\\code\\peter's [work] $1 *?\\WorktreeView";
  assert.equal(targetDirPrefix(checkout, "win32"), "D:\\code\\peter's [work] $1 *?\\WorktreeView\\src-tauri\\target\\");
  assert.equal(
    isCheckoutDevBinary("d:\\code\\peter's [work] $1 *?\\worktreeview\\src-tauri\\target\\debug\\WorktreeView.exe", checkout, "win32"),
    true,
  );
  // Wildcard characters in checkout path must not match unrelated directories.
  assert.equal(
    isCheckoutDevBinary("D:\\code\\peter's x $1 ab\\WorktreeView\\src-tauri\\target\\debug\\worktreeview.exe", checkout, "win32"),
    false,
  );
  // Sibling target dirs, installed binaries, and helper binaries stay untouched.
  assert.equal(
    isCheckoutDevBinary("D:\\code\\peter's [work] $1 *?\\WorktreeView\\src-tauri\\target2\\debug\\worktreeview.exe", checkout, "win32"),
    false,
  );
  assert.equal(
    isCheckoutDevBinary("D:\\code\\peter's [work] $1 *?\\WorktreeView\\src-tauri\\target\\debug\\worktreeview-server.exe", checkout, "win32"),
    false,
  );
  assert.equal(
    isCheckoutDevBinary("C:\\Program Files\\WorktreeView\\worktreeview.exe", checkout, "win32"),
    false,
  );
});

test("matches Linux and macOS dev binaries literally with regex metacharacters and (deleted) suffix", () => {
  const checkout = "/home/user/repo.(a+b)[1]$2/WorktreeView";
  assert.equal(targetDirPrefix(checkout, "linux"), "/home/user/repo.(a+b)[1]$2/WorktreeView/src-tauri/target/");
  assert.equal(
    isCheckoutDevBinary("/home/user/repo.(a+b)[1]$2/WorktreeView/src-tauri/target/debug/worktreeview", checkout, "linux"),
    true,
  );
  assert.equal(
    isCheckoutDevBinary("/home/user/repo.(a+b)[1]$2/WorktreeView/src-tauri/target/debug/worktreeview (deleted)", checkout, "linux"),
    true,
  );
  // Unrelated processes or path traversal outside target/ are rejected.
  assert.equal(
    isCheckoutDevBinary("/home/user/repo.(a+b)[1]$2/WorktreeView/src-tauri/target/debug/worktreeview-server", checkout, "darwin"),
    false,
  );
  assert.equal(
    isCheckoutDevBinary("/home/user/repo.(a+b)[1]$2/WorktreeView/src-tauri/target/debug/../../other/worktreeview", checkout, "linux"),
    false,
  );
  assert.equal(
    isCheckoutDevBinary("/home/user/repoX(a+b)[1]$2/WorktreeView/src-tauri/target/debug/worktreeview", checkout, "linux"),
    false,
  );
  assert.equal(
    isCheckoutDevBinary("/Applications/WorktreeView.app/Contents/MacOS/worktreeview", checkout, "darwin"),
    false,
  );
});

test("parses numeric pid lists while excluding self and non-numeric noise", () => {
  assert.deepEqual(parsePidList("101\n 202 \r\nnot-a-pid\n0\n-5\n303\n", 202), [101, 303]);
  assert.deepEqual(parsePidList("", 100), []);
});

test("extracts executable paths from lsof -Fn output", () => {
  const sample = [
    "p4242",
    "ftxt",
    "n/Users/dev/WorktreeView/src-tauri/target/debug/worktreeview",
    "ftxt",
    "n/usr/lib/dyld",
    "f0",
    "n/dev/null",
  ].join("\n");
  assert.deepEqual(parseLsofTextPaths(sample), [
    "/Users/dev/WorktreeView/src-tauri/target/debug/worktreeview",
    "/usr/lib/dyld",
    "/dev/null",
  ]);
});
