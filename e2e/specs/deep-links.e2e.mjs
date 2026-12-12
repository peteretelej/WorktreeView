import { spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import { mkdirSync, rmSync, writeFileSync } from "node:fs";
import path from "node:path";

const fixtureRoot = "/tmp/worktreeview-e2e-fixtures";
const gitHome = "/tmp/worktreeview-e2e-git-home";
const repoPath = path.join(fixtureRoot, "deep-link-confirm");

function git(args, cwd) {
  const forbidden = new Set(["clone", "fetch", "pull", "push"]);
  if (args.some((argument) => forbidden.has(argument))) throw new Error("remote Git operations are forbidden");
  const result = spawnSync("git", ["-c", "core.hooksPath=/dev/null", "-C", cwd, ...args], {
    encoding: "utf8",
    env: {
      ...process.env,
      HOME: gitHome,
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_CONFIG_GLOBAL: "/dev/null",
    },
  });
  if (result.status !== 0) throw new Error(`git ${args.join(" ")} failed: ${result.stderr}`);
  return result.stdout.trim();
}

function createRepositoryWithFile(directory, fileName, content, branch = "main") {
  rmSync(directory, { recursive: true, force: true });
  mkdirSync(directory, { recursive: true });
  git(["init", "-q", "-b", branch], directory);
  writeFileSync(path.join(directory, fileName), content);
  git(["add", fileName], directory);
  git([
    "-c", "user.name=WorktreeView E2E",
    "-c", "user.email=e2e@example.invalid",
    "commit", "-q", "-m", "initial",
  ], directory);
}

function sendWarmDeepLink(url) {
  const result = spawnSync("/app/worktreeview", [url], {
    env: process.env,
    encoding: "utf8",
    timeout: 15_000,
  });
  assert.equal(result.error, undefined, `warm deep-link invocation failed: ${result.error?.message ?? ""}`);
  assert.equal(
    result.status,
    0,
    `warm deep-link exited with status ${result.status}: stderr=${result.stderr ?? ""}`,
  );
}

async function projectPaths() {
  const paths = [];
  for (const row of await $$("nav.project-list button")) paths.push(await row.getAttribute("title"));
  return paths;
}

async function waitForPulseTab(expectedLabel) {
  await browser.waitUntil(async () => await browser.execute((label) => {
    const active = document.querySelector('.portal-tabs button[role="tab"][aria-selected="true"]');
    return Boolean(active?.textContent?.includes(label));
  }, expectedLabel), { timeoutMsg: `Pulse ${expectedLabel} tab did not become active` });
}

describe("worktreeview:// deep links", () => {
  it("pauses for unregistered-repo confirmation on warm start and registers only on confirm", async () => {
    await $("h1=Worktrees").waitForDisplayed();
    createRepositoryWithFile(repoPath, "app.txt", "line one\nline two\nline three\n");

    const confirmUrl = `worktreeview://review?path=${repoPath}`;
    sendWarmDeepLink(confirmUrl);

    const banner = await $(".deep-link-banner");
    await banner.waitForDisplayed();
    await browser.waitUntil(async () => await browser.execute((expectedPath) => {
      return document.querySelector(".deep-link-banner code")?.textContent === expectedPath;
    }, repoPath), { timeoutMsg: "confirmation banner did not display the unregistered path" });
    await expect($('//div[contains(@class, "deep-link-banner")]//button[normalize-space()="Add repository & open"]')).toBeDisplayed();
    await expect($('//div[contains(@class, "deep-link-banner")]//button[normalize-space()="Cancel"]')).toBeDisplayed();
    assert.equal((await projectPaths()).includes(repoPath), false);

    await $('//div[contains(@class, "deep-link-banner")]//button[normalize-space()="Cancel"]').click();
    await browser.waitUntil(async () => !await $(".deep-link-banner").isExisting(), {
      timeoutMsg: "confirmation banner did not dismiss on Cancel",
    });
    assert.equal((await projectPaths()).includes(repoPath), false);

    // Wait past Rust's 500ms warm-start duplicate-delivery window before re-sending the identical URL.
    await browser.pause(600);
    sendWarmDeepLink(confirmUrl);
    await $(".deep-link-banner").waitForDisplayed();
    await $('//div[contains(@class, "deep-link-banner")]//button[normalize-space()="Add repository & open"]').click();

    await browser.waitUntil(async () => (await projectPaths()).includes(repoPath), {
      timeoutMsg: "confirmed repository did not register in sidebar",
    });
    await expect($('section[aria-label="Code review"]')).toBeDisplayed();
    assert.equal(await $(".deep-link-banner").isExisting(), false);
  });

  it("routes warm-start single-instance review file/line/view=file and portal/threads URLs", async () => {
    git(["checkout", "-q", "-b", "dl-feature"], repoPath);
    const lines = Array.from({ length: 120 }, (_, index) =>
      index + 1 === 90 ? "line 90 updated target" : `line ${index + 1}`,
    );
    writeFileSync(path.join(repoPath, "app.txt"), `${lines.join("\n")}\n`);
    git(["add", "app.txt"], repoPath);
    git([
      "-c", "user.name=WorktreeView E2E",
      "-c", "user.email=e2e@example.invalid",
      "commit", "-q", "-m", "feature edits",
    ], repoPath);
    git(["checkout", "-q", "main"], repoPath);

    sendWarmDeepLink(
      `worktreeview://review?path=${repoPath}&ref=dl-feature&base=main&file=app.txt&line=90&view=file`,
    );

    await expect($('section[aria-label="Code review"]')).toBeDisplayed();
    await browser.waitUntil(async () => await browser.execute(() => {
      return document.querySelector(".patch-heading code")?.textContent === "app.txt";
    }), { timeoutMsg: "deep link did not select app.txt" });
    await browser.waitUntil(async () => (await $$(".file-view .diff-line")).length >= 120, {
      timeoutMsg: "view=file did not stay in full-file view for app.txt",
    });
    await browser.waitUntil(async () => await browser.execute(() => {
      const scroller = document.querySelector(".patch-scroll");
      const target = document.querySelector('.file-view .diff-line[data-file-line="90"]');
      if (!(scroller instanceof HTMLElement) || !(target instanceof HTMLElement)) return false;
      if (scroller.scrollTop <= 0) return false;
      const scrollerRect = scroller.getBoundingClientRect();
      const targetRect = target.getBoundingClientRect();
      return targetRect.top >= scrollerRect.top - 4 && targetRect.bottom <= scrollerRect.bottom + 4;
    }), { timeoutMsg: "deep link line=90&view=file did not scroll target line 90 into view" });

    sendWarmDeepLink("worktreeview://portal/threads");
    await waitForPulseTab("Threads");
  });

  it("intercepts in-app markdown worktreeview:// links inside a comment body", async () => {
    sendWarmDeepLink(`worktreeview://review?path=${repoPath}&ref=dl-feature&base=main`);
    await expect($('section[aria-label="Code review"]')).toBeDisplayed();

    const reviewCommentButton = await $('button[aria-label="Comment on review"]');
    await reviewCommentButton.waitForDisplayed();
    await reviewCommentButton.click();

    const composer = await $(".comment-composer-panel textarea");
    await composer.waitForDisplayed();
    await composer.setValue("[Go to Pulse Reviews](worktreeview://portal/reviews)");
    await $(".comment-composer-panel .primary-button").click();

    const deepLinkAnchor = await $(".comment-body a.deep-link");
    await deepLinkAnchor.waitForDisplayed();
    assert.equal(await deepLinkAnchor.getAttribute("href"), "worktreeview://portal/reviews");

    await deepLinkAnchor.click();
    await waitForPulseTab("Reviews");
    assert.equal(await $(".operation-error").isExisting(), false);
  });

  it("opens a cold-start CLI worktreeview:// URL after startup hydration", async () => {
    const firstSession = browser.sessionId;
    await browser.reloadSession({
      "tauri:options": {
        application: "/app/worktreeview",
        args: [`worktreeview://review?path=${repoPath}&ref=dl-feature&base=main`],
      },
    });
    expect(browser.sessionId).not.toBe(firstSession);

    await expect($('section[aria-label="Code review"]')).toBeDisplayed();
    await browser.waitUntil(async () => await browser.execute((expectedPath) => {
      const active = document.querySelector('nav.project-list button[aria-current="true"]');
      const leaf = document.querySelector(".crumb-leaf")?.getAttribute("title");
      const range = document.querySelector(".range-chip code")?.textContent ?? "";
      return active?.getAttribute("title") === expectedPath
        && leaf === "dl-feature"
        && range.includes("dl-feature");
    }, repoPath), { timeoutMsg: "cold-start CLI deep link did not open dl-feature review for deep-link-confirm" });
    assert.equal(await $(".operation-error").isExisting(), false);
  });
});
