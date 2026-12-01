// Drives templates/epic-review.html through scripts/epic-review-page (cb-zeih.9). The server is
// real, so the token and the page are; /count, /review, /version, /approve and /send-back are
// answered here, so every state is reached on purpose.
const { createRequire } = require("module");
const { spawn } = require("child_process");
const assert = require("assert/strict");
const path = require("path");
const requireUI = createRequire(path.join(path.resolve(process.argv[2]), "package.json"));
const { chromium } = requireUI("@playwright/test");
const server = spawn("python3", ["-u", path.join(process.argv[3], ".cerebro/cerebro/scripts/epic-review-page"), "ep-1"]);

const V1 = "1".repeat(64), V2 = "2".repeat(64);
const link = { label: "Open the pull request ↗", url: "https://example.com/pr/1" };
function evidence(title, extra = {}) {
  return {
    version: 1, title, decisions: [], unverified: [],
    sections: {
      outcome: [{ text: `${title} does what it says.`, source: "producer", link }],
      review: [{ text: "No findings. <img src=x onerror=alert(1)>", source: "reviewer", link }],
    },
    checked: { version: 1, facts: { gate: { passed: true, proof: "proof/gate.log" },
      components: { items: ["scripts", "fleet-view/src"], proof: "proof/components.txt" } } },
    ...extra,
  };
}
const ready = (id, title) => ({ id, title, kind: "task", state: "ready", evidence: evidence(title), error: "" });
function rollup(version, pieces) {
  return {
    version, epic: { id: "ep-1", title: "Review the whole outcome", outcome: "The team can review the new workflow from one place." },
    pieces,
    components: [{ name: "fleet-view/src", pieces: ["ep-1.1", "ep-1.2"] }, { name: "scripts", pieces: ["ep-1.1"] }],
    shared: [{ name: "fleet-view/src", pieces: ["ep-1.1", "ep-1.2"] }],
  };
}
const normal = rollup(V1, [
  ready("ep-1.1", "Gate the close"),
  ready("ep-1.2", "Serve the page"),
  { id: "ep-1.3", title: "An older piece", kind: "task", state: "none", evidence: null, error: "" },
]);

async function main() {
  const url = await new Promise((resolve, reject) => {
    server.stdout.once("data", data => resolve(data.toString().trim()));
    server.once("exit", code => reject(new Error(`server exited ${code}`)));
  });
  const token = new URL(url).searchParams.get("token");
  const browser = await chromium.launch({ headless: true });
  try {
    // ---- the normal review, at desktop width ---------------------------------------------------
    const page = await browser.newPage({ viewport: { width: 1100, height: 900 } });
    const errors = [];
    page.on("pageerror", e => errors.push(String(e)));
    page.on("dialog", d => { errors.push(`dialog: ${d.message()}`); d.dismiss(); });
    const state = { review: normal, version: V1, approve: [], sendBack: [], tokens: new Set(), hold: null };
    await page.route("**/count", r => { state.tokens.add(r.request().headers()["x-review-token"]); return r.fulfill({ json: { count: 3 } }); });
    await page.route("**/review", async r => {
      state.tokens.add(r.request().headers()["x-review-token"]);
      if (state.hold) await state.hold;
      if (state.review === null) return r.fulfill({ status: 500, body: "no" });
      return r.fulfill({ json: state.review });
    });
    await page.route("**/version", r => r.fulfill({ json: { version: state.version } }));
    await page.route("**/approve", r => {
      state.approve.push(r.request().postDataJSON());
      const [status, json] = state.approveAnswer.shift();
      return r.fulfill({ status, json });
    });
    await page.route("**/send-back", r => {
      state.sendBack.push(r.request().postDataJSON());
      const [status, json] = state.sendBackAnswer.shift();
      return r.fulfill({ status, json });
    });

    let release;
    state.hold = new Promise(resolve => { release = resolve; });
    await page.goto(url);
    await page.getByRole("heading", { name: "Gathering evidence" }).waitFor();
    await page.getByText("Putting the evidence from all 3 pieces together…").waitFor();
    await page.getByText("This can take a moment.").waitFor();
    state.hold = null; release();
    await page.getByRole("heading", { name: "Did the work achieve its outcome?" }).waitFor();
    assert.deepEqual([...state.tokens], [token], "every read carries the page's token");

    const text = await page.locator("main").innerText();
    assert.ok(text.startsWith("EPIC REVIEW · EVIDENCE FOR THE WHOLE OUTCOME"), text.slice(0, 80));
    const order = ["The outcome", "One picture of the change", "What appears only across the work", "Evidence from each piece"]
      .map(t => text.indexOf(t));
    assert.ok(order.every((at, i) => at >= 0 && (i === 0 || at > order[i - 1])), `section order ${order}`);
    assert.ok(text.includes("The team can review the new workflow from one place."));
    const contents = await page.locator("nav[aria-label='Contents'] a").allInnerTexts();
    assert.deepEqual(contents, ["Outcome", "Change picture", "Shared concerns", "Gate the close", "Serve the page", "An older piece"]);
    for (const label of ["Script-checked", "Independent reviewer", "Builder's own account"])
      assert.ok(await page.getByText(label, { exact: true }).first().isVisible(), label);
    assert.ok(text.includes("No findings. <img src=x onerror=alert(1)>"), "evidence is drawn as text");
    assert.equal(await page.locator("main img").count(), 0);
    assert.ok(await page.locator("svg[role='img']").isVisible(), "the change picture is drawn");
    assert.ok(text.includes("fleet-view/src"), "the shared component is named");
    assert.ok(text.includes("No evidence was recorded for this piece."));
    const outcome = await page.locator("section:has(#outcome)").innerText();
    assert.ok(outcome.includes("3 pieces"), outcome);
    const concerns = page.locator("section:has(#concerns)");
    const concernText = await concerns.innerText();
    for (const line of ["fleet-view/src is changed by more than one piece.", "Seen in Gate the close, Serve the page"])
      assert.ok(concernText.includes(line), `${line} in ${concernText}`);
    assert.ok(await concerns.getByText("Script-checked", { exact: true }).isVisible(), "a shared concern carries its source");
    assert.ok(await page.getByRole("heading", { name: "Gate the close · ep-1.1", exact: true }).isVisible(), "a piece is headed title · id");

    await page.locator("nav[aria-label='Contents'] a", { hasText: "Change picture" }).click();
    assert.equal(await page.evaluate(() => document.activeElement.textContent), "One picture of the change");
    await page.locator("nav[aria-label='Contents'] a", { hasText: "Serve the page" }).click();
    assert.equal(await page.evaluate(() => document.activeElement.textContent), "Serve the page · ep-1.2");
    const back = page.getByRole("link", { name: "Return to fleet view" }).first();
    assert.equal(await back.getAttribute("href"), `/closed?token=${encodeURIComponent(token)}`);

    // ---- the confirmation, its focus and Escape --------------------------------------------------
    const approve = page.getByRole("button", { name: "Approve the epic" });
    assert.ok(await approve.isEnabled());
    await approve.click();
    const dialog = page.getByRole("dialog", { name: "Approve and close this epic?" });
    await dialog.waitFor();
    for (const line of ["This records the team's approval, closes the epic, and makes it ready for release.",
      "The approval covers the evidence shown in this review."])
      await dialog.getByText(line).waitFor();
    assert.equal(await page.evaluate(() => document.activeElement.textContent), "Go back");
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "hidden" });
    assert.equal(await page.evaluate(() => document.activeElement.textContent), "Approve the epic");
    await approve.click();
    await dialog.getByRole("button", { name: "Go back" }).click();
    await dialog.waitFor({ state: "hidden" });
    assert.equal(state.approve.length, 0, "nothing is written until approval is confirmed");

    // ---- approval fails, then succeeds -------------------------------------------------------
    state.approveAnswer = [[500, { ok: false, status: 1 }], [200, { ok: true, status: 0 }]];
    await approve.click();
    await dialog.getByRole("button", { name: "Approve and close" }).click();
    await page.getByRole("heading", { name: "Your approval wasn't saved" }).waitFor();
    await page.getByText("The epic is still open. Try again.").waitFor();
    await page.getByText("The evidence you reviewed is still here.").waitFor();
    assert.ok(await page.getByRole("heading", { name: "Serve the page" }).isVisible(), "the evidence stays");
    await page.getByRole("button", { name: "Try approval again" }).click();
    await page.getByRole("heading", { name: "Epic approved and closed" }).waitFor();
    await page.getByText("The epic is ready for release.").waitFor();
    await page.getByText("Approval saved for the evidence shown in this review.").waitFor();
    assert.deepEqual(state.approve, [{ version: V1 }, { version: V1 }]);
    assert.equal(await page.getByRole("button", { name: "Approve the epic" }).count(), 0);
    await page.getByRole("link", { name: "Return to fleet view" }).click();
    await page.getByText("Switch back to the fleet view in your terminal.").waitFor();

    // ---- changed evidence: by the poll, and by an approval refused as stale -------------------
    state.review = normal; state.version = V1;
    await page.goto(url);
    await page.getByRole("heading", { name: "Did the work achieve its outcome?" }).waitFor();
    state.version = V2;
    await page.evaluate(() => window.dispatchEvent(new Event("focus")));
    await page.getByRole("heading", { name: "New evidence is available" }).waitFor();
    await page.getByText("The evidence changed while this review was open. Read the updated review before approving.").waitFor();
    assert.ok(await page.getByRole("button", { name: "Approve the epic" }).isDisabled());
    state.review = { ...normal, version: V2 };
    await page.getByRole("button", { name: "Reload this review" }).click();
    await page.getByRole("heading", { name: "New evidence is available" }).waitFor({ state: "hidden" });
    assert.ok(await page.getByRole("button", { name: "Approve the epic" }).isEnabled());
    state.version = "3".repeat(64);
    state.approveAnswer = [[409, { ok: false, status: 4 }]];
    await page.getByRole("button", { name: "Approve the epic" }).click();
    await page.getByRole("button", { name: "Approve and close" }).click();
    await page.getByRole("heading", { name: "New evidence is available" }).waitFor();
    assert.deepEqual(state.approve.at(-1), { version: V2 });
    state.review = normal; state.version = V1;
    await page.goto(url);
    state.approveAnswer = [[409, { ok: false, status: 4 }]];
    await page.getByRole("button", { name: "Approve the epic" }).click();
    await page.getByRole("button", { name: "Approve and close" }).click();
    await page.getByRole("heading", { name: "This epic no longer waits for this review" }).waitFor();
    await page.getByText("Nothing was saved. Reload this review to see where it stands.").waitFor();
    assert.equal(await page.getByRole("button", { name: "Try approval again" }).count(), 0, "a refusal offers no retry");
    assert.ok(await page.getByRole("button", { name: "Approve the epic" }).isDisabled());
    assert.ok(await page.getByRole("button", { name: "Reload this review" }).isVisible());

    // ---- sending the review back: fails, keeps everything, then succeeds ----------------------
    state.review = normal; state.version = V1;
    await page.goto(url);
    await page.getByRole("heading", { name: "Did the work achieve its outcome?" }).waitFor();
    assert.equal(await page.getByRole("group", { name: "Pieces to reopen" }).count(), 0, "the send-back form waits for its button");
    await page.locator(".actions").first().getByRole("button", { name: "Send the epic back for changes" }).click();
    await page.getByRole("heading", { name: "Send the epic back for changes" }).waitFor();
    await page.getByText("Choose which pieces need another look and say what the team found.").waitFor();
    const send = page.getByRole("button", { name: /^Send back/ });
    assert.ok(await send.isDisabled(), "nothing chosen, nothing to send");
    const pieces = page.getByRole("group", { name: "Pieces to reopen" });
    await pieces.getByLabel("Gate the close").check();
    await pieces.getByLabel("An older piece").check();
    const finding = "The same approval step has different names.\nSee both pages.";
    await page.getByLabel("What did the team find?").fill(finding);
    assert.equal(await send.innerText(), "Send back 2 pieces");
    state.sendBackAnswer = [[500, { ok: false, status: 1 }], [200, { ok: true, status: 0 }]];
    await send.click();
    await page.getByRole("heading", { name: "The review wasn't sent back" }).waitFor();
    await page.getByText("Nothing changed. The epic is still open, and no pieces were sent back.").waitFor();
    await page.getByText("Your selections and what the team found are still here.").waitFor();
    assert.ok(await pieces.getByLabel("Gate the close").isChecked());
    assert.ok(await pieces.getByLabel("An older piece").isChecked());
    assert.equal(await page.getByLabel("What did the team find?").inputValue(), finding);
    await page.getByRole("button", { name: "Try again" }).click();
    await page.getByRole("heading", { name: "Review sent back" }).waitFor();
    await page.getByText("2 pieces will be looked at again. The epic remains open.").waitFor();
    const result = await page.locator("main").innerText();
    for (const line of ["Pieces sent back", "Gate the close", "An older piece", "What the team found", "See both pages."])
      assert.ok(result.includes(line), line);
    assert.ok(!result.includes("Serve the page"), "a piece not chosen is not named");
    assert.deepEqual(state.sendBack, [{ pieces: ["ep-1.1", "ep-1.3"], finding }, { pieces: ["ep-1.1", "ep-1.3"], finding }]);
    assert.ok(await page.getByRole("link", { name: "Return to fleet view" }).isVisible());

    // ---- a send-back that failed partway, and decisions whose outcome is unknown ---------------
    const openSendBack = async () => {
      await page.goto(url);
      await page.getByRole("button", { name: "Send the epic back for changes" }).click();
      await page.getByRole("group", { name: "Pieces to reopen" }).getByLabel("Gate the close").check();
      await page.getByRole("group", { name: "Pieces to reopen" }).getByLabel("Serve the page").check();
      await page.getByLabel("What did the team find?").fill("Not yet.");
    };
    await openSendBack();
    state.sendBackAnswer = [[500, { ok: false, status: 6, reopened: ["ep-1.1"] }]];
    await page.getByRole("button", { name: "Send back 2 pieces" }).click();
    await page.getByRole("heading", { name: "The review was only partly sent back" }).waitFor();
    const partial = await page.locator("main").innerText();
    for (const line of ["Something failed partway. These pieces were reopened and will be looked at again:", "Gate the close",
      "The epic is still open and still waits for its review."])
      assert.ok(partial.includes(line), line);
    assert.ok(!partial.includes("Serve the page"), "a piece not reopened is not named");
    assert.equal(await page.getByRole("button", { name: "Try again" }).count(), 0);
    assert.ok(await page.getByRole("link", { name: "Return to fleet view" }).isVisible());
    await openSendBack();
    state.sendBackAnswer = [[500, { ok: false, status: 6, reopened: [] }]];
    await page.getByRole("button", { name: "Send back 2 pieces" }).click();
    await page.getByRole("heading", { name: "We couldn't tell whether this was saved" }).waitFor();
    await openSendBack();
    state.sendBackAnswer = [[504, { ok: false, status: "timeout" }]];
    await page.getByRole("button", { name: "Send back 2 pieces" }).click();
    await page.getByRole("heading", { name: "We couldn't tell whether this was saved" }).waitFor();
    await page.getByText("The page stopped waiting before the board answered. Check the epic in the fleet view before trying again.").waitFor();
    await page.goto(url);
    state.approveAnswer = [[504, { ok: false, status: "timeout" }]];
    await page.getByRole("button", { name: "Approve the epic" }).click();
    await page.getByRole("button", { name: "Approve and close" }).click();
    await page.getByRole("heading", { name: "We couldn't tell whether this was saved" }).waitFor();
    assert.equal(await page.getByRole("button", { name: "Approve the epic" }).count(), 0);
    assert.ok(await page.getByRole("link", { name: "Return to fleet view" }).isVisible());

    // ---- child epics: approved or not, never sent back; no component facts ---------------------
    state.review = { ...rollup(V1, [normal.pieces[0],
      { id: "ep-1.4", title: "Inner approved", kind: "epic", state: "none", evidence: null, error: "", approved: true },
      { id: "ep-1.5", title: "Inner unreviewed", kind: "epic", state: "none", evidence: null, error: "", approved: false }]),
      components: [], shared: [] };
    state.review.pieces[0] = { ...normal.pieces[0], evidence: { ...normal.pieces[0].evidence, checked: undefined } };
    await page.goto(url);
    await page.getByRole("heading", { name: "Did the work achieve its outcome?" }).waitFor();
    const inner = await page.locator("main").innerText();
    for (const line of ["Approved in its own epic review.", "No evidence was recorded for this piece.",
      "No piece recorded which parts it changed.", "Nothing was found that only shows across the pieces."])
      assert.ok(inner.includes(line), line);
    assert.equal(inner.split("Approved in its own epic review.").length, 2, "only the approved child epic says so");
    await page.getByRole("button", { name: "Send the epic back for changes" }).click();
    assert.equal(await page.getByRole("group", { name: "Pieces to reopen" }).getByRole("checkbox").count(), 1, "a child epic is not offered");

    // ---- nothing ready: the empty state -------------------------------------------------------
    state.review = rollup(V1, normal.pieces.map(p => ({ ...p, state: "waiting", evidence: null })));
    await page.goto(url);
    await page.getByRole("heading", { name: "Waiting for evidence" }).waitFor();
    await page.getByText("0 of 3 pieces are ready. The evidence will appear here when it is available.").waitFor();
    assert.equal(await page.getByText("Not ready yet", { exact: true }).count(), 3);
    assert.ok(await page.getByRole("link", { name: "Return to fleet view" }).first().isVisible());
    assert.equal(await page.getByRole("button", { name: "Approve the epic" }).count(), 0);

    // ---- some evidence unreadable, then readable on Try again ----------------------------------
    state.review = rollup(V1, [normal.pieces[0],
      { id: "ep-1.2", title: "Serve the page", kind: "task", state: "unreadable", evidence: null, error: "The evidence file is not JSON." },
      { id: "ep-1.3", title: "An older piece", kind: "task", state: "waiting", evidence: null, error: "" }]);
    await page.goto(url);
    await page.getByRole("heading", { name: "Some evidence couldn't be read" }).waitFor();
    await page.getByText("Approval is unavailable until every piece can be reviewed.").waitFor();
    for (const word of ["Ready to read", "Couldn't be read", "Not ready yet"])
      assert.ok(await page.getByText(word, { exact: true }).first().isVisible(), word);
    await page.getByRole("heading", { name: "Available evidence" }).waitFor();
    assert.ok(await page.getByRole("heading", { name: "Gate the close" }).isVisible());
    assert.ok(await page.getByRole("button", { name: "Approve the epic" }).isDisabled());
    state.review = normal;
    await page.getByRole("button", { name: "Try again" }).click();
    await page.getByRole("heading", { name: "Some evidence couldn't be read" }).waitFor({ state: "hidden" });
    assert.ok(await page.getByRole("button", { name: "Approve the epic" }).isEnabled());

    // ---- a failed read of the whole review ----------------------------------------------------
    state.review = null;
    await page.goto(url);
    await page.getByRole("heading", { name: "Some evidence couldn't be read" }).waitFor();
    assert.equal(await page.getByRole("button", { name: "Approve the epic" }).count(), 0);

    // ---- narrow: one column, contents wrap, nothing wider than the screen ---------------------
    state.review = normal;
    await page.setViewportSize({ width: 360, height: 800 });
    await page.goto(url);
    await page.getByRole("heading", { name: "Did the work achieve its outcome?" }).waitFor();
    const narrow = await page.evaluate(() => {
      const tops = [...document.querySelectorAll("nav[aria-label='Contents'] a")].map(a => a.getBoundingClientRect().top);
      return { overflow: document.documentElement.scrollWidth - document.documentElement.clientWidth, rows: new Set(tops).size };
    });
    assert.ok(narrow.overflow <= 0, `the page is ${narrow.overflow}px wider than the screen`);
    assert.ok(narrow.rows > 1, "the contents wrap");
    assert.deepEqual(errors, []);
  } finally {
    await browser.close();
    server.kill();
  }
}

main().catch(error => { console.error(error); server.kill(); process.exit(1); });
