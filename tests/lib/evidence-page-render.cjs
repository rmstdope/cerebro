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
  } finally {
    await browser.close();
  }
}
main().then(() => { server.kill(); }, error => { console.error(error); server.kill(); process.exitCode = 1; });
