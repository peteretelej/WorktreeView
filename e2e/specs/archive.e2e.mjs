import { spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import { mkdirSync, renameSync, rmSync, symlinkSync } from "node:fs";
import path from "node:path";

const fixtureRoot = "/tmp/worktreeview-e2e-fixtures";
const gitHome = "/tmp/worktreeview-e2e-git-home";
const selector = "/tmp/worktreeview-e2e-selection";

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

function createRepository(directory, branch = "main") {
  mkdirSync(directory, { recursive: true });
  git(["init", "-q", "-b", branch], directory);
  git([
    "-c", "user.name=WorktreeView E2E",
    "-c", "user.email=e2e@example.invalid",
    "commit", "-q", "--allow-empty", "-m", "initial",
  ], directory);
}

function select(directory) {
  const replacement = `${selector}.${process.pid}`;
  rmSync(replacement, { force: true });
  symlinkSync(directory, replacement);
  renameSync(replacement, selector);
}

async function expandRepository(repository) {
  await $(`nav.project-list button[title="${repository}"]`).click();
  await $(".sidebar-children").waitForDisplayed();
}

async function openSelectedRepository(expectedPath) {
  await $('button[aria-label="Open repository"]').click();
  if (!expectedPath) return;
  await browser.waitUntil(async () => {
    const active = await $('nav.project-list button[aria-current="true"]');
    if (!await active.isExisting()) return false;
    return await active.getAttribute("title") === expectedPath
      && await $(".inbox-pane").getAttribute("aria-busy") === "false";
  }, { timeoutMsg: `repository did not finish opening: ${expectedPath}` });
}

async function openInventoryTab(label) {
  await $(`//button[contains(@class, "overview-tab")][contains(normalize-space(.), "${label}")]`).click();
}

function inventoryRow(name) {
  return $(`//div[contains(@class, "worktree-row")][.//strong[normalize-space()="${name}"]]`);
}

describe("bundled desktop surface pins and archived surfaces", () => {
  it("persists pins across restarts, badges gone pins, and archives the rest", async () => {
    const repository = path.join(fixtureRoot, "archive-repository");
    createRepository(repository);
    git(["branch", "e2e-pin"], repository);
    git(["branch", "e2e-archive"], repository);
    git(["branch", "e2e-gone"], repository);
    git(["update-ref", "refs/remotes/origin/main", "HEAD"], repository);
    select(repository);
    await openSelectedRepository(repository);
    await expandRepository(repository);

    // A checked-out branch and its checkout keep independent pins and actions.
    const projectSearch = await $('input[aria-label="Search branches and worktrees"]');
    await $('.inventory-scope button:last-child').click();
    await projectSearch.setValue("main");
    await browser.waitUntil(async () => (await $$(".worktree-row")).length === 3);
    await expect($('.inventory-scope button:first-child')).toHaveAttribute("aria-pressed", "true");

    // Back must keep Enter on the branch, even though the checkout ranks first.
    await projectSearch.click();
    await browser.keys("ArrowDown");
    await browser.keys("ArrowDown");
    for (let visit = 0; visit < 2; visit += 1) {
      await expect($(".worktree-row.selected")).toHaveAttribute("title", "refs/heads/main");
      await expect($(".worktree-row.selected .branch-title button")).toHaveAttribute("aria-current", "true");
      await browser.keys("Enter");
      await expect($(".review-view .scope-fixed")).toHaveText("Committed only");
      await expect($(".review-view .crumb-leaf")).toHaveAttribute("title", "refs/heads/main");
      await $('button[aria-label="Navigate back"]').click();
      await browser.waitUntil(async () => browser.execute(() => document.activeElement?.matches(".overview-filter-input input")),
        { timeoutMsg: "Back must return focus to project search" });
    }

    // At minimum height the second row has too little space above or below it.
    await browser.execute(() => { document.querySelector(".inventory-scroll").style.maxHeight = "264px"; });
    await $('.worktree-row[title="refs/heads/main"] summary').click();
    await browser.waitUntil(async () => browser.execute(() => {
      const items = document.querySelectorAll(".inventory-menu[open] button");
      return items.length > 0 && Array.from(items).every(item => {
        const box = item.getBoundingClientRect();
        return item.contains(document.elementFromPoint(box.x + box.width / 2, box.y + box.height / 2));
      });
    }), { timeoutMsg: "every branch action must be reachable inside the short list" });
    await browser.keys("Tab");
    await browser.waitUntil(async () => browser.execute(() => document.activeElement?.matches(".inventory-menu[open] .menu-item:first-child")),
      { timeoutMsg: "Tab must reach the first visible action" });
    await $('.inventory-menu[open]').$('button=Pin branch').click();
    await expect($(".inventory-menu[open]")).not.toBeExisting();
    await expect($('.worktree-row[title="refs/heads/main"] button[aria-label="Unpin branch main"]')).toBeDisplayed();
    await browser.execute(() => { document.querySelector(".inventory-scroll").style.removeProperty("max-height"); });

    await expect($('button[aria-label="Review branch main"]')).toBeDisplayed();
    await expect($('button[aria-label="Review worktree main"]')).toBeDisplayed();
    await openInventoryTab("Remote");
    await expect($('.worktree-row[title="refs/remotes/origin/main"]')).toBeDisplayed();
    await expect($('.overview-filter-input input')).toHaveValue("main");
    await browser.keys("Escape");
    await expect($('.overview-filter-input input')).toHaveValue("");
    await expect($('.inventory-scope button:last-child')).toHaveAttribute("aria-pressed", "true");
    await $('.inventory-scope button:first-child').click();
    await $('.sidebar-children button[aria-label="Unpin branch main"]').click();
    await browser.waitUntil(async () => !(await $('button[aria-label="Review branch main"]').isExisting()));

    // Unpinned branches stay off the sidebar; the overview's Branches tab
    // is their surface.
    await openInventoryTab("Branches");
    await browser.waitUntil(async () => await inventoryRow("e2e-pin").isExisting());
    await expect(inventoryRow("e2e-archive")).toBeExisting();

    // Pinning a branch writes only to the app's own database; the pin
    // affordance is hover-revealed, so assert existence over display.
    await $('button[aria-label="Pin branch e2e-pin"]').click();
    await expect($('button[aria-label="Unpin branch e2e-pin"]')).toBeExisting();
    await expect($('//button[contains(@class, "sidebar-branch-row")][.//span[normalize-space()="e2e-pin"]]')).toBeDisplayed();

    // The pin survives an application restart.
    const firstSession = browser.sessionId;
    await browser.reloadSession();
    expect(browser.sessionId).not.toBe(firstSession);
    await $(".worktree-row").waitForDisplayed();
    await expandRepository(repository);
    await expect($('button[aria-label="Unpin branch e2e-pin"]')).toBeExisting();
    await expect($('//button[contains(@class, "sidebar-branch-row")][.//span[normalize-space()="e2e-pin"]]')).toBeDisplayed();

    // Unpinning clears the pin; the sidebar row goes away and the Branches
    // tab is where the branch's pin affordance lives again.
    await $('button[aria-label="Unpin branch e2e-pin"]').click();
    await openInventoryTab("Branches");
    await expect($('button[aria-label="Pin branch e2e-pin"]')).toBeExisting();
    assert.equal(await $('//button[contains(@class, "sidebar-branch-row")][.//span[normalize-space()="e2e-pin"]]').isExisting(), false);

    // Record the archive candidates by opening their reviews, then delete
    // the branches in the writable fixture copy: the unpinned recorded
    // branches archive onto the overview's Archived tab, the pinned branch
    // stays inline with a gone badge.
    const archiveRow = await inventoryRow("e2e-archive");
    await archiveRow.$(".branch-title").click();
    await expect($('section[aria-label="Code review"]')).toBeDisplayed();
    await $(".crumb-link").click();
    await openInventoryTab("Branches");
    await $('button[aria-label="Pin branch e2e-gone"]').click();
    await expect($('button[aria-label="Unpin branch e2e-gone"]')).toBeExisting();
    git(["branch", "-D", "e2e-pin", "e2e-archive", "e2e-gone"], repository);
    await browser.refresh();
    await $(".worktree-row").waitForDisplayed();
    await expandRepository(repository);

    const goneRow = await $('//button[contains(@class, "sidebar-branch-row")][.//span[normalize-space()="e2e-gone"]][.//span[normalize-space()="gone"]]');
    await expect(goneRow).toBeDisplayed();

    const globalSearch = await $('input[aria-label="Search branches and worktrees"]');
    await globalSearch.setValue("e2e-archive");
    const include = await $(".include-archived input");
    await expect(include).toBeDisplayed();
    await expect(include).not.toBeSelected();
    assert.equal(await inventoryRow("e2e-archive").isExisting(), false);
    await include.click();
    await expect(inventoryRow("e2e-archive")).toBeDisplayed();
    await $('button[aria-label="Clear search"]').click();

    await openInventoryTab("Archived");
    await expect(inventoryRow("e2e-archive")).toBeDisplayed();

    // The archived filter scopes the tab's rows, and pinned gone surfaces
    // are not archived.
    const search = await $('input[aria-label="Filter archived"]');
    await search.setValue("no-such-branch");
    await expect($('//div[contains(@class, "filter-empty")][contains(., "No archived surfaces match")]')).toBeDisplayed();
    assert.equal(await inventoryRow("e2e-archive").isExisting(), false);
    await search.setValue("e2e-archive");
    await expect(inventoryRow("e2e-archive")).toBeDisplayed();
    await search.setValue("e2e-gone");
    await expect($('//div[contains(@class, "filter-empty")][contains(., "No archived surfaces match")]')).toBeDisplayed();
    await expect(goneRow).toBeDisplayed();
  });
});
