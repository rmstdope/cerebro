const { createRequire } = require("module");
const { spawn } = require("child_process");
const assert = require("assert/strict");
const path = require("path");
const requireUI = createRequire(path.join(path.resolve(process.argv[2]), "package.json"));
const { chromium } = requireUI("@playwright/test");
const server = spawn("python3", ["-u", path.join(process.argv[3], ".cerebro/cerebro/scripts/evidence-page"), "cb-test"]);

async function main() {
  const url = await new Promise((resolve, reject) => {
    server.stdout.once("data", data => resolve(data.toString().trim()));
    server.once("exit", code => reject(new Error(`server exited ${code}`)));
  });
  const browser = await chromium.launch({ headless: true });
  try {
    const page = await browser.newPage({ viewport: { width: 390, height: 800 } });
    const evidence = {
      version: 1, title: "A change",
      decisions: [{ question: "Choose?", reason: "It matters", source: "producer", link: { label: "Open the change summary ↗", url: "https://example.com/change" } }],
      unverified: [],
      sections: { security: [{
        text: "A long claim " + "x".repeat(300), source: "reviewer",
        link: { label: "Open the review note ↗", url: "https://example.com/review" },
        visuals: [
          { type: "image", title: "Diagram", alt: "The architecture", url: "https://example.com/map.png" },
          { type: "table", title: "Checks", columns: ["Check", "Result"], rows: [["Login", "Pass"]] },
          { type: "chart", title: "Runs", columns: ["Type", "Count"], rows: [["Pass", 12]] }
        ]
      }] }
    };
    let response = evidence;
    let release;
    let first = true;
    await page.route("**/evidence", async route => {
      if (first) {
        first = false;
        await new Promise(resolve => { release = resolve; });
      }
      if (response === null) await route.fulfill({ status: 500, body: "no" });
      else await route.fulfill({ json: response });
    });
    await page.goto(url, { waitUntil: "domcontentloaded" });
    await page.getByText("Opening the evidence…").waitFor();
    release();
    await page.getByRole("heading", { name: "A change" }).waitFor();
    assert.equal(await page.getByText("None listed.").count(), 1);
    assert.equal(await page.getByText("No evidence supplied").count(), 14);
    const proof = page.getByRole("link", { name: "Open the review note ↗" });
    assert.equal(await proof.getAttribute("target"), "_blank");
    assert.equal(await page.getByAltText("The architecture").count(), 1);
    assert.equal(await page.getByRole("table").count(), 2);
    assert.equal(await page.getByRole("cell", { name: "12" }).count(), 1);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    const menu = page.getByRole("button", { name: /Jump to a section/ });
    await menu.click();
    await page.getByRole("navigation").getByRole("link", { name: "Security", exact: true }).click();
    assert.equal(await page.evaluate(() => location.hash), "#security");
    assert.equal(await page.evaluate(() => document.activeElement.textContent), "Security");
    assert.equal(await menu.getAttribute("aria-expanded"), "false");
    await menu.click();
    await page.keyboard.press("Escape");
    assert.equal(await page.evaluate(() => document.activeElement === document.querySelector("nav button")), true);
    await menu.click();
    await page.locator("header").click();
    assert.equal(await menu.getAttribute("aria-expanded"), "false");
    await page.reload();
    await page.getByRole("heading", { name: "A change" }).waitFor();
    await page.waitForFunction(() => document.querySelector("#menu-button").textContent.includes("Security"));
    response = { ...evidence, title: "New title" };
    await page.evaluate(() => window.dispatchEvent(new Event("focus")));
    await page.getByText("New evidence is available.").waitFor();
    assert.equal(await page.getByRole("heading", { name: "A change" }).count(), 1);
    response = null;
    await page.getByRole("button", { name: "Reload this page" }).click();
    await page.getByRole("heading", { name: "Evidence could not be opened" }).waitFor();
    assert.equal(await page.getByRole("heading", { name: "A change" }).count(), 0);
    response = evidence;
    await page.getByRole("button", { name: "Try again" }).click();
    await page.getByRole("heading", { name: "A change" }).waitFor();
    await page.setViewportSize({ width: 700, height: 900 });
    const wide = page.locator("#wide-links");
    await wide.getByRole("link", { name: "Architecture", exact: true }).click();
    assert.equal(await page.evaluate(() => document.querySelector("#architecture").getBoundingClientRect().top >= document.querySelector("nav").getBoundingClientRect().bottom), true);
    await wide.getByRole("link", { name: "Security", exact: true }).click();
    await page.goBack();
    assert.equal(await page.evaluate(() => location.hash), "#architecture");
    assert.equal(await wide.getByRole("link", { name: "Architecture", exact: true }).getAttribute("aria-current"), "location");
    response = { ...evidence, sections: { security: [{ ...evidence.sections.security[0], link: { label: "bad", url: "javascript:alert(1)" } }] } };
    await page.reload();
    await page.getByRole("heading", { name: "Evidence could not be opened" }).waitFor();
    await checkedResults(browser, url, evidence);
    await changesSinceApproval(browser, url, evidence);
  } finally {
    await browser.close();
  }
}
// The "Checked results" section (cb-zeih.4): its rows, its lists and its states.
async function checkedResults(browser, url, evidence) {
  const page = await browser.newPage({ viewport: { width: 1000, height: 900 } });
  const commit = "8d42a1f" + "0".repeat(33), patch = "a".repeat(40);
  const checked = { version: 1, commit, patch, base: "b".repeat(40), facts: {
    gate: { passed: true, proof: "proof/gate.log" },
    tests: { items: ["a", "b", "c", "d"].map(n => ({ file: `tests/${n}.sh`, base: "failed", head: "passed" })), proof: "proof/tests.log" },
    components: { items: [".", "scripts", "templates", "tests", "tests/lib", "docs", "fleet-view/src", "web-console/src"], proof: "proof/components.txt" },
    ratio: { test: 120, production: 60, proof: "proof/ratio.txt" },
    dependencies: { items: ["example-library"], proof: "proof/dependencies.txt" },
    requirements: { items: [{ id: "R2", tests: ["tests/a.sh", "tests/b.sh"] }, { id: "R4", tests: ["tests/c.sh"] }, { id: "R5", tests: ["tests/d.sh"] }], proof: "proof/requirements.txt" }
  } };
  let data = { ...evidence, checked }, reviewed = { commit, patch };
  await page.route("**/evidence", route => route.fulfill({ json: data }));
  await page.route("**/reviewed", route => reviewed ? route.fulfill({ json: reviewed }) : route.fulfill({ status: 500, body: "no" }));
  const section = page.locator("#checked");
  const open = async () => { await page.goto(url); await page.getByRole("heading", { name: "Checked results" }).waitFor(); };

  await open();
  assert.equal(await page.evaluate(() => {
    const s = document.querySelector("#checked"), first = document.querySelector("#decisions");
    return !!(s.compareDocumentPosition(first) & Node.DOCUMENT_POSITION_FOLLOWING);
  }), true, "the section comes before the existing evidence");
  assert.equal(await page.getByRole("navigation").getByText("Checked results").count(), 0);
  assert.equal(await section.getByText("Script-checked", { exact: true }).count(), 1);
  await section.getByText("Checked for reviewed version 8d42a1f", { exact: true }).waitFor();
  assert.deepEqual(await section.getByRole("columnheader").allTextContents(), ["Checked fact", "Result", "Proof"]);
  assert.deepEqual(await section.getByRole("rowheader").allTextContents(),
    ["Gate result", "New tests", "Components changed", "Test / code ratio", "Dependencies added", "Requirements"]);
  for (const text of ["Passed", "Failed on the base version · passed on the reviewed version", "2.00 test lines per code line (120 : 60)", "example-library"])
    await section.getByText(text, { exact: true }).waitFor();
  const proofs = ["Open gate proof ↗", "Open test proof ↗", "Open change proof ↗", "Open ratio proof ↗", "Open dependency proof ↗", "Open coverage proof ↗"];
  for (const [name, file] of proofs.map((name, i) => [name, ["gate.log", "tests.log", "components.txt", "ratio.txt", "dependencies.txt", "requirements.txt"][i]])) {
    const link = section.getByRole("link", { name, exact: true });
    assert.equal(await link.getAttribute("href"), `proof/${file}`);
    assert.equal(await link.getAttribute("target"), "_blank");
  }
  const order = await section.evaluate(s => [...s.querySelectorAll("a,button")].map(e => e.textContent));
  assert.deepEqual(order, ["Open gate proof ↗", "Show all 4 checks", "Open test proof ↗", "Show 5 more components", "Open change proof ↗",
    "Open ratio proof ↗", "Open dependency proof ↗", "Show all proving checks", "Open coverage proof ↗"]);
  await section.getByText("(repository root) · scripts · templates", { exact: true }).waitFor();
  assert.equal(await section.getByText("tests/lib · docs · fleet-view/src · web-console/src").isVisible(), false);
  await section.getByText("R2 → 2 checks · R4 → 1 check · R5 → 1 check", { exact: true }).waitFor();
  assert.equal(await section.getByText("tests/d.sh", { exact: true }).isVisible(), false);

  const more = section.getByRole("button", { name: "Show 5 more components" });
  await page.getByRole("link", { name: "Open test proof ↗" }).focus();
  await page.keyboard.press("Tab");
  assert.equal(await more.evaluate(b => b === document.activeElement), true, "Tab reaches the list control in reading order");
  await page.keyboard.press("Enter");
  assert.equal(await more.getAttribute("aria-expanded"), "true");
  assert.equal(await section.getByText("tests/lib · docs · fleet-view/src · web-console/src").isVisible(), true);
  assert.equal(await more.evaluate(b => b === document.activeElement), true, "focus stays on the control");
  await page.keyboard.press(" ");
  assert.equal(await more.getAttribute("aria-expanded"), "false");
  assert.equal(await section.getByText("tests/lib · docs · fleet-view/src · web-console/src").isVisible(), false);
  await section.getByRole("button", { name: "Show all proving checks" }).click();
  await section.getByText("R5 → tests/d.sh", { exact: true }).waitFor();
  await section.getByRole("button", { name: "Show all 4 checks" }).click();
  await section.getByText("tests/d.sh", { exact: true }).waitFor();
  await page.reload();
  await page.getByRole("heading", { name: "Checked results" }).waitFor();
  assert.deepEqual(await section.locator("button").evaluateAll(bs => bs.map(b => b.getAttribute("aria-expanded"))), ["false", "false", "false"],
    "lists start closed after a reload");

  await page.setViewportSize({ width: 390, height: 800 });
  data = { ...evidence, checked: { ...checked, facts: { ...checked.facts,
    components: { ...checked.facts.components, items: ["a-very-long-directory-name-that-goes-on-and-on/and-on-and-on/without-a-break-anywhere-at-all"] } } } };
  await open();
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "the table stays in the page");
  await page.setViewportSize({ width: 1000, height: 900 });

  const facts = changes => ({ ...evidence, checked: { ...checked, facts: { ...checked.facts, ...changes } } });
  data = facts({ tests: { items: [], proof: "proof/tests.log" } });
  await open();
  await section.getByText("No new tests were found for this version.", { exact: true }).waitFor();
  assert.equal(await section.getByRole("link", { name: "Open test proof ↗" }).count(), 1);
  assert.equal(await section.getByText("Failed on the base version · passed on the reviewed version").count(), 0);

  data = facts({ tests: { items: [{ file: "tests/a.sh", base: "passed", head: "passed" }], proof: "proof/tests.log" } });
  await open();
  await section.getByText("Not every new test failed on the base version and passed on the reviewed version", { exact: true }).waitFor();
  await section.getByText("tests/a.sh · base: passed · reviewed: passed", { exact: true }).waitFor();

  data = facts({ gate: { passed: false, proof: "proof/gate.log" }, ratio: { test: 3, production: 0, proof: "proof/ratio.txt" },
    dependencies: { items: [], proof: "proof/dependencies.txt" }, requirements: { items: [], proof: "proof/requirements.txt" } });
  await open();
  await section.getByText("Gate failed", { exact: true }).waitFor();
  assert.equal(await section.getByRole("link", { name: "Open gate proof ↗" }).count(), 1);
  for (const text of ["No code lines added (3 test lines)", "None added", "None touched", "Failed on the base version · passed on the reviewed version"])
    await section.getByText(text, { exact: true }).waitFor();

  data = evidence;
  await open();
  await section.getByText("No checked results are available for this version.", { exact: true }).waitFor();
  await section.getByText("Other evidence on this page is still available.", { exact: true }).waitFor();
  assert.equal(await page.getByRole("heading", { name: "A change" }).count(), 1);

  for (const [bad, why] of [[{ ...evidence, checked: { ...checked, version: 2 } }, "an unknown version"],
    [facts({ gate: { passed: true, proof: "javascript:alert(1)" } }), "a proof that is not a web link"],
    [facts({ gate: { passed: true, proof: "https://example.com/gate.log" } }), "a proof outside the bead's proof directory"]]) {
    data = bad;
    await open();
    await section.getByText("Checked results couldn't be opened.", { exact: true }).waitFor();
    assert.equal(await page.getByRole("heading", { name: "A change" }).count(), 1, why);
  }
  data = { ...evidence, checked };
  reviewed = null;
  await open();
  await section.getByText("Checked results couldn't be opened.", { exact: true }).waitFor();
  assert.equal(await section.getByText(/Checked for reviewed version/).count(), 0);

  reviewed = { commit: "fedcba9" + "0".repeat(33), patch };
  await open();
  await section.getByText("Checked for reviewed version 8d42a1f", { exact: true }).waitFor();
  assert.equal(await section.getByText(/fedcba9/).count(), 0, "the stamp names the commit the scripts ran at");

  reviewed = { commit: "1234567" + "0".repeat(33), patch: "c".repeat(40) };
  await open();
  await section.getByText("Checked results are hidden", { exact: true }).waitFor();
  await section.getByText("These results are for another version and can't be used here.", { exact: true }).waitFor();
  await section.getByText("Reviewed version: 1234567 · Results version: 8d42a1f", { exact: true }).waitFor();
  assert.equal(await section.getByRole("link").count(), 0, "no proof link of another version");
  assert.equal(await section.getByText("Passed").count(), 0);
  assert.equal(await page.getByRole("heading", { name: "Security" }).count(), 1);
  await page.close();
}

// What changed after an approval (cb-zeih.6): shown first when /since answers, absent when it is
// not served, and an error when it cannot be read - never an empty list.
async function changesSinceApproval(browser, url, evidence) {
  const page = await browser.newPage({ viewport: { width: 390, height: 800 } });
  const from = "abc1234" + "0".repeat(33), to = "def5678" + "0".repeat(33);
  let since = { status: 200, json: { from, to, files: [{ path: "scripts/a-very-long-path/that-goes-on-and-on-and-on-without-a-break.sh", added: 12, removed: 3 }, { path: "logo.png", added: null, removed: null }] } };
  await page.route("**/evidence", route => route.fulfill({ json: evidence }));
  await page.route("**/since", route => since.json ? route.fulfill({ json: since.json }) : route.fulfill({ status: since.status, body: "no" }));
  const open = async () => { await page.goto(url); await page.getByRole("heading", { name: "A change" }).waitFor(); };

  await open();
  const section = page.locator("#since");
  await section.getByRole("heading", { name: "Changes since approval of abc1234" }).waitFor();
  await section.getByText("scripts/a-very-long-path/that-goes-on-and-on-and-on-without-a-break.sh · +12 −3", { exact: true }).waitFor();
  await section.getByText("logo.png · binary", { exact: true }).waitFor();
  assert.equal(await page.evaluate(() => !!(document.querySelector("#since").compareDocumentPosition(document.querySelector("#checked")) & Node.DOCUMENT_POSITION_FOLLOWING)), true,
    "the changes come before everything else");
  assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true, "a long path stays in the page");

  since = { status: 200, json: { from, to, files: [] } };
  await open();
  await section.getByText("No code changed since the approved version.", { exact: true }).waitFor();

  for (const bad of [{ status: 500 }, { status: 200, json: { from: "x", to, files: [] } }]) {
    since = bad;
    await open();
    await section.getByText("Couldn't load the changes since approval.", { exact: true }).waitFor();
    assert.equal(await section.getByRole("listitem").count(), 0);
  }

  since = { status: 404 };
  await open();
  assert.equal(await page.locator("#since").count(), 0, "no section when nothing was approved before");
  await page.close();
}

main().then(() => { server.kill(); }, error => { console.error(error); server.kill(); process.exitCode = 1; });
