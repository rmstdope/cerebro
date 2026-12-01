import { type Page, expect, test } from "@playwright/test";

test("loads data and requests the event stream through Vite", async ({ page }) => {
  const fleet = page.waitForResponse((response) => new URL(response.url()).pathname === "/api/fleet");
  const events = page.waitForRequest((request) => new URL(request.url()).pathname === "/api/events");

  await page.goto("/");

  expect((await fleet).status()).toBe(200);
  expect((await events).method()).toBe("GET");
  await expect(page.getByRole("heading", { level: 1, name: "Cerebro" })).toBeVisible();
  // Whichever the live fleet view is doing; the pill says one or the other.
  await expect(page.getByText(/^(Read-only|Supervised)$/)).toBeVisible();
});

const past = (from: number, to: number) => Array.from({ length: to - from + 1 }, (_, i) => `\u001b]7717;[{"t":"old ${from + i}"}]\u0007`).join("");
const lines = (from: number, to: number) => Array.from({ length: to - from + 1 }, (_, i) => `line ${from + i}\r\n`).join("");

// A negative is proven after a known number of polls, run on the page's clock rather than waited
// out (cb-swd9). 500ms is the session's poll. Needs `page.clock.install()` before the page opens.
async function polls(page: Page, count: () => number, more = 3) {
  const target = count() + more;
  await expect.poll(async () => { await page.clock.runFor(500); return count(); }, { intervals: [10] }).toBeGreaterThanOrEqual(target);
}

async function hostSession(page: Page, opening = "\u001b[8;5;40t" + lines(1, 50)) {
  let stream = opening;
  // Polls asking from the end of the stream: the page has taken everything the log holds.
  let caughtUp = 0;
  await page.route("/api/fleet", (route) =>
    route.fulfill({ json: { state: "fresh", value: [{ name: "Storm", role: "producer", state: "working", bead: "cb-1" }] } }),
  );
  await page.route(/\/api\/sessions\/Storm(\?|$)/, (route) => {
    const query = new URL(route.request().url()).searchParams;
    const reset = !query.has("log");
    const from = reset ? 0 : Number(query.get("from"));
    if (from === stream.length) caughtUp += 1;
    return route.fulfill({ json: { state: "live", log: "Storm.1-0-0.log", reset, data: stream.slice(from), offset: stream.length, more: false } });
  });
  await page.goto("/");
  await page.getByRole("button", { name: /Storm/ }).click();
  const region = page.getByRole("region", { name: "Storm session" });
  return { rows: region.locator(".xterm-rows"), history: region.locator(".history"), screen: region.locator(".screen"), append: (text: string) => { stream += text; }, settle: () => polls(page, () => caughtUp) };
}

test("shows a running agent's session and follows new output at the bottom", async ({ page }) => {
  const session = await hostSession(page);
  await expect(session.rows).toContainText("line 50");

  session.append(lines(51, 51));

  await expect(session.rows).toContainText("line 51");
});

test("keeps a scrolled-back session where the reader left it", async ({ page }) => {
  await page.clock.install();
  const session = await hostSession(page);
  await expect(session.rows).toContainText("line 50");

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").hover();
  await page.mouse.wheel(0, -2000);
  await expect(session.rows).not.toContainText("line 50");
  const before = await session.rows.innerText();
  session.append(lines(51, 51));
  await session.settle();

  expect(await session.rows.innerText()).toBe(before);
});

test("draws the session at the size its log last set", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t" + "\u001b[8;12;60t" + lines(1, 3));
  await expect(session.rows).toContainText("line 3");

  await expect(session.rows.locator(":scope > div")).toHaveCount(12);
});

test("offers the lines a full-screen CLI scrolled away above its screen", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t\u001b[?1049h" + past(1, 60) + "live screen");
  await expect(session.rows).toContainText("live screen");
  await expect(session.history.getByText("old 60", { exact: true })).toBeInViewport();
  await expect(session.history.getByText("old 1", { exact: true })).not.toBeInViewport();

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").hover();
  await page.mouse.wheel(0, -100000);

  await expect(session.history.getByText("old 1", { exact: true })).toBeInViewport();
});

test("follows new history at the bottom and leaves a reader scrolled back where they are", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t\u001b[?1049h" + past(1, 60) + "live screen");
  await expect(session.history.getByText("old 60", { exact: true })).toBeInViewport();

  session.append(past(61, 61));
  await expect(session.history.getByText("old 61", { exact: true })).toBeInViewport();

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").hover();
  await page.mouse.wheel(0, -100000);
  await expect(session.history.getByText("old 1", { exact: true })).toBeInViewport();
  const top = await session.screen.evaluate(element => element.scrollTop);
  session.append(past(62, 70));
  await expect(session.history.getByText("old 70", { exact: true })).toHaveCount(1);

  expect(await session.screen.evaluate(element => element.scrollTop)).toBe(top);
  await expect(session.history.getByText("old 1", { exact: true })).toBeInViewport();
});

test("keeps the last 10,000 lines of history, quickly", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t\u001b[?1049h" + past(1, 20000) + "live screen");

  await expect(session.rows).toContainText("live screen", { timeout: 3000 });
  await expect(session.history.locator(":scope > div")).toHaveCount(10000);
  await expect(session.history.locator(":scope > div").first()).toHaveText("old 10001");
});

test("holds a reader's place in history while the oldest lines are dropped", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t\u001b[?1049h" + past(1, 10000) + "live screen");
  await expect(session.rows).toContainText("live screen");
  const topLine = () => session.screen.evaluate(element => {
    const top = element.getBoundingClientRect().top;
    return [...element.querySelectorAll(".history > div")].find(line => line.getBoundingClientRect().bottom > top + 1)?.textContent;
  });
  await session.screen.evaluate(element => { element.scrollTop = element.scrollHeight / 2; });
  const before = await topLine();

  session.append(past(10001, 10050));
  await expect(session.history.getByText("old 10050", { exact: true })).toHaveCount(1);
  await expect(session.history.getByText("old 50", { exact: true })).toHaveCount(0);

  expect(await topLine()).toBe(before);
});

test("draws history in the colours the CLI used", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t\u001b[?1049h\u001b]7717;[{\"t\":\"red\",\"fg\":1},{\"t\":\"rgb\",\"bg\":\"#010203\"}]\u0007live");
  await expect(session.rows).toContainText("live");

  await expect(session.history.getByText("red", { exact: true })).toHaveCSS("color", "rgb(204, 0, 0)");
  await expect(session.history.getByText("rgb", { exact: true })).toHaveCSS("background-color", "rgb(1, 2, 3)");
});

test("keeps history out of the way of a CLI on the normal screen", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t\u001b[?1049h" + past(1, 3) + "\u001b[?1049lback to the shell");
  await expect(session.rows).toContainText("back to the shell");

  await expect(session.history).toBeHidden();
});

test("starts history afresh with a new log", async ({ page }) => {
  const first = "\u001b[8;5;40t\u001b[?1049h" + past(1, 30) + "first log";
  const second = "\u001b[8;5;40t" + past(1, 4) + "\u001b[?1049hsecond log";
  let followed = 0;
  await page.clock.install();
  await page.route("/api/fleet", (route) =>
    route.fulfill({ json: { state: "fresh", value: [{ name: "Storm", role: "producer", state: "working", bead: "cb-1" }] } }),
  );
  await page.route(/\/api\/sessions\/Storm/, (route) => {
    const log = new URL(route.request().url()).searchParams.get("log");
    const from = Number(new URL(route.request().url()).searchParams.get("from"));
    // The old log, then at once a new one that carries some of the same history.
    if (log === null) return route.fulfill({ json: { state: "live", log: "Storm.1-0-0.log", reset: true, data: first, offset: first.length, more: true } });
    if (log === "Storm.1-0-0.log") return route.fulfill({ json: { state: "live", log: "Storm.1-1-1.log", reset: true, data: second, offset: second.length, more: false } });
    followed += 1;
    return route.fulfill({ json: { state: "live", log: "Storm.1-1-1.log", reset: false, data: second.slice(from), offset: second.length, more: false } });
  });
  await page.goto("/");
  await page.getByRole("button", { name: /Storm/ }).click();
  const region = page.getByRole("region", { name: "Storm session" });

  await expect(region.locator(".xterm-rows")).toContainText("second log");
  await polls(page, () => followed);
  await expect(region.locator(".history > div")).toHaveCount(4);
});

test("does not offer a session for a dead agent", async ({ page }) => {
  await page.route("/api/fleet", (route) =>
    route.fulfill({ json: { state: "fresh", value: [{ name: "Rogue", role: "producer", state: "dead" }] } }),
  );

  await page.goto("/");
  await page.getByRole("button", { name: /Rogue/ }).click();

  await expect(page.getByRole("region", { name: "Rogue details" })).toContainText("not running");
  await expect(page.getByRole("region", { name: "Rogue session" })).toHaveCount(0);
});

test("draws an up agent green and names the bead it was handed, as the fleet view does", async ({ page }) => {
  await page.route("/api/fleet", route => route.fulfill(fleetOf(
    { name: "Cyclops", role: "producer", state: "Up", bead: "cb-njw" },
    { name: "Storm", role: "producer", state: "Starting", bead: "cb-e26" },
  )));
  await page.goto("/");

  const fleet = page.getByRole("complementary", { name: "Fleet" });
  const cyclops = fleet.getByRole("button", { name: /Cyclops/ });
  const storm = fleet.getByRole("button", { name: /Storm/ });
  await expect(cyclops).toContainText("cb-njw");
  await expect(cyclops.locator("[data-state]")).toHaveClass(/bg-emerald-500/);
  await expect(storm).toContainText("cb-e26");
  await expect(storm.locator("[data-state]")).toHaveClass(/border-dotted/);
});

test("tells a standby agent from a dead one in the offline list", async ({ page }) => {
  await page.route("/api/fleet", route => route.fulfill(fleetOf(
    { name: "Rogue", role: "producer", state: "Dead" },
    { name: "Moira", role: "user-feedback", state: "Standby" },
  )));
  await page.goto("/");

  const fleet = page.getByRole("complementary", { name: "Fleet" });
  await expect(fleet).toContainText("Offline · 2");
  const moira = fleet.getByRole("button", { name: /Moira/ });
  const rogue = fleet.getByRole("button", { name: /Rogue/ });
  await expect(moira).toContainText("standby");
  await expect(rogue).toContainText("dead");
  await expect(moira.locator("[data-state]")).toHaveAttribute("data-state", "standby");
  await expect(rogue.locator("[data-state]")).toHaveAttribute("data-state", "dead");
  await expect(fleet.getByRole("button").filter({ hasText: /Moira|Rogue/ }).first()).toContainText("Moira");

  await moira.click();
  await expect(page.getByRole("region", { name: "Moira details" })).toContainText("on standby");
  await rogue.click();
  await expect(page.getByRole("region", { name: "Rogue details" })).toContainText("not running");
});

const fleetOf = (...agents: object[]) => ({ json: { state: "fresh", value: agents } });
const bead = (id: string, title: string, extra: object = {}) => ({ id, title, status: "open", issue_type: "feature", labels: [], priority: 2, ...extra });
const emptyWork = { claimed: [], planned: [], being_planned: [], ux_agreed: [], unplanned: [], paused: [], merged: [] };

test("opens on the agent that is asking, and says so above the page", async ({ page }) => {
  await page.route("/api/fleet", route => route.fulfill(fleetOf(
    { name: "Storm", role: "producer", state: "Working", bead: "cb-1" },
    { name: "Cyclops", role: "producer", state: "Asking", bead: "cb-2" },
    { name: "Rogue", role: "producer", state: "Dead" },
  )));
  await page.route(/\/api\/sessions\//, route => route.fulfill({ json: { state: "absent" } }));
  await page.goto("/");

  await expect(page.getByRole("region", { name: "Cyclops details" })).toBeVisible();
  await expect(page.getByText("Cyclops is asking you a question on cb-2")).toBeVisible();
  await expect(page.getByRole("complementary", { name: "Fleet" })).toContainText("Offline · 1");

  await page.getByRole("button", { name: /Storm/ }).click();
  await expect(page.getByRole("region", { name: "Storm details" })).toBeVisible();
  await page.getByRole("button", { name: "View session" }).click();
  await expect(page.getByRole("region", { name: "Cyclops details" })).toBeVisible();
});

test("the page says a bead needs you from the board's flag, not its labels", async ({ page }) => {
  await page.route("/api/fleet", route => route.fulfill(fleetOf({ name: "Storm", role: "producer", state: "Dead" })));
  await page.route(/\/api\/beads\//, route => route.fulfill({ json: { id: "cb-1", title: "Held bead", status: "open" } }));
  await page.route("/api/work", route => route.fulfill({ json: { state: "fresh", updated_at: new Date().toISOString(), value: {
    ...emptyWork, paused: [bead("cb-1", "Held bead"), bead("cb-2", "Labelled bead", { labels: ["human"] })], needs_navigator: ["cb-1"] } } }));
  await page.goto("/");

  await expect(page.getByText("cb-1 Held bead is waiting for human input.")).toBeVisible();
  await expect(page.getByText(/is waiting for human input/)).toHaveCount(1);
  await page.getByRole("button", { name: "work", exact: true }).click();
  await expect(page.getByRole("button", { name: /Held bead/ })).toContainText("needs you");
  await expect(page.getByRole("button", { name: /Labelled bead/ })).not.toContainText("needs you");

  await page.getByRole("button", { name: "Open", exact: true }).click();
  await expect(page.getByRole("dialog")).toContainText("Awaiting human input");
});

test("the Follow switch tells whether the session follows, and turning it on returns to the bottom", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;5;40t\u001b[?1049h" + past(1, 200) + "live screen");
  const follow = page.getByRole("switch", { name: "Follow new output" });
  await expect(session.rows).toContainText("live screen");
  await expect(follow).toBeChecked();

  await session.screen.evaluate(element => { element.scrollTop = 0; element.dispatchEvent(new Event("scroll")); });
  await expect(follow).not.toBeChecked();

  await follow.click();
  await expect(follow).toBeChecked();
  await expect(page.getByRole("button", { name: "Jump to the bottom" })).toHaveCount(0);
  expect(await session.screen.evaluate(element => element.scrollHeight - element.scrollTop - element.clientHeight)).toBeLessThan(4);
});

test("Follow stays on while a session larger than the pane loads and resizes", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;83;400t\u001b[?1049h" + past(1, 60) + "\u001b[8;52;125t" + past(61, 200) + "live screen");
  await expect(session.rows).toContainText("live screen");

  await expect(page.getByRole("switch", { name: "Follow new output" })).toBeChecked();
  expect(await session.screen.evaluate(element => element.scrollHeight - element.scrollTop - element.clientHeight)).toBeLessThan(4);
});

test("a screen taller than the pane is drawn small enough to show all of it", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 600 });
  const rows = Array.from({ length: 52 }, (_, i) => `\u001b[${i + 1};1Hrow ${i + 1}`).join("");
  const session = await hostSession(page, "\u001b[8;52;125t\u001b[?1049h" + past(1, 30) + rows);
  await expect(session.rows).toContainText("row 52");

  await expect(session.rows.getByText("row 1", { exact: true })).toBeInViewport({ ratio: 0.9 });
  await expect(session.rows.getByText("row 52", { exact: true })).toBeInViewport({ ratio: 0.9 });
});

test("the session's box is the size of its screen, and follows it when the pty resizes", async ({ page }) => {
  await page.setViewportSize({ width: 1600, height: 1000 });
  const session = await hostSession(page, "\u001b[8;20;100t\u001b[?1049h" + past(1, 30) + "\u001b[20;1Hlast row");
  await expect(session.rows).toContainText("last row");
  const box = async () => {
    const screen = await session.screen.boundingBox();
    const drawn = await session.screen.locator(".xterm-screen").boundingBox();
    return { rows: screen!.height - drawn!.height, cols: screen!.width - drawn!.width };
  };
  // Only the box's padding, and a scrollbar, around the drawn screen.
  await expect.poll(async () => (await box()).rows).toBeLessThan(20);
  await expect.poll(async () => (await box()).cols).toBeLessThan(45);
  const wide = (await session.screen.boundingBox())!;

  session.append("\u001b[8;10;70t\u001b[10;1Hsmaller");
  await expect(session.rows).toContainText("smaller");
  await expect.poll(async () => (await session.screen.boundingBox())!.width).toBeLessThan(wide.width * 0.8);
  await expect.poll(async () => (await session.screen.boundingBox())!.height).toBeLessThan(wide.height * 0.7);
  await expect.poll(async () => (await box()).rows).toBeLessThan(20);
  await expect.poll(async () => (await box()).cols).toBeLessThan(45);
});

test("the Follow switch reads and sets xterm's own scrollback on the normal screen", async ({ page }) => {
  await page.clock.install();
  const session = await hostSession(page);
  const follow = page.getByRole("switch", { name: "Follow new output" });
  await expect(session.rows).toContainText("line 50");

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").hover();
  await page.mouse.wheel(0, -2000);
  await expect(follow).not.toBeChecked();
  await follow.click();
  await expect(follow).toBeChecked();
  await expect(session.rows).toContainText("line 50");

  await follow.click();
  await expect(follow).not.toBeChecked();
  session.append(lines(51, 60));
  await session.settle();
  await expect(session.rows).toContainText("line 50");
  await expect(session.rows).not.toContainText("line 60");
  await expect(follow).not.toBeChecked();

  await follow.click();
  await expect(session.rows).toContainText("line 60");
});

test("Follow off holds even before the session has any scrollback", async ({ page }) => {
  await page.clock.install();
  const session = await hostSession(page, "\u001b[8;5;40t" + lines(1, 2));
  const follow = page.getByRole("switch", { name: "Follow new output" });
  await expect(session.rows).toContainText("line 2");

  await follow.click();
  session.append(lines(3, 20));
  await session.settle();

  await expect(follow).not.toBeChecked();
  await expect(session.rows).not.toContainText("line 20");
});

test("switches between the dark and light themes and remembers the choice", async ({ page }) => {
  await page.emulateMedia({ colorScheme: "dark" });
  await page.goto("/");
  await expect(page.locator("html")).toHaveClass(/dark/);

  await page.getByRole("button", { name: "Use the light theme" }).click();
  await expect(page.locator("html")).not.toHaveClass(/dark/);
  await page.reload();

  await expect(page.locator("html")).not.toHaveClass(/dark/);
  await expect(page.getByRole("button", { name: "Use the dark theme" })).toBeVisible();
});

test("groups the board by epic, filters it, and opens a bead", async ({ page }) => {
  await page.route("/api/fleet", route => route.fulfill(fleetOf()));
  await page.route("/api/work", route => route.fulfill({ json: { state: "fresh", value: { ...emptyWork,
    unplanned: [bead("cb-9.1", "Command palette"), bead("cb-7", "Loose bug", { issue_type: "bug", priority: null })],
    claimed: [bead("cb-9.2", "Live session view", { status: "in_progress", assignee: "Storm", priority: 1 })],
    reviews: [bead("cb-9.3", "Held for review", { status: "in_progress", assignee: "ship", labels: ["shipping", "impl:review"] })],
    epics: { "cb-9": "Web console" },
  } } }));
  await page.goto("/");
  await page.getByRole("button", { name: "work" }).click();

  const backlog = page.getByRole("region", { name: "Backlog" });
  await expect(backlog.getByText("Web console")).toBeVisible();
  await expect(backlog.getByText("No epic")).toBeVisible();
  await expect(backlog.getByText("unranked")).toBeVisible();
  await expect(page.getByRole("region", { name: "In progress" })).toContainText("Storm");
  await expect(page.getByRole("region", { name: "In progress" })).toContainText("Held for review");

  await page.getByRole("group", { name: "Type" }).getByRole("button", { name: "bug", exact: true }).click();
  await expect(backlog.getByText("Command palette")).toHaveCount(0);
  await expect(backlog.getByText("Loose bug")).toBeVisible();

  await backlog.getByText("Loose bug").click();
  const dialog = page.getByRole("dialog");
  await expect(dialog).toHaveCount(0);
  await backlog.getByText("Loose bug").click();
  await expect(dialog).toContainText("cb-7");
  await expect(dialog).toContainText("Backlog");
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);
});

const board = async (page: Page) => {
  await page.route("/api/fleet", route => route.fulfill(fleetOf()));
  await page.route("/api/work", route => route.fulfill({ json: { state: "fresh", value: { ...emptyWork,
    unplanned: [bead("cb-1", "First", { priority: 0 }), bead("cb-2", "Second", { priority: 1 }), bead("cb-3", "Third", { priority: 2 })],
    claimed: [bead("cb-4", "Fourth", { status: "in_progress", assignee: "Storm" })],
    merged: [bead("cb-5", "Fifth"), bead("cb-6", "Sixth")],
  } } }));
  await page.goto("/");
  await page.getByRole("button", { name: "work" }).click();
  await expect(page.getByText("Sixth")).toBeVisible();
};
const selectedCard = (page: Page) => page.locator("button[aria-current=true]");

test("a click on a card selects it, and a second click opens it", async ({ page }) => {
  await board(page);
  await page.route("/api/beads/cb-2", route => route.fulfill({ json: { id: "cb-2", title: "Second" } }));

  await page.getByText("Second").click();
  await expect(selectedCard(page)).toContainText("cb-2");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  await page.getByText("Third").click();
  await expect(selectedCard(page)).toContainText("cb-3");
  await expect(page.getByRole("dialog")).toHaveCount(0);

  await page.getByText("Second").click();
  await page.getByText("Second").click();
  await expect(page.getByRole("dialog")).toContainText("cb-2");
});

test("the arrow keys move around the board and Enter opens the card", async ({ page }) => {
  await board(page);
  await page.route("/api/beads/cb-5", route => route.fulfill({ json: { id: "cb-5", title: "Fifth" } }));
  const press = async (key: string, id: string) => {
    await page.keyboard.press(key);
    await expect(selectedCard(page)).toContainText(id);
  };

  await press("ArrowDown", "cb-1");
  await press("ArrowDown", "cb-2");
  await press("ArrowDown", "cb-3");
  await press("ArrowDown", "cb-3");
  await press("ArrowRight", "cb-4");
  await press("ArrowRight", "cb-5");
  await press("ArrowDown", "cb-6");
  await press("ArrowUp", "cb-5");
  await press("ArrowRight", "cb-5");
  await press("ArrowLeft", "cb-4");
  await press("ArrowLeft", "cb-1");
  await press("ArrowRight", "cb-4");
  await press("ArrowRight", "cb-5");

  await page.keyboard.press("Enter");
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("cb-5");
  await page.keyboard.press("ArrowLeft");
  await expect(selectedCard(page)).toContainText("cb-5");
  await page.keyboard.press("Escape");
  await expect(dialog).toHaveCount(0);

  await page.getByRole("group", { name: "Priority" }).getByRole("button", { name: "All" }).focus();
  await page.keyboard.press("Enter");
  await expect(dialog).toHaveCount(0);

  await page.getByLabel("Search beads").fill("i");
  await page.keyboard.press("ArrowLeft");
  await expect(selectedCard(page)).toContainText("cb-5");
});

test("an open bead shows everything bd holds about it, a tab per text", async ({ page }) => {
  await board(page);
  await page.route("/api/beads/cb-4", route => route.fulfill({ json: {
    id: "cb-4", title: "Fourth", status: "in_progress", issue_type: "feature", labels: ["planned", "ux:agreed"], owner: "henrik@example.com",
    created_at: "2026-09-22T12:58:07Z", created_by: "Henrik", parent: "cb-0", close_reason: "Delivered in PR #1",
    description: "What it is, with <b>markup</b> left as text.", design: "## Context\n\nHow it is built:\n\n- one\n- two", acceptance_criteria: "It works.", runbook: "Start with the safe path.",
    metadata: { paused_at: "2026-09-22T13:46:37Z" }, comment_count: 3, revision: "r-42",
    dependencies: [{ id: "cb-0", title: "The epic", status: "open", issue_type: "epic", dependency_type: "parent-child" }],
  } }));

  await page.getByText("Fourth").dblclick();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByText("ux:agreed")).toBeVisible();
  const tabs = dialog.getByRole("tab");
  await expect(tabs).toHaveText(["Overview", "Description", "Design", "Acceptance criteria", "Runbook", "Raw"]);
  await expect(dialog.getByRole("tab", { name: "Overview" })).toHaveAttribute("aria-selected", "true");
  const panel = dialog.getByRole("tabpanel");
  for (const text of ["henrik@example.com", "Henrik", "Delivered in PR #1", "paused_at", "comment count", "3"])
    await expect(panel).toContainText(text);
  await expect(panel.getByRole("region", { name: "Depends on" })).toContainText("The epic");
  await expect(panel.getByRole("region", { name: "Depends on" })).toContainText("parent-child");

  await dialog.getByRole("tab", { name: "Design" }).click();
  await expect(panel.getByRole("heading", { name: "Context" })).toBeVisible();
  await expect(panel.getByRole("listitem")).toHaveText(["one", "two"]);

  await dialog.getByRole("tab", { name: "Design" }).press("ArrowLeft");
  await expect(dialog.getByRole("tab", { name: "Description" })).toHaveAttribute("aria-selected", "true");
  await expect(panel).toContainText("with <b>markup</b> left as text.");
  await expect(panel.locator("b")).toHaveCount(0);

  await dialog.getByRole("tab", { name: "Runbook" }).click();
  await expect(panel).toContainText("Start with the safe path.");

  await dialog.getByRole("tab", { name: "Raw" }).click();
  await expect(panel).toContainText('"revision": "r-42"');
});

test("a bead whose details cannot be read says so", async ({ page }) => {
  await board(page);
  await page.route("/api/beads/cb-6", route => route.fulfill({ status: 502, json: { error: "bd timed out" } }));

  await page.getByText("Sixth").dblclick();
  await expect(page.getByRole("dialog").getByRole("alert")).toContainText("bd timed out");
  await expect(page.getByRole("dialog")).toContainText("cb-6");
});

test("an answer that is not a bead is a failure, not an empty bead", async ({ page }) => {
  await board(page);
  await page.route("/api/beads/cb-6", route => route.fulfill({ contentType: "text/html", body: "<!doctype html><html></html>" }));

  await page.getByText("Sixth").dblclick();
  await expect(page.getByRole("dialog").getByRole("alert")).toContainText("Couldn’t load the rest of this bead");
});

test("a digit ranks the chosen bead, and the board shows it", async ({ page }) => {
  await board(page);
  const asked: unknown[] = [];
  await page.route("/api/beads/cb-2/priority", async route => {
    asked.push({ body: route.request().postDataJSON(), input: route.request().headers()["x-cerebro-input"] });
    await page.unroute("/api/work");
    await page.route("/api/work", work => work.fulfill({ json: { state: "fresh", value: { ...emptyWork,
      unplanned: [bead("cb-2", "Second", { priority: 0 }), bead("cb-1", "First", { priority: 0 }), bead("cb-3", "Third", { priority: 2 })] } } }));
    await route.fulfill({ json: { done: true, text: "cb-2: P1 → P0" } });
  });

  await page.getByText("Second").click();
  await page.keyboard.press("0");
  await expect(page.getByRole("status", { name: "Ranking" })).toHaveText("cb-2: P1 → P0");
  expect(asked).toEqual([{ body: { to: 0, from: 1 }, input: "1" }]);
  await expect(selectedCard(page)).toContainText("P0");

  await page.getByLabel("Search beads").fill("3");
  await expect(page.getByLabel("Search beads")).toHaveValue("3");
  expect(asked).toHaveLength(1);
});

test("a ranking bd refuses is said in red", async ({ page }) => {
  await board(page);
  await page.route("/api/beads/cb-3/priority", route => route.fulfill({ status: 502, json: { done: false, text: "bd would not set cb-3 to P4" } }));

  await page.getByText("Third").click();
  await page.keyboard.press("4");
  const said = page.getByRole("status", { name: "Ranking" });
  await expect(said).toHaveText("bd would not set cb-3 to P4");
  await expect(said).toHaveClass(/text-destructive/);
});

test("the arrow keys move through the fleet list, and the session follows", async ({ page }) => {
  await page.route("/api/fleet", route => route.fulfill(fleetOf(
    { name: "Storm", role: "producer", state: "working", bead: "cb-1" },
    { name: "Cyclops", role: "producer", state: "working", bead: "cb-2" },
    { name: "Rogue", role: "producer", state: "Dead" },
    { name: "Moira", role: "user-feedback", state: "Standby" },
  )));
  // The arrow keys pressed on a session's screen are typed into it; this spec answers them itself
  // rather than leaning on the session regex below, so none reaches the shared service.
  await page.route(/\/api\/sessions\/[^/]+\/input$/, route => route.fulfill({ status: 204 }));
  await page.route(/\/api\/sessions\/(Storm|Cyclops)(\?|$)/, route => {
    const name = new URL(route.request().url()).pathname.split("/").pop()!;
    return route.fulfill({ json: { state: "live", log: `${name}.log`, reset: true, data: `this is ${name}\r\n`, offset: 10, more: false } });
  });
  await page.goto("/");
  const fleet = page.getByRole("complementary", { name: "Fleet" });
  const current = fleet.locator("button[aria-current=true]");
  await fleet.getByRole("button", { name: /Storm/ }).click();
  await expect(page.getByRole("region", { name: "Storm session" }).locator(".xterm-rows")).toContainText("this is Storm");

  await page.keyboard.press("ArrowDown");
  await expect(current).toContainText("Cyclops");
  await expect(page.getByRole("region", { name: "Cyclops session" }).locator(".xterm-rows")).toContainText("this is Cyclops");
  await page.keyboard.press("ArrowDown");
  await expect(current).toContainText("Moira");
  await expect(page.getByRole("region", { name: "Moira details" })).toContainText("on standby");
  await page.keyboard.press("ArrowDown");
  await expect(current).toContainText("Rogue");
  await page.keyboard.press("ArrowDown");
  await expect(current).toContainText("Rogue");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await page.keyboard.press("ArrowUp");
  await expect(current).toContainText("Storm");

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").click();
  await page.keyboard.press("ArrowDown");
  await expect(current).toContainText("Storm");
  await fleet.getByLabel("Filter agents").fill("o");
  await page.keyboard.press("ArrowDown");
  await expect(current).toContainText("Storm");
});

test("a small screen's box still has room for its name and its controls", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;10;20t" + lines(1, 3));
  await expect(session.rows).toContainText("line 3");
  const region = page.getByRole("region", { name: "Storm session" });

  await expect(region.getByText("Storm · 20×10")).toBeVisible();
  const name = await region.getByText("Storm · 20×10").evaluate(e => e.scrollWidth <= e.clientWidth);
  expect(name).toBe(true);
  await expect(region.getByRole("button", { name: "Full screen" })).toBeInViewport({ ratio: 1 });
  const card = (await region.boundingBox())!;
  const button = (await region.getByRole("button", { name: "Full screen" }).boundingBox())!;
  expect(button.x + button.width).toBeLessThanOrEqual(card.x + card.width);
});

test("a session that goes away says so over its last screen", async ({ page }) => {
  let absent = false;
  const session = await hostSession(page, "\u001b[8;20;100t\u001b[?1049h" + past(1, 30) + "\u001b[20;1Hlast row");
  await expect(session.rows).toContainText("last row");
  await page.route(/\/api\/sessions\/Storm/, route => absent ? route.fulfill({ json: { state: "absent" } }) : route.fallback());
  absent = true;

  const message = page.getByText("No screen for this session.", { exact: false });
  await expect(message).toBeInViewport({ ratio: 1 });
  await expect(message).toBeVisible();
  const box = (await message.boundingBox())!;
  const last = (await session.rows.getByText("last row").boundingBox())!;
  expect(box.y + box.height).toBeGreaterThanOrEqual(last.y + last.height);
});

test("text on a screen whose CLI asked for the mouse can still be selected", async ({ page }) => {
  const session = await hostSession(page, "\u001b[8;10;60t\u001b[?1049h" + past(1, 5) + "\u001b[?1003h\u001b[?1006h\u001b[3;1Hselect me please");
  await expect(session.rows).toContainText("select me please");

  const text = (await session.rows.getByText("select me please").boundingBox())!;
  await page.mouse.move(text.x + 2, text.y + text.height / 2);
  await page.mouse.down();
  await page.mouse.move(text.x + text.width - 2, text.y + text.height / 2, { steps: 5 });
  await page.mouse.up();

  await expect(page.getByRole("region", { name: "Storm session" }).locator(".xterm-selection div")).not.toHaveCount(0);
});

test("what is typed into a focused session goes to its agent, in order", async ({ page }) => {
  const typed: string[] = [];
  const headers: Record<string, string>[] = [];
  const session = await hostSession(page, "\u001b[8;10;60t\u001b[?1004h" + lines(1, 3));
  await page.route("/api/sessions/Storm/input", async route => {
    headers.push(route.request().headers());
    typed.push(route.request().postData() ?? "");
    await new Promise(resolve => setTimeout(resolve, 50));
    await route.fulfill({ status: 204 });
  });
  await expect(session.rows).toContainText("line 3");

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").click();
  await page.keyboard.type("hello there");
  await page.keyboard.press("Enter");
  await page.keyboard.press("Control+C");

  await expect.poll(() => typed.join("")).toBe("hello there\r\u0003");
  expect(headers.every(header => header["x-cerebro-input"] === "1")).toBe(true);
});

test("typing into a session scrolled back returns it to the bottom", async ({ page }) => {
  const session = await hostSession(page);
  await page.route("/api/sessions/Storm/input", route => route.fulfill({ status: 204 }));
  const follow = page.getByRole("switch", { name: "Follow new output" });
  await expect(session.rows).toContainText("line 50");
  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").hover();
  await page.mouse.wheel(0, -2000);
  await expect(follow).not.toBeChecked();

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").click();
  await page.keyboard.type("x");

  await expect(follow).toBeChecked();
  await expect(session.rows).toContainText("line 50");
});

test("what the screen answers the CLI's queries is not typed into the agent", async ({ page }) => {
  const typed: string[] = [];
  await page.route("/api/sessions/Storm/input", route => { typed.push(route.request().postData() ?? ""); return route.fulfill({ status: 204 }); });
  const session = await hostSession(page, "\u001b[8;10;60t\u001b[6n\u001b[c\u001b[>c\u001b[5n\u001b]11;?\u0007\u001b[?2004$p" + lines(1, 3));
  await expect(session.rows).toContainText("line 3");
  session.append("\u001b[6n" + lines(4, 4));
  await expect(session.rows).toContainText("line 4");

  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").click();
  await page.keyboard.type("x");

  // Input goes one request at a time in the order typed, so an answer typed into the agent would
  // arrive before the x, or between it and the y.
  await expect.poll(() => typed.join("")).toBe("x");
  await page.keyboard.type("y");
  await expect.poll(() => typed.join("")).toBe("xy");
});

test("a long paste is typed in pieces, in order, and what is refused says so", async ({ page }) => {
  const typed: string[] = [];
  let refuse = false;
  const session = await hostSession(page, "\u001b[8;10;60t" + lines(1, 3));
  await page.route("/api/sessions/Storm/input", route => {
    typed.push(route.request().postData() ?? "");
    return route.fulfill({ status: refuse ? 503 : 204 });
  });
  await expect(session.rows).toContainText("line 3");
  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").click();
  const text = "é".repeat(50_000) + "end";

  await page.evaluate(text => {
    const event = new ClipboardEvent("paste", { clipboardData: new DataTransfer(), bubbles: true, cancelable: true });
    event.clipboardData!.setData("text/plain", text);
    document.querySelector(".xterm-helper-textarea")!.dispatchEvent(event);
  }, text);

  await expect.poll(() => typed.join("")).toBe(text);
  expect(typed.length).toBeGreaterThan(1);
  expect(typed.every(body => new TextEncoder().encode(body).length <= 64 * 1024)).toBe(true);
  await expect(page.getByRole("status").filter({ hasText: "Not typed" })).toHaveCount(0);

  refuse = true;
  await page.keyboard.type("x");
  await expect(page.getByRole("status").filter({ hasText: "Not typed" })).toBeVisible();
});

test("a paste whose piece is refused sends none of the rest of it", async ({ page }) => {
  const typed: string[] = [];
  const session = await hostSession(page, "\u001b[8;10;60t" + lines(1, 3));
  await page.route("/api/sessions/Storm/input", route => {
    typed.push(route.request().postData() ?? "");
    return route.fulfill({ status: typed.length === 2 ? 503 : 204 });
  });
  await expect(session.rows).toContainText("line 3");
  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").click();

  await page.evaluate(text => {
    const event = new ClipboardEvent("paste", { clipboardData: new DataTransfer(), bubbles: true, cancelable: true });
    event.clipboardData!.setData("text/plain", text);
    document.querySelector(".xterm-helper-textarea")!.dispatchEvent(event);
  }, "x".repeat(200_000));
  await expect(page.getByRole("status").filter({ hasText: "Not typed" })).toBeVisible();
  await page.keyboard.type("after");

  await expect.poll(() => typed.slice(2).join("")).toBe("after");
});

test("what is typed while a refused paste is still going out goes with the paste's rest", async ({ page }) => {
  const typed: string[] = [];
  let answer: (() => void) | undefined;
  const session = await hostSession(page, "\u001b[8;10;60t" + lines(1, 3));
  await page.route("/api/sessions/Storm/input", async route => {
    typed.push(route.request().postData() ?? "");
    if (typed.length === 1) await new Promise<void>(resolve => { answer = resolve; });
    return route.fulfill({ status: typed.length === 1 ? 503 : 204 });
  });
  await expect(session.rows).toContainText("line 3");
  await page.getByRole("region", { name: "Storm session" }).locator(".xterm-screen").click();
  await page.evaluate(text => {
    const event = new ClipboardEvent("paste", { clipboardData: new DataTransfer(), bubbles: true, cancelable: true });
    event.clipboardData!.setData("text/plain", text);
    document.querySelector(".xterm-helper-textarea")!.dispatchEvent(event);
  }, "x".repeat(100_000));
  await expect.poll(() => answer).toBeDefined();
  await page.keyboard.type("y");
  answer!();
  await expect(page.getByRole("status").filter({ hasText: "Not typed" })).toBeVisible();

  await page.keyboard.type("z");
  await expect.poll(() => typed.slice(1).join("")).toBe("z");
});

type Asked = { path: string; header: string | null };

/// A fleet, a fleet view that does or does not supervise it, and a record of what was asked of it.
async function controlled(page: import("@playwright/test").Page, agents: object[], supervised = true, reply = (path: string) => ({ done: true, text: `did ${path}` })) {
  const asked: Asked[] = [];
  await page.route("/api/fleet", (route) => route.fulfill({ json: { state: "fresh", value: agents } }));
  await page.route("/api/control", (route) => route.fulfill({ json: { supervised } }));
  await page.route(/\/api\/sessions\//, (route) => route.fulfill({ json: { state: "absent" } }));
  await page.route(/\/api\/agents\//, (route) => {
    const path = new URL(route.request().url()).pathname;
    asked.push({ path, header: route.request().headers()["x-cerebro-input"] ?? null });
    return route.fulfill({ json: reply(path) });
  });
  await page.goto("/");
  // The page reads /api/control after it draws, and until then treats the fleet as read-only: a key
  // pressed before the pill turns is refused as unsupervised, a race this suite lost (cb-yq4c).
  await expect(page.getByText(supervised ? "Supervised" : "Read-only", { exact: true })).toBeVisible();
  return asked;
}

// Each row's offers are what the fleet view's s, f and k would carry out there, decided by
// cerebro-web from lifecycle.rs; the page only draws them.
const storm = { name: "Storm", role: "producer", state: "Working", bead: "cb-1", offers: ["finish", "kill"] };
const moira = { name: "Moira", role: "user-feedback", state: "Standby", offers: ["start", "finish", "disarm"] };

test("the action bar asks the supervising fleet view, and says what it answered", async ({ page }) => {
  const asked = await controlled(page, [storm], true, () => ({ done: true, text: "Storm will finish after this pass." }));

  await page.getByRole("toolbar", { name: "Storm actions" }).getByRole("button", { name: /Finish after this pass/ }).click();

  await expect(page.getByRole("status", { name: "Action result" })).toHaveText("Storm will finish after this pass.");
  expect(asked).toEqual([{ path: "/api/agents/Storm/finish", header: "1" }]);
});

test("a kill asks first, names the bead, and y confirms it", async ({ page }) => {
  const asked = await controlled(page, [storm]);
  await expect(page.getByRole("toolbar", { name: "Storm actions" })).toBeVisible();

  await page.keyboard.press("k");
  const dialog = page.getByRole("dialog");
  await expect(dialog).toContainText("Kill Storm?");
  await expect(dialog).toContainText("Its bead cb-1 stays claimed.");
  expect(asked).toEqual([]);
  await page.keyboard.press("y");

  await expect(dialog).toBeHidden();
  await expect.poll(() => asked.map(item => item.path)).toEqual(["/api/agents/Storm/kill"]);
});

test("a cancelled kill asks nothing of the fleet view", async ({ page }) => {
  const asked = await controlled(page, [storm]);
  await page.getByRole("toolbar", { name: "Storm actions" }).getByRole("button", { name: /Kill/ }).click();
  await expect(page.getByRole("dialog")).toBeVisible();

  await page.keyboard.press("Escape");

  await expect(page.getByRole("dialog")).toBeHidden();
  // A key that asks at once: a kill the cancel had sent would be on record before it.
  await page.keyboard.press("f");
  await expect.poll(() => asked.map(item => item.path)).toEqual(["/api/agents/Storm/finish"]);
});

test("keys typed into a session are the session's, not the page's", async ({ page }) => {
  const asked = await controlled(page, [storm]);
  const typed: string[] = [];
  await page.route("/api/sessions/Storm/input", async (route) => { typed.push(route.request().postData() ?? ""); await route.fulfill({ status: 204 }); });
  await page.route(/\/api\/sessions\/Storm(\?|$)/, (route) => route.fulfill({ json: { state: "live", log: "Storm.1-0-0.log", reset: true, data: "\u001b[8;5;40tready", offset: 21, more: false } }));
  await page.reload();
  const region = page.getByRole("region", { name: "Storm session" });
  await expect(region.locator(".xterm-rows")).toContainText("ready");

  await region.locator(".xterm-screen").click();
  await page.keyboard.press("f");

  await expect.poll(() => typed.join("")).toBe("f");
  expect(asked).toEqual([]);
});

test("⌘K finds any action on any agent", async ({ page }) => {
  const asked = await controlled(page, [storm, moira]);
  await expect(page.getByRole("toolbar", { name: "Storm actions" })).toBeVisible();

  await page.keyboard.press("Meta+k");
  const palette = page.getByRole("listbox", { name: "Actions" });
  await expect(palette.getByRole("option", { name: /Kill Storm/ })).toBeVisible();
  await page.getByRole("combobox", { name: "Find an action" }).fill("disarm");
  await expect(palette.getByRole("option")).toHaveText([/Disarm Moira/]);
  await page.keyboard.press("Enter");

  await expect(page.getByRole("dialog")).toContainText("Disarm Moira?");
  await page.getByRole("button", { name: /Disarm Moira/ }).click();
  await expect.poll(() => asked.map(item => item.path)).toEqual(["/api/agents/Moira/disarm"]);
  await expect(page.getByRole("heading", { level: 2, name: "Moira" })).toBeVisible();
});

test("a row shows exactly the offers the fleet view sent, in its order and with today's labels", async ({ page }) => {
  await controlled(page, [moira]);
  const toolbar = page.getByRole("toolbar", { name: "Moira actions" });
  await expect(toolbar.getByRole("button")).toHaveText([/^Start/, /^Finish after this pass/, /^Disarm/]);
});

test("a standby agent the fleet view already hosts is killed, not disarmed", async ({ page }) => {
  // cb-gyw0: in the seconds after s, the row still reads standby while the fleet view hosts its
  // session, and the fleet view's k kills it - which is what it sends as this row's offers.
  const asked = await controlled(page, [{ ...moira, offers: ["finish", "kill"] }]);
  const toolbar = page.getByRole("toolbar", { name: "Moira actions" });
  await expect(toolbar.getByRole("button")).toHaveText([/^Finish after this pass/, /^Kill/]);

  await page.keyboard.press("k");
  await expect(page.getByRole("dialog")).toContainText("Kill Moira?");
  await page.keyboard.press("y");

  await expect.poll(() => asked.map(item => item.path)).toEqual(["/api/agents/Moira/kill"]);
});

test("a starting row can finish after this pass beside stopping its start", async ({ page }) => {
  await controlled(page, [{ name: "Wolverine", role: "producer", state: "Starting", bead: "cb-2", offers: ["finish", "stop"] }]);
  const toolbar = page.getByRole("toolbar", { name: "Wolverine actions" });
  await expect(toolbar.getByRole("button")).toHaveText([/^Finish after this pass/, /^Stop starting/]);
});

test("a row the fleet view would do nothing to has no buttons, and the page works out none of its own", async ({ page }) => {
  // Running in another terminal: the view refuses every key there. A row with no verdict at all
  // gets nothing either, whatever its state reads.
  await controlled(page, [{ ...storm, offers: [] }, { name: "Rogue", role: "producer", state: "Dead" }]);
  await expect(page.getByRole("heading", { level: 2, name: "Storm" })).toBeVisible();
  await expect(page.getByRole("toolbar")).toHaveCount(0);
  await page.getByRole("button", { name: /Rogue/ }).click();
  await expect(page.getByRole("heading", { level: 2, name: "Rogue" })).toBeVisible();
  await expect(page.getByRole("toolbar")).toHaveCount(0);
});

test("the palette lists exactly the buttons each row shows", async ({ page }) => {
  await controlled(page, [storm, moira, { name: "Rogue", role: "producer", state: "Working", offers: [] }]);
  await expect(page.getByRole("toolbar", { name: "Storm actions" })).toBeVisible();

  await page.keyboard.press("Meta+k");
  await expect(page.getByRole("listbox", { name: "Actions" }).getByRole("option")).toHaveText([
    /Finish Storm after this pass/, /Kill Storm/, /Start Moira/, /Finish Moira after this pass/, /Disarm Moira/,
  ]);
});

test("with no fleet view supervising, nothing can be done and the page says why", async ({ page }) => {
  const asked = await controlled(page, [storm], false);
  const toolbar = page.getByRole("toolbar", { name: "Storm actions" });

  await expect(page.getByText("Read-only")).toBeVisible();
  await expect(toolbar.getByRole("button", { name: /Kill/ })).toBeDisabled();
  await page.keyboard.press("f");

  await expect(page.getByRole("status", { name: "Action result" })).toContainText("No fleet view is supervising");
  expect(asked).toEqual([]);
});

test("an agent that will finish after this pass says so and can be kept going", async ({ page }) => {
  const asked = await controlled(page, [{ ...storm, finishing: true, offers: ["resume", "kill"] }]);
  await expect(page.getByText("Storm will stop when this pass ends")).toBeVisible();
  await expect(page.getByRole("toolbar", { name: "Storm actions" }).getByRole("button", { name: /Keep going/ })).toBeVisible();

  await page.getByRole("button", { name: "Keep it running" }).click();

  await expect.poll(() => asked.map(item => item.path)).toEqual(["/api/agents/Storm/resume"]);
});

test("an agent that is not running can be started", async ({ page }) => {
  const asked = await controlled(page, [{ name: "Rogue", role: "producer", state: "Dead", offers: ["start"] }]);

  await page.getByRole("toolbar", { name: "Rogue actions" }).getByRole("button", { name: /Start/ }).click();

  await expect.poll(() => asked.map(item => item.path)).toEqual(["/api/agents/Rogue/start"]);
});

test("a supervision answer that could not be read is asked again", async ({ page }) => {
  // The page's clock, held still, so the retry's three seconds are advanced rather than waited out
  // (cb-forz).
  const start = new Date("2026-01-01T00:00:00Z");
  await page.clock.install({ time: start });
  await page.clock.pauseAt(start);
  let advanced = false;
  let askedControl = 0;
  await page.route("/api/fleet", (route) => route.fulfill({ json: { state: "fresh", value: [storm] } }));
  await page.route(/\/api\/sessions\//, (route) => route.fulfill({ json: { state: "absent" } }));
  await page.route("/api/control", (route) => {
    askedControl += 1;
    return route.fulfill({ json: advanced ? { supervised: true } : { supervised: false, error: "unreadable" } });
  });
  await page.goto("/");
  await expect(page.getByText("Read-only")).toBeVisible();
  // Every ask made at load answered unreadable and the page has set its retry: StrictMode asks
  // more than once, and an ask still to come would be answered readable without any retry.
  let seen = -1;
  await expect.poll(() => { const settled = askedControl > 0 && askedControl === seen; seen = askedControl; return settled; }, { intervals: [100] }).toBe(true);
  const askedAtLoad = askedControl;
  advanced = true;

  await page.clock.runFor(3000);

  await expect(page.getByText("Supervised")).toBeVisible();
  expect(askedControl).toBeGreaterThan(askedAtLoad);
});
