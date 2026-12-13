import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync, symlinkSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { test } from "node:test";
import assert from "node:assert/strict";
import { buildUpdaterManifest, isDirectRun, matchUpdaterAssets } from "./build-updater-json.mjs";

// Matches the 25-asset inventory from v0.8.4 (bundles, signatures, DMGs,
// server tarballs, and checksums).
const v084Assets = [
  { id: 864384239, name: "WorktreeView-0.8.4-1.x86_64.rpm" },
  { id: 864384240, name: "WorktreeView-0.8.4-1.x86_64.rpm.sig" },
  { id: 864390001, name: "worktreeview-server-0.8.4-linux-amd64.tar.gz" },
  { id: 864390002, name: "worktreeview-server-0.8.4-linux-amd64.tar.gz.sha256" },
  { id: 864390003, name: "worktreeview-server-0.8.4-macos-arm64.tar.gz" },
  { id: 864390004, name: "worktreeview-server-0.8.4-macos-arm64.tar.gz.sha256" },
  { id: 864390005, name: "worktreeview-server-0.8.4-macos-x64.tar.gz" },
  { id: 864390006, name: "worktreeview-server-0.8.4-macos-x64.tar.gz.sha256" },
  { id: 864390007, name: "worktreeview-server-0.8.4-windows-x64.tar.gz" },
  { id: 864390008, name: "worktreeview-server-0.8.4-windows-x64.tar.gz.sha256" },
  { id: 864384323, name: "WorktreeView_0.8.4_aarch64.app.tar.gz" },
  { id: 864384324, name: "WorktreeView_0.8.4_aarch64.app.tar.gz.sig" },
  { id: 864384325, name: "WorktreeView_0.8.4_aarch64.dmg" },
  { id: 864384363, name: "WorktreeView_0.8.4_amd64.AppImage" },
  { id: 864384364, name: "WorktreeView_0.8.4_amd64.AppImage.sig" },
  { id: 864384121, name: "WorktreeView_0.8.4_amd64.deb" },
  { id: 864384122, name: "WorktreeView_0.8.4_amd64.deb.sig" },
  { id: 864393536, name: "WorktreeView_0.8.4_x64-setup.exe" },
  { id: 864393537, name: "WorktreeView_0.8.4_x64-setup.exe.sig" },
  { id: 864385524, name: "WorktreeView_0.8.4_x64.app.tar.gz" },
  { id: 864385525, name: "WorktreeView_0.8.4_x64.app.tar.gz.sig" },
  { id: 864385526, name: "WorktreeView_0.8.4_x64.dmg" },
  { id: 864393426, name: "WorktreeView_0.8.4_x64_en-US.msi" },
  { id: 864393427, name: "WorktreeView_0.8.4_x64_en-US.msi.sig" },
];

const v084Signatures = new Map([
  ["WorktreeView_0.8.4_aarch64.app.tar.gz.sig", "sig-darwin-arm64\n"],
  ["WorktreeView_0.8.4_x64.app.tar.gz.sig", "sig-darwin-x64\n"],
  ["WorktreeView_0.8.4_amd64.AppImage.sig", "sig-linux-appimage\n"],
  ["WorktreeView_0.8.4_amd64.deb.sig", "sig-linux-deb\n"],
  ["WorktreeView-0.8.4-1.x86_64.rpm.sig", "sig-linux-rpm\n"],
  ["WorktreeView_0.8.4_x64-setup.exe.sig", "sig-win-nsis\n"],
  ["WorktreeView_0.8.4_x64_en-US.msi.sig", "sig-win-msi\n"],
]);

test("builds the exact 11-key Tauri updater manifest using API asset URLs", () => {
  const manifest = buildUpdaterManifest({
    repo: "peteretelej/WorktreeView",
    version: "0.8.4",
    notes: "Release notes",
    pubDate: "2026-12-11T08:10:56.801Z",
    assets: v084Assets,
    signatures: v084Signatures,
  });

  assert.equal(manifest.version, "0.8.4");
  assert.equal(manifest.notes, "Release notes");
  assert.equal(manifest.pub_date, "2026-12-11T08:10:56.801Z");
  assert.deepEqual(Object.keys(manifest.platforms), [
    "darwin-aarch64",
    "darwin-aarch64-app",
    "darwin-x86_64",
    "darwin-x86_64-app",
    "linux-x86_64",
    "linux-x86_64-appimage",
    "linux-x86_64-deb",
    "linux-x86_64-rpm",
    "windows-x86_64",
    "windows-x86_64-nsis",
    "windows-x86_64-msi",
  ]);
  assert.deepEqual(manifest.platforms["darwin-aarch64"], {
    signature: "sig-darwin-arm64",
    url: "https://api.github.com/repos/peteretelej/WorktreeView/releases/assets/864384323",
  });
  assert.deepEqual(manifest.platforms["darwin-aarch64-app"], manifest.platforms["darwin-aarch64"]);
  assert.deepEqual(manifest.platforms["darwin-x86_64"], {
    signature: "sig-darwin-x64",
    url: "https://api.github.com/repos/peteretelej/WorktreeView/releases/assets/864385524",
  });
  assert.deepEqual(manifest.platforms["darwin-x86_64-app"], manifest.platforms["darwin-x86_64"]);
  assert.deepEqual(manifest.platforms["linux-x86_64"], {
    signature: "sig-linux-appimage",
    url: "https://api.github.com/repos/peteretelej/WorktreeView/releases/assets/864384363",
  });
  assert.deepEqual(manifest.platforms["linux-x86_64-appimage"], manifest.platforms["linux-x86_64"]);
  assert.deepEqual(manifest.platforms["linux-x86_64-deb"], {
    signature: "sig-linux-deb",
    url: "https://api.github.com/repos/peteretelej/WorktreeView/releases/assets/864384121",
  });
  assert.deepEqual(manifest.platforms["linux-x86_64-rpm"], {
    signature: "sig-linux-rpm",
    url: "https://api.github.com/repos/peteretelej/WorktreeView/releases/assets/864384239",
  });
  assert.deepEqual(manifest.platforms["windows-x86_64"], {
    signature: "sig-win-nsis",
    url: "https://api.github.com/repos/peteretelej/WorktreeView/releases/assets/864393536",
  });
  assert.deepEqual(manifest.platforms["windows-x86_64-nsis"], manifest.platforms["windows-x86_64"]);
  assert.deepEqual(manifest.platforms["windows-x86_64-msi"], {
    signature: "sig-win-msi",
    url: "https://api.github.com/repos/peteretelej/WorktreeView/releases/assets/864393426",
  });
});

test("matches prerelease asset names including RPM tilde formatting", () => {
  const prereleaseAssets = v084Assets.map((asset) => ({
    ...asset,
    name: asset.name.replace("0.8.4", asset.name.endsWith(".rpm") || asset.name.endsWith(".rpm.sig") ? "0.9.0~rc.1" : "0.9.0-rc.1"),
  }));
  const matched = matchUpdaterAssets(prereleaseAssets);
  assert.equal(matched.length, 7);
  assert.equal(matched.find((item) => item.target.suffix === ".x86_64.rpm")?.bundle.name, "WorktreeView-0.9.0~rc.1-1.x86_64.rpm");
  // Windows prerelease builds override bundle.windows.wix.version to the numeric
  // X.Y.Z base for MSI Product/@Version while tauri-bundler keeps the full
  // prerelease version in the .msi filename.
  assert.equal(matched.find((item) => item.target.suffix === ".msi")?.bundle.name, "WorktreeView_0.9.0-rc.1_x64_en-US.msi");
});

test("fails when a required platform bundle or signature is missing", () => {
  const withoutLinuxDeb = v084Assets.filter((asset) => asset.name !== "WorktreeView_0.8.4_amd64.deb");
  assert.throws(() => matchUpdaterAssets(withoutLinuxDeb), /_amd64\.deb/);

  const withoutSig = v084Assets.filter((asset) => asset.name !== "WorktreeView_0.8.4_x64-setup.exe.sig");
  assert.throws(() => matchUpdaterAssets(withoutSig), /Missing signature asset/);

  const emptySigs = new Map(v084Signatures);
  emptySigs.set("WorktreeView_0.8.4_amd64.AppImage.sig", "   \n");
  assert.throws(
    () => buildUpdaterManifest({
      repo: "peteretelej/WorktreeView",
      version: "0.8.4",
      notes: "",
      pubDate: "2026-12-11T08:10:56.801Z",
      assets: v084Assets,
      signatures: emptySigs,
    }),
    /Empty or missing signature payload/,
  );
});

test("fails when duplicate assets match the same updater target", () => {
  const duplicated = [
    ...v084Assets,
    { id: 999999999, name: "WorktreeView_0.8.4_x64_fr-FR.msi" },
  ];
  assert.throws(() => matchUpdaterAssets(duplicated), /Expected exactly 1 asset ending with "\.msi", found 2/);
});

test("runs CLI entrypoint when invoked through a symlink or junction", () => {
  const scriptsDir = path.dirname(fileURLToPath(import.meta.url));
  const scriptPath = path.join(scriptsDir, "build-updater-json.mjs");
  const scriptUrl = pathToFileURL(scriptPath).href;

  assert.equal(isDirectRun(scriptPath, scriptUrl), true);
  assert.equal(isDirectRun("", scriptUrl), false);
  assert.equal(isDirectRun(path.join(scriptsDir, "does-not-exist.mjs"), scriptUrl), false);

  const tmpDir = mkdtempSync(path.join(os.tmpdir(), "worktreeview-updater-link-"));
  try {
    const linkDir = path.join(tmpDir, "linked-scripts");
    symlinkSync(scriptsDir, linkDir, process.platform === "win32" ? "junction" : "dir");
    const linkedScript = path.join(linkDir, "build-updater-json.mjs");
    assert.equal(isDirectRun(linkedScript, scriptUrl), true);

    const run = spawnSync(process.execPath, [linkedScript], { encoding: "utf8" });
    assert.notEqual(run.status, 0);
    assert.match(run.stderr, /Usage: node scripts\/build-updater-json\.mjs/);
  } finally {
    rmSync(tmpDir, { recursive: true, force: true });
  }
});
