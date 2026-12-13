// Assembles Tauri's `latest.json` updater manifest once from a draft release's
// uploaded platform bundles and `.sig` files, avoiding the parallel write races
// in tauri-action's per-matrix `uploadUpdaterJson` step.
import { realpathSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

// Maps each release asset suffix to the Tauri updater platform keys it serves,
// matching the 11-key layout tauri-action produces with updaterJsonPreferNsis.
export const UPDATER_TARGETS = [
  { suffix: "_aarch64.app.tar.gz", platforms: ["darwin-aarch64", "darwin-aarch64-app"] },
  { suffix: "_x64.app.tar.gz", platforms: ["darwin-x86_64", "darwin-x86_64-app"] },
  { suffix: "_amd64.AppImage", platforms: ["linux-x86_64", "linux-x86_64-appimage"] },
  { suffix: "_amd64.deb", platforms: ["linux-x86_64-deb"] },
  { suffix: ".x86_64.rpm", platforms: ["linux-x86_64-rpm"] },
  { suffix: "_x64-setup.exe", platforms: ["windows-x86_64", "windows-x86_64-nsis"] },
  { suffix: ".msi", platforms: ["windows-x86_64-msi"] },
];

export function matchUpdaterAssets(assets) {
  const byName = new Map();
  for (const asset of assets) {
    if (asset && typeof asset.name === "string") {
      byName.set(asset.name, asset);
    }
  }

  return UPDATER_TARGETS.map((target) => {
    const matches = assets.filter((asset) => typeof asset?.name === "string" && asset.name.endsWith(target.suffix));
    if (matches.length !== 1) {
      const names = assets.map((asset) => asset?.name).filter(Boolean).join(", ");
      throw new Error(`Expected exactly 1 asset ending with "${target.suffix}", found ${matches.length} (available: ${names || "none"})`);
    }
    const bundle = matches[0];
    if (!Number.isSafeInteger(bundle.id) || bundle.id <= 0) {
      throw new Error(`Invalid GitHub asset id for "${bundle.name}": ${bundle.id}`);
    }
    const sigName = `${bundle.name}.sig`;
    const signatureAsset = byName.get(sigName);
    if (!signatureAsset || !Number.isSafeInteger(signatureAsset.id) || signatureAsset.id <= 0) {
      throw new Error(`Missing signature asset "${sigName}" for "${bundle.name}"`);
    }
    return { target, bundle, signatureAsset };
  });
}

export function buildUpdaterManifest({ repo, version, notes, pubDate, assets, signatures }) {
  if (!/^[A-Za-z0-9_.-]+\/[A-Za-z0-9_.-]+$/.test(repo ?? "")) {
    throw new Error(`Invalid repository "${repo ?? ""}"`);
  }
  if (!version || typeof version !== "string") {
    throw new Error(`Invalid version "${version ?? ""}"`);
  }
  if (!pubDate || typeof pubDate !== "string") {
    throw new Error(`Invalid pubDate "${pubDate ?? ""}"`);
  }

  const matched = matchUpdaterAssets(assets);
  const platforms = {};

  for (const { target, bundle, signatureAsset } of matched) {
    const rawSig = signatures instanceof Map ? signatures.get(signatureAsset.name) : signatures?.[signatureAsset.name];
    const signature = typeof rawSig === "string" ? rawSig.trim() : "";
    if (!signature) {
      throw new Error(`Empty or missing signature payload for "${signatureAsset.name}"`);
    }
    // API asset URLs stay valid across draft -> published transitions, unlike
    // draft browser_download_url paths containing `untagged-<hash>`.
    const url = `https://api.github.com/repos/${repo}/releases/assets/${bundle.id}`;
    for (const key of target.platforms) {
      platforms[key] = { signature, url };
    }
  }

  return {
    version,
    notes: typeof notes === "string" ? notes : "",
    pub_date: pubDate,
    platforms,
  };
}

function parseNextLink(linkHeader) {
  if (!linkHeader) return null;
  for (const part of linkHeader.split(",")) {
    const match = part.match(/<([^>]+)>;\s*rel="next"/);
    if (match) return match[1];
  }
  return null;
}

async function githubFetch(url, token, accept) {
  const response = await fetch(url, {
    headers: {
      authorization: `Bearer ${token}`,
      accept,
      "user-agent": "WorktreeView-Release",
      "x-github-api-version": "2022-11-28",
    },
    signal: AbortSignal.timeout(30_000),
  });
  if (!response.ok) {
    const body = await response.text().catch(() => "");
    throw new Error(`GitHub API ${response.status} for ${url}: ${body}`);
  }
  return response;
}

async function fetchReleaseAssets(repo, releaseId, token) {
  const assets = [];
  let nextUrl = `https://api.github.com/repos/${repo}/releases/${releaseId}/assets?per_page=100`;
  while (nextUrl) {
    const response = await githubFetch(nextUrl, token, "application/vnd.github+json");
    const page = await response.json();
    if (!Array.isArray(page)) {
      throw new Error(`Unexpected release assets response for release ${releaseId}`);
    }
    assets.push(...page);
    nextUrl = parseNextLink(response.headers.get("link"));
  }
  return assets;
}

function parseArgs(argv) {
  const args = {};
  for (let i = 0; i < argv.length; i += 1) {
    const flag = argv[i];
    if (!flag.startsWith("--")) {
      throw new Error(`Unexpected positional argument "${flag}"`);
    }
    const value = argv[i + 1];
    if (value === undefined || value.startsWith("--")) {
      throw new Error(`Missing value for ${flag}`);
    }
    args[flag.slice(2)] = value;
    i += 1;
  }
  return args;
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  const repo = args.repo;
  const releaseId = args["release-id"];
  const version = args.version;
  const outPath = args.out ?? "latest.json";
  const token = process.env.GH_TOKEN || process.env.GITHUB_TOKEN;

  if (!repo || !releaseId || !version) {
    throw new Error("Usage: node scripts/build-updater-json.mjs --repo <owner/repo> --release-id <id> --version <x.y.z[-pre]> [--out latest.json]");
  }
  if (!/^\d+$/.test(releaseId)) {
    throw new Error(`Invalid release id "${releaseId}"`);
  }
  if (!token) {
    throw new Error("GH_TOKEN or GITHUB_TOKEN is required");
  }

  const releaseRes = await githubFetch(
    `https://api.github.com/repos/${repo}/releases/${releaseId}`,
    token,
    "application/vnd.github+json",
  );
  const release = await releaseRes.json();
  const assets = await fetchReleaseAssets(repo, releaseId, token);
  const matched = matchUpdaterAssets(assets);

  const signatures = new Map();
  for (const { signatureAsset } of matched) {
    const sigRes = await githubFetch(
      `https://api.github.com/repos/${repo}/releases/assets/${signatureAsset.id}`,
      token,
      "application/octet-stream",
    );
    signatures.set(signatureAsset.name, await sigRes.text());
  }

  const manifest = buildUpdaterManifest({
    repo,
    version,
    notes: release.body ?? "",
    pubDate: new Date().toISOString(),
    assets,
    signatures,
  });

  writeFileSync(outPath, `${JSON.stringify(manifest, null, 2)}\n`);
  console.log(`Wrote updater manifest for ${version} (${Object.keys(manifest.platforms).length} platform keys) to ${outPath}`);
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

if (isDirectRun()) {
  await main();
}
