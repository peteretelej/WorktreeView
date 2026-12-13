import { spawnSync } from "node:child_process";
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { mkdirSync, readFileSync, renameSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import path from "node:path";

const fixtureRoot = "/tmp/worktreeview-e2e-fixtures";
const gitHome = "/tmp/worktreeview-e2e-git-home";
const selector = "/tmp/worktreeview-e2e-selection";
const discoveryPath = path.join("/tmp/worktreeview-e2e-data", "config.json");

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

async function openSelectedRepository(expectedPath) {
  const button = await $('button[aria-label="Open repository"]');
  await button.click();
  // The app lands on the inbox when its open finishes, and after a restart
  // the project already reads as active before that: a review opened in
  // between is replaced by the landing. The button is disabled until then.
  await button.waitForEnabled();
  if (!expectedPath) return;
  await browser.waitUntil(async () => {
    const active = await $('nav.project-list button[aria-current="true"]');
    if (!await active.isExisting()) return false;
    return await active.getAttribute("title") === expectedPath
      && await $(".inbox-pane").getAttribute("aria-busy") === "false";
  }, { timeoutMsg: `repository did not finish opening: ${expectedPath}` });
}

function inventoryRow(name) {
  return $(`//div[contains(@class, "worktree-row")][.//strong[normalize-space()="${name}"]]`);
}

// Text reads go through in-page scriptContent: this stack's Get Element
// Text command returns "" for spans inside the reviews strip card.
async function textOf(selector_) {
  return browser.execute((query) => document.querySelector(query)?.textContent?.trim() ?? null, selector_);
}

async function waitText(selector_, expected, label) {
  await browser.waitUntil(async () => (await textOf(selector_)) === expected, {
    timeoutMsg: `${label}: got ${JSON.stringify(await textOf(selector_))}`,
  });
}

// Loopback sink for the html block's probe image: if the sandboxed frame's
// inherited CSP ever lets an outside image through, this server sees the
// request and the no-fetch assertion fails. Errors and timeouts reject so a
// broken probe fails the spec loudly instead of hanging it.
function startProbeServer() {
  const hits = [];
  return new Promise((resolve, reject) => {
    const server = createServer((request, response) => {
      hits.push(request.url ?? "");
      response.writeHead(404);
      response.end();
    });
    const timeout = setTimeout(() => {
      server.close();
      reject(new Error("probe server did not start listening within 5s"));
    }, 5000);
    server.once("close", () => clearTimeout(timeout));
    server.once("error", (error) => {
      clearTimeout(timeout);
      server.close();
      reject(new Error(`probe server failed to listen: ${error.message}`));
    });
    server.listen(0, "127.0.0.1", () => {
      clearTimeout(timeout);
      resolve({ server, hits, port: server.address().port });
    });
  });
}

describe("desktop agent submissions", () => {
  it("delivers a submission over loopback that renders, cues, and persists", async () => {
    const repository = path.join(fixtureRoot, "submissions-repository");
    createRepository(repository);
    writeFileSync(path.join(repository, "reviewed.txt"), "line one\nline two\nline three\n");
    git(["add", "reviewed.txt"], repository);
    git(["-c", "user.name=WorktreeView E2E", "-c", "user.email=e2e@example.invalid", "commit", "-q", "-m", "base file"], repository);
    git(["checkout", "-q", "-b", "feature"], repository);
    writeFileSync(path.join(repository, "reviewed.txt"), "line one\nline two changed\nline three\nline four\n");
    git(["add", "reviewed.txt"], repository);
    git(["-c", "user.name=WorktreeView E2E", "-c", "user.email=e2e@example.invalid", "commit", "-q", "-m", "feature change"], repository);
    const baseSha = git(["merge-base", "feature", "main"], repository);
    select(repository);

    // The repository is open (its worktrees hydrate), so the endpoint will
    // accept a delivery for it; the delivery itself happens from the history
    // surface and the arrival cue then opens the targeted review.
    await openSelectedRepository(repository);

    // The app published its loopback endpoint and startup token.
    const discovery = JSON.parse(readFileSync(discoveryPath, "utf8"));
    assert.equal(typeof discovery.port, "number");
    assert.match(discovery.token, /^wv[0-9a-f]{64}$/);
    console.log(`submissions-e2e: discovery read, port=${discovery.port}`);
    const endpoint = `http://127.0.0.1:${discovery.port}/`;

    console.log("submissions-e2e: starting probe server for the html block");
    const probe = await startProbeServer();
    try {
      console.log(`submissions-e2e: probe listening on 127.0.0.1:${probe.port}`);
      const dataImage = Buffer.from(
        '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8" fill="teal"/></svg>',
      ).toString("base64");
      const htmlBody = [
        "<style>html,body{margin:0;padding:0}</style>",
        `<meta http-equiv="refresh" content="0;url=http://127.0.0.1:${probe.port}/refresh">`,
        `<a id="probe-ping" href="#anchored" ping="http://127.0.0.1:${probe.port}/ping" style="display:block;height:32px;width:100%">ping probe</a>`,
        `<a id="probe-nav" href="http://127.0.0.1:${probe.port}/nav" style="display:block;height:32px;width:100%">nav probe</a>`,
        "<p>static canvas</p>",
        '<img src="https://e2e.example.invalid/track.png" alt="external">',
        `<img src="http://127.0.0.1:${probe.port}/probe.png" alt="probe">`,
        `<img src="data:image/svg+xml;base64,${dataImage}" alt="inline">`,
      ].join("");
      const navHtmlBody = [
        "<style>html,body{margin:0;padding:0}</style>",
        `<a id="probe-nav-only" href="http://127.0.0.1:${probe.port}/nav-only" style="display:block;height:32px;width:100%">nav only probe</a>`,
      ].join("");
      const payload = {
        jsonrpc: "2.0",
        id: 1,
        method: "post_review",
        params: {
          repo_path: repository,
          base_sha: baseSha,
          target_key: repository,
          target_kind: "worktree",
          agent_name: "e2e-agent",
          agent_model: "e2e-model",
          command_context: "submissions e2e",
          sections: [
            { kind: "brief", title: "Summary", body: "Loopback delivery landed." },
            { kind: "html", title: "Canvas", body: htmlBody },
            { kind: "html", title: "Canvas Nav", body: navHtmlBody },
          ],
          findings: [
            { title: "Review note", body: "Review-level finding.", file: null, start: null, end: null, priority: "P1" },
            { title: "Line note", body: "Line finding on the changed line.", file: "reviewed.txt", start: 2, end: 2, priority: "P0" },
          ],
        },
      };

      // A stale or wrong token is refused before anything is stored.
      const denied = await fetch(endpoint, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(payload),
        signal: AbortSignal.timeout(10_000),
      });
      assert.equal(denied.status, 401);
      assert.equal((await denied.json()).error.code, -32001);
      console.log("submissions-e2e: unauthorized probe returned 401");

      const response = await fetch(endpoint, {
        method: "POST",
        headers: { authorization: `Bearer ${discovery.token}`, "content-type": "application/json" },
        body: JSON.stringify(payload),
        signal: AbortSignal.timeout(10_000),
      });
      console.log(`submissions-e2e: authorized POST returned ${response.status}`);
      assert.equal(response.status, 200);
      const accepted = await response.json();
      assert.equal(accepted.id, 1);
      assert.ok(Number.isInteger(accepted.result?.submission_id), "the response acknowledges the submission id");
      console.log(`submissions-e2e: accepted submission id ${accepted.result.submission_id}`);

      // The arrival cue names the agent.
      const cue = await $('[aria-label="Review arrivals"]');
      await cue.waitForDisplayed();
      await expect(cue).toHaveText(expect.stringContaining("e2e-agent"));

      // Activating the cue opens the targeted review; the reviews strip shows
      // the agent card with its section cards.
      await $(".arrival-open").click();
      await $('aside[aria-label="Review panel"] section[aria-label="Agent reviews"]').waitForDisplayed();
      await expect($('section[aria-label="Code review"]')).toBeDisplayed();
      await waitText(".submission-agent", "e2e-agent", "agent name");
      await $(".submission-toggle").click();
      await $(".submission-sections").waitForDisplayed();
      await waitText(".submission-agent", "e2e-agent", "agent name after expand");
      const sectionsText = await textOf(".submission-sections");
      assert.ok(sectionsText?.includes("Summary"), `brief title missing: ${sectionsText}`);
      assert.ok(sectionsText?.includes("Loopback delivery landed."), `brief body missing: ${sectionsText}`);

      // The html block renders badged, and its iframe carries the structural
      // empty sandbox, no-referrer policy, and inner <meta> CSP denying
      // subresources (images) and <a ping> beacons, while the parent document's
      // default-src 'self' and sandbox="" deny <meta http-equiv="refresh"> and
      // external frame navigation.
      const htmlBlock = await $(".html-block");
      await htmlBlock.waitForDisplayed();
      await waitText(".html-block-badge", "client content", "html badge");
      const iframes = await $$(".html-block iframe");
      assert.equal(iframes.length, 2, `expected 2 html iframes, got ${iframes.length}`);
      const iframe = iframes[0];
      const navIframe = iframes[1];
      assert.equal(await iframe.getAttribute("sandbox"), "");
      assert.equal(await iframe.getAttribute("referrerpolicy"), "no-referrer");
      assert.equal(await navIframe.getAttribute("sandbox"), "");
      assert.equal(await navIframe.getAttribute("referrerpolicy"), "no-referrer");

      let probeTriggerPath = null;
      try {
        await browser.switchFrame(iframe);
        try {
          const pingBefore = await $("#probe-ping").isExisting();
          const navBefore = await $("#probe-nav").isExisting();
          console.log(`submissions-e2e: iframe[0] initial probes ping=${pingBefore} nav=${navBefore}`);
          assert.ok(pingBefore, "expected #probe-ping in iframe[0]");
          await $("#probe-ping").click();
        } finally {
          await browser.switchFrame(null);
        }
        await browser.switchFrame(navIframe);
        try {
          const navOnlyBefore = await $("#probe-nav-only").isExisting();
          console.log(`submissions-e2e: iframe[1] initial probe navOnly=${navOnlyBefore}`);
          assert.ok(navOnlyBefore, "expected #probe-nav-only in iframe[1]");
          await $("#probe-nav-only").click();
        } finally {
          await browser.switchFrame(null);
        }
        probeTriggerPath = "switchFrame";
      } catch (switchError) {
        if (switchError instanceof assert.AssertionError) throw switchError;
        console.log(`submissions-e2e: switchFrame fallback triggered (${switchError?.message ?? switchError})`);
        await iframe.scrollIntoView();
        const size = await iframe.getSize();
        assert.ok(size.width > 0 && size.height >= 64, `iframe too small for probe clicks: ${JSON.stringify(size)}`);
        const yOffsetPing = Math.round(16 - size.height / 2);
        const yOffsetNav = Math.round(48 - size.height / 2);
        await navIframe.scrollIntoView();
        const navSize = await navIframe.getSize();
        assert.ok(navSize.width > 0 && navSize.height >= 32, `navIframe too small for probe click: ${JSON.stringify(navSize)}`);
        const yOffsetNavOnly = Math.round(16 - navSize.height / 2);
        try {
          await iframe.scrollIntoView();
          await browser.action("pointer")
            .move({ origin: iframe, x: 0, y: yOffsetPing })
            .down()
            .up()
            .move({ origin: iframe, x: 0, y: yOffsetNav })
            .down()
            .up()
            .perform();
          await navIframe.scrollIntoView();
          await browser.action("pointer")
            .move({ origin: navIframe, x: 0, y: yOffsetNavOnly })
            .down()
            .up()
            .perform();
          probeTriggerPath = "pointer-actions";
        } catch (pointerError) {
          console.log(`submissions-e2e: pointer actions fallback triggered (${pointerError?.message ?? pointerError})`);
          await iframe.scrollIntoView();
          await iframe.click({ x: 0, y: yOffsetPing });
          await iframe.click({ x: 0, y: yOffsetNav });
          await navIframe.scrollIntoView();
          await navIframe.click({ x: 0, y: yOffsetNavOnly });
          probeTriggerPath = "element-offset-click";
        }
      }
      assert.ok(probeTriggerPath, "failed to execute interactive iframe probe clicks");
      console.log(`submissions-e2e: executed iframe probe clicks via ${probeTriggerPath}`);

      await browser.pause(2000);
      assert.deepEqual(
        probe.hits,
        [],
        `the sandboxed frame must not fetch probe images, pings, refreshes, or external navigations (got: ${JSON.stringify(probe.hits)})`,
      );
    } finally {
      probe.server.close();
    }

    // Activating the cue cleared it, and the targeted review stays open with
    // the delivered submission and its finding comments.
    await browser.waitUntil(async () => !await $('[aria-label="Review arrivals"]').isExisting(), {
      timeoutMsg: "the arrival cue did not clear on view",
    });
    await expect($('section[aria-label="Code review"]')).toBeDisplayed();
    await expect($('section[aria-label="Agent reviews"]')).toBeDisplayed();
    await waitText(".submission-agent", "e2e-agent", "agent name after view");
    const stream = await textOf('aside[aria-label="Review panel"]');
    assert.ok(stream?.includes("Review-level finding."), `review-level finding missing: ${stream?.slice(0, 300)}`);
    assert.ok(stream?.includes("Line finding on the changed line."), `line finding missing: ${stream?.slice(0, 300)}`);

    // The submission and its finding comments survive an app restart.
    await browser.reloadSession();
    await openSelectedRepository(repository);
    await (await inventoryRow("feature")).$(".branch-title").click();
    await expect($('section[aria-label="Code review"]')).toBeDisplayed();
    await $('section[aria-label="Agent reviews"]').waitForDisplayed();
    await waitText(".submission-agent", "e2e-agent", "agent name after restart");
    const persistedStream = await textOf('aside[aria-label="Review panel"]');
    assert.ok(persistedStream?.includes("Review-level finding."), `review-level finding lost: ${persistedStream?.slice(0, 300)}`);
    assert.ok(persistedStream?.includes("Line finding on the changed line."), `line finding lost: ${persistedStream?.slice(0, 300)}`);
    await expect($(".comment-severity.severity-P0")).toBeDisplayed();
  });
});
