// `tauri dev` needs vite's port and build.devUrl to agree, but the fixed
// port collides whenever another dev instance (or another worktree's
// session) is already running. This launcher picks the first free port and
// pins both sides to it via a config overlay, so `npm run dev` always
// starts. Pin a port yourself with WORKTREEVIEW_DEV_PORT.
import net from "node:net";
import os from "node:os";
import path from "node:path";
import { createHash } from "node:crypto";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";
import { mkdtempSync, readdirSync, readlinkSync, realpathSync, rmSync, writeFileSync } from "node:fs";

const root = path.dirname(path.dirname(fileURLToPath(import.meta.url)));
const cliPath = path.join(root, "node_modules", "@tauri-apps", "cli", "tauri.js");

function canBind(host, port) {
  return new Promise((resolve) => {
    const server = net.createServer();
    server.once("error", (error) => resolve(error.code === "EADDRNOTAVAIL"));
    server.once("listening", () => server.close(() => resolve(true)));
    server.listen(port, host);
  });
}

// Both loopback stacks must take the port: vite binds `localhost`, which
// resolves to ::1 first on Windows, so a port held on ::1 alone is busy
// even though 127.0.0.1 accepts a probe. EADDRNOTAVAIL on ::1 means this
// host has no IPv6 loopback at all, which counts as free.
async function isFree(port) {
  if (!(await canBind("127.0.0.1", port))) return false;
  return canBind("::1", port);
}

export function targetDirPrefix(checkoutRoot, platform = process.platform) {
  if (platform === "win32") {
    const base = path.win32.normalize(path.win32.join(checkoutRoot, "src-tauri", "target"));
    return base.endsWith("\\") ? base : `${base}\\`;
  }
  const base = path.posix.normalize(path.posix.join(checkoutRoot, "src-tauri", "target"));
  return base.endsWith("/") ? base : `${base}/`;
}

export function isCheckoutDevBinary(exePath, checkoutRoot, platform = process.platform) {
  if (typeof exePath !== "string" || exePath.length === 0) return false;
  const prefix = targetDirPrefix(checkoutRoot, platform);
  if (platform === "win32") {
    const normalized = path.win32.normalize(exePath);
    if (!normalized.toLowerCase().startsWith(prefix.toLowerCase())) return false;
    const base = path.win32.basename(normalized).toLowerCase();
    return base === "worktreeview.exe" || base === "worktreeview";
  }
  // Linux appends ` (deleted)` to `/proc/<pid>/exe` when the running binary has
  // been replaced on disk by a newer build.
  const cleaned = exePath.endsWith(" (deleted)") ? exePath.slice(0, -" (deleted)".length) : exePath;
  const normalized = path.posix.normalize(cleaned);
  if (!normalized.startsWith(prefix)) return false;
  return path.posix.basename(normalized) === "worktreeview";
}

export function parsePidList(stdout, selfPid = process.pid) {
  const pids = [];
  for (const token of (stdout ?? "").split(/\s+/)) {
    if (!/^\d+$/.test(token)) continue;
    const pid = Number(token);
    if (Number.isSafeInteger(pid) && pid > 0 && pid !== selfPid) {
      pids.push(pid);
    }
  }
  return pids;
}

export function parseLsofTextPaths(stdout) {
  const paths = [];
  for (const line of (stdout ?? "").split(/\r?\n/)) {
    if (line.startsWith("n/")) {
      paths.push(line.slice(1));
    }
  }
  return paths;
}

export function lsofSpawnOptions(env = process.env) {
  return {
    encoding: "utf8",
    // Force a UTF-8 locale so macOS lsof prints non-ASCII path bytes verbatim
    // instead of escaping them as \xNN under C/POSIX or unset locales.
    env: { ...env, LC_ALL: "en_US.UTF-8" },
  };
}

function canonicalPath(filePath) {
  try {
    return realpathSync(filePath);
  } catch {
    return path.resolve(filePath);
  }
}

export function isDirectRun(entryArg = process.argv[1], moduleUrl = import.meta.url) {
  if (!entryArg) return false;
  return canonicalPath(entryArg) === canonicalPath(fileURLToPath(moduleUrl));
}

// Tray residency keeps a dev app alive after its window closes, so a bare
// restart would hand the launch to the stale binary instead of the new
// build. Stop only this checkout's app, matched by its literal target-directory
// prefix, so the installed app and other worktrees are never touched.
function stopStaleApp(checkoutRoot = root) {
  if (process.platform === "win32") {
    const prefix = targetDirPrefix(checkoutRoot, "win32");
    const script = "$prefix = $env:WV_DEV_TARGET_DIR; Get-Process worktreeview -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase) } | ForEach-Object { $_.Id; Stop-Process -Force -Id $_.Id }";
    const result = spawnSync("powershell", ["-NoProfile", "-NonInteractive", "-Command", script], {
      encoding: "utf8",
      env: { ...process.env, WV_DEV_TARGET_DIR: prefix },
    });
    const pids = parsePidList(result.stdout);
    if (pids.length > 0) {
      console.log(`Stopped this checkout's running dev app (pid ${pids.join(", ")}) so the new build takes over.`);
    }
    return;
  }

  if (process.platform === "linux") {
    let entries;
    try {
      entries = readdirSync("/proc");
    } catch {
      return;
    }
    const stopped = [];
    for (const entry of entries) {
      if (!/^\d+$/.test(entry)) continue;
      const pid = Number(entry);
      if (!Number.isSafeInteger(pid) || pid <= 0 || pid === process.pid) continue;
      let exe;
      try {
        exe = readlinkSync(`/proc/${entry}/exe`);
      } catch {
        continue;
      }
      if (!isCheckoutDevBinary(exe, checkoutRoot, "linux")) continue;
      try {
        process.kill(pid, "SIGTERM");
        stopped.push(pid);
      } catch {
        // Process exited between readlink and kill.
      }
    }
    if (stopped.length > 0) {
      console.log(`Stopped this checkout's running dev app (pid ${stopped.join(", ")}) so the new build takes over.`);
    }
    return;
  }

  if (process.platform === "darwin") {
    const listed = spawnSync("pgrep", ["-x", "worktreeview"], { encoding: "utf8" });
    if (listed.error) return;
    const stopped = [];
    for (const pid of parsePidList(listed.stdout)) {
      const lsof = spawnSync("lsof", ["-p", String(pid), "-a", "-d", "txt", "-Fn"], lsofSpawnOptions());
      if (lsof.error || lsof.status !== 0) continue;
      const paths = parseLsofTextPaths(lsof.stdout);
      if (!paths.some((exe) => isCheckoutDevBinary(exe, checkoutRoot, "darwin"))) continue;
      try {
        process.kill(pid, "SIGTERM");
        stopped.push(pid);
      } catch {
        // Process exited between lsof and kill.
      }
    }
    if (stopped.length > 0) {
      console.log(`Stopped this checkout's running dev app (pid ${stopped.join(", ")}) so the new build takes over.`);
    }
  }
}

async function main() {
  const basePort = Number(process.env.WORKTREEVIEW_DEV_PORT) || 1420;
  // The HMR socket rides the next port when TAURI_DEV_HOST is set, so the
  // pair must be free together.
  const needsPair = Boolean(process.env.TAURI_DEV_HOST);
  let port = basePort;
  while (true) {
    const first = await isFree(port);
    const second = !needsPair || (first && (await isFree(port + 1)));
    if (first && second) break;
    port += 1;
  }

  // A private per-run directory keeps the overlay from following a planted
  // symlink or colliding with a squatter file in a shared temp location.
  const overlayDir = mkdtempSync(path.join(os.tmpdir(), "worktreeview-dev-"));
  const overlayPath = path.join(overlayDir, "dev-url-overlay.json");
  // A distinct dev identifier keeps the dev build out of the installed app's
  // single-instance registration (Windows keys that mutex on the identifier),
  // and the per-checkout hash keeps two parallel dev checkouts registered
  // separately while a same-checkout relaunch still focuses the running app.
  const checkoutKey = createHash("sha256").update(root.toLowerCase()).digest("hex").slice(0, 8);
  writeFileSync(overlayPath, JSON.stringify({
    build: { devUrl: `http://localhost:${port}` },
    identifier: `com.etelej.worktreeview.dev-${checkoutKey}`,
  }));

  if (port !== basePort) {
    console.log(`Port ${basePort} is busy; starting the dev server on ${port}.`);
  }

  stopStaleApp();

  const child = spawn(
    process.execPath,
    [cliPath, "dev", "--config", overlayPath],
    { stdio: "inherit", env: { ...process.env, WORKTREEVIEW_DEV_PORT: String(port) }, cwd: root },
  );

  function cleanup() {
    try { rmSync(overlayDir, { recursive: true, force: true }); } catch { /* best effort */ }
  }

  child.on("exit", (code) => {
    cleanup();
    process.exitCode = code ?? 0;
  });
  for (const signal of ["SIGINT", "SIGTERM"]) {
    process.on(signal, () => {
      child.kill(signal);
      cleanup();
    });
  }
}

if (isDirectRun()) {
  await main();
}
