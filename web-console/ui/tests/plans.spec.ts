import { type Page, type Route, expect, test } from "@playwright/test";

// The epic plan review (cb-zeih.8). Every /api/plans call is answered here, so nothing reaches the
// service but the page's own reads of the fleet and the board.

type Child = { id: string; title: string; note: string; critical: boolean };
type Plan = { id: string; title: string; hash: string; waiting: boolean; children: Child[]; approach: string; risks: string; guides: string };

const meadow = (): Plan => ({
  id: "cb-m", title: "Meadow paths", hash: "aa11", waiting: true,
  children: [
    { id: "cb-m.1", title: "Lay paths", note: "first, before the rain", critical: false },
    { id: "cb-m.2", title: "Add signs", note: "", critical: false },
    { id: "cb-m.3", title: "Open gate", note: "", critical: false },
  ],
  approach: "Build paths before adding signs.", risks: "Wet ground may delay the first path.", guides: "Field guide",
});

type Board = { plans: Map<string, Plan>; posts: { path: string; body: Record<string, unknown>; input: string | null }[]; fail: Set<string>; delay?: Promise<void> };

async function board(page: Page, ...plans: Plan[]): Promise<Board> {
  const state: Board = { plans: new Map(plans.map(plan => [plan.id, plan])), posts: [], fail: new Set() };
  await page.route("/api/plans", async route => {
    if (state.fail.has("list")) return route.fulfill({ status: 502, json: { error: "bd failed" } });
    return route.fulfill({ json: [...state.plans.values()].filter(plan => plan.waiting).map(plan => ({ id: plan.id, title: plan.title, children: plan.children.length, since: new Date().toISOString() })) });
  });
  await page.route(/\/api\/plans\/[^/]+$/, async route => {
    if (state.delay) await state.delay;
    const plan = state.plans.get(decodeURIComponent(new URL(route.request().url()).pathname.split("/").pop()!));
    if (state.fail.has("plan") || !plan) return route.fulfill({ status: 502, json: { error: "bd failed" } });
    return route.fulfill({ json: plan });
  });
  await page.route(/\/api\/plans\/[^/]+\/(critical|approve|send-back)$/, async (route: Route) => {
    const path = new URL(route.request().url()).pathname;
    const [, , , id, action] = path.split("/");
    const body = route.request().postDataJSON() as Record<string, unknown>;
    state.posts.push({ path, body, input: await route.request().headerValue("x-cerebro-input") });
    const plan = state.plans.get(id)!;
    if (state.fail.has(action)) return route.fulfill({ status: 502, json: { done: false, text: "bd failed" } });
    if (body.hash !== plan.hash) return route.fulfill({ status: 409, json: { done: false, text: "changed" } });
    if (action === "critical") for (const child of plan.children) child.critical = (body.critical as string[]).includes(child.id);
    else plan.waiting = false;
    return route.fulfill({ json: { done: true, text: "ok" } });
  });
  return state;
}

const openList = async (page: Page) => {
  await page.goto("/");
  await page.getByRole("button", { name: "work", exact: true }).click();
  await page.getByRole("button", { name: /^Plans to review/ }).click();
  await expect(page.getByRole("heading", { name: "Plans to review" })).toBeVisible();
};
const openPlan = async (page: Page, title = "Meadow paths") => {
  await openList(page);
  await page.getByRole("button", { name: `Review plan: ${title}` }).click();
  await expect(page.getByRole("heading", { level: 2, name: title })).toBeVisible();
};
const approveButton = (page: Page) => page.getByRole("button", { name: "Approve plan", exact: true }).last();

test("the waiting plans are listed from Work, with the plan's children, age and status", async ({ page }) => {
  const north = { ...meadow(), id: "cb-n", title: "North gate", children: [meadow().children[0]] };
  await board(page, meadow(), north);
  await openList(page);
  await expect(page.getByRole("button", { name: "Plans to review (2)" })).toBeVisible();
  await expect(page.getByText("Epic plans waiting for the team's decision", { exact: true })).toBeVisible();
  await expect(page.getByText("3 children · sent today")).toBeVisible();
  await expect(page.getByText("1 child · sent today")).toBeVisible();
  await expect(page.getByText("Needs review")).toHaveCount(2);
});

test("an empty list says so, and an unreadable one is never shown as empty", async ({ page }) => {
  const state = await board(page);
  state.fail.add("list");
  await openList(page);
  await expect(page.getByRole("alert")).toContainText("We couldn't load plans to review.");
  await expect(page.getByText("No plans to review")).toHaveCount(0);
  state.fail.delete("list");
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByText("No plans to review")).toBeVisible();
  await expect(page.getByText("Epic plans waiting for the team's decision will appear here.")).toBeVisible();
});

test("a plan reads children first, then approach, risks and guides; Back to fleet and browser back return to the row", async ({ page }) => {
  await board(page, meadow());
  await openPlan(page);
  const headings = await page.getByRole("heading", { level: 3 }).allTextContents();
  expect(headings).toEqual(["Children and order", "Approach", "Shared risks", "Guides changing"]);
  await expect(page.getByText("1 · Lay paths")).toBeVisible();
  await expect(page.getByText("first, before the rain")).toBeVisible();
  await expect(page.getByRole("checkbox", { name: "Critical: Add signs" })).not.toBeChecked();

  await page.getByRole("button", { name: "Back to fleet" }).first().click();
  await expect(page.getByRole("button", { name: "Review plan: Meadow paths" })).toBeFocused();

  await page.getByRole("button", { name: "Review plan: Meadow paths" }).click();
  await expect(page.getByRole("heading", { level: 2, name: "Meadow paths" })).toBeVisible();
  await page.goBack();
  await expect(page.getByRole("button", { name: "Review plan: Meadow paths" })).toBeFocused();
});

test("critical choices are saved before approval, and stay saved when the plan is reopened", async ({ page }) => {
  const state = await board(page, meadow());
  await openPlan(page);
  await expect(approveButton(page)).toBeEnabled();
  await page.getByRole("checkbox", { name: "Critical: Add signs" }).check();
  await expect(page.getByText("Unsaved critical choices")).toBeVisible();
  await expect(page.getByText("Save your critical choices before approving.")).toBeVisible();
  await expect(approveButton(page)).toBeDisabled();

  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(page.getByText("Critical choices saved")).toBeVisible();
  expect(state.posts).toEqual([{ path: "/api/plans/cb-m/critical", body: { hash: "aa11", critical: ["cb-m.2"] }, input: "1" }]);
  await expect(approveButton(page)).toBeEnabled();

  await page.reload();
  await expect(page.getByRole("checkbox", { name: "Critical: Add signs" })).toBeChecked();
});

test("a failed save keeps the choices on the page and offers to try again", async ({ page }) => {
  const state = await board(page, meadow());
  await openPlan(page);
  state.fail.add("critical");
  await page.getByRole("checkbox", { name: "Critical: Lay paths" }).check();
  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(page.getByRole("alert")).toContainText("We couldn't save your critical choices. Your choices are still here.");
  await expect(page.getByRole("checkbox", { name: "Critical: Lay paths" })).toBeChecked();
  state.fail.delete("critical");
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByText("Critical choices saved")).toBeVisible();
});

test("approval is confirmed first, then the team is back on the list with the plan gone", async ({ page }) => {
  const state = await board(page, meadow(), { ...meadow(), id: "cb-n", title: "North gate" });
  await openPlan(page);
  await approveButton(page).click();
  const dialog = page.getByRole("dialog", { name: "Approve this plan?" });
  await expect(dialog).toContainText("The 3 children and your critical choices will be recorded.");
  await expect(dialog.getByRole("button", { name: "Keep reviewing" })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(approveButton(page)).toBeFocused();
  expect(state.posts).toEqual([]);

  await page.keyboard.press("Enter");
  await dialog.getByRole("button", { name: "Approve plan" }).click();
  await expect(page.getByRole("status")).toContainText("Plan approved: Meadow paths");
  await expect(page.getByRole("heading", { name: "Plans to review" })).toBeFocused();
  await expect(page.getByRole("button", { name: "Review plan: Meadow paths" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Review plan: North gate" })).toBeVisible();
  expect(state.posts.map(post => [post.path, post.body])).toEqual([["/api/plans/cb-m/approve", { hash: "aa11" }]]);
});

test("an approval that cannot be confirmed shows no success", async ({ page }) => {
  const state = await board(page, meadow());
  await openPlan(page);
  state.fail.add("approve");
  await approveButton(page).click();
  await page.getByRole("dialog").getByRole("button", { name: "Approve plan" }).click();
  await expect(page.getByRole("alert")).toContainText("We couldn't confirm approval. Check Plans to review before trying again.");
  await expect(page.getByText(/Plan approved/)).toHaveCount(0);
  await expect(page.getByRole("heading", { level: 2, name: "Meadow paths" })).toBeVisible();
});

test("a plan that changes while open blocks approval until it is reloaded", async ({ page }) => {
  await page.clock.install();
  const state = await board(page, meadow());
  await openPlan(page);
  await page.getByRole("checkbox", { name: "Critical: Open gate" }).check();
  const latest = meadow();
  latest.hash = "bb22";
  latest.children[0].title = "Lay gravel paths";
  state.plans.set("cb-m", latest);
  await page.clock.runFor(16_000);
  await expect(page.getByRole("alert")).toContainText("This plan changed while you were reviewing it.");
  await expect(page.getByRole("alert")).toContainText("Reload to see the latest plan before approving.");
  await expect(approveButton(page)).toBeDisabled();
  await expect(page.getByText("1 · Lay paths")).toBeVisible();

  await page.getByRole("button", { name: "Reload plan" }).click();
  await expect(page.getByText("1 · Lay gravel paths")).toBeVisible();
  await expect(page.getByRole("checkbox", { name: "Critical: Open gate" })).toBeChecked();
  await page.getByRole("button", { name: "Save changes" }).click();
  await expect(approveButton(page)).toBeEnabled();
  expect(state.posts.at(-1)?.body).toEqual({ hash: "bb22", critical: ["cb-m.3"] });
});

test("a plan is sent back only with a note, and a failed send keeps it", async ({ page }) => {
  const state = await board(page, meadow());
  await openPlan(page);
  await page.getByRole("button", { name: "Request changes" }).click();
  const note = page.getByRole("textbox", { name: "What should change before this plan is ready?" });
  await expect(note).toBeFocused();
  await expect(note).toHaveAttribute("placeholder", "Describe what needs to change");
  await page.getByRole("button", { name: "Send back for changes" }).click();
  await expect(page.getByText("Add a note to send this plan back.")).toBeVisible();
  expect(state.posts).toEqual([]);

  state.fail.add("send-back");
  await note.fill("Please include a safer route around the wet ground.");
  await page.getByRole("button", { name: "Send back for changes" }).click();
  await expect(page.getByRole("alert")).toContainText("We couldn't send this plan back. Your note is still here.");
  await expect(note).toHaveValue("Please include a safer route around the wet ground.");

  state.fail.delete("send-back");
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByText("No plans to review")).toBeVisible();
  expect(state.posts.at(-1)).toMatchObject({ path: "/api/plans/cb-m/send-back", body: { hash: "aa11", note: "Please include a safer route around the wet ground." } });
});

test("leaving with unsaved choices asks first, by button, tab or browser back", async ({ page }) => {
  await board(page, meadow());
  await openPlan(page);
  await page.getByRole("checkbox", { name: "Critical: Add signs" }).check();

  const back = page.getByRole("button", { name: "Back to fleet" }).first();
  await back.click();
  const dialog = page.getByRole("dialog", { name: "Leave without saving?" });
  await expect(dialog).toContainText("Your critical choices will be lost.");
  await expect(dialog.getByRole("button", { name: "Keep reviewing" })).toBeFocused();
  await page.keyboard.press("Enter");
  await expect(dialog).toBeHidden();
  await expect(back).toBeFocused();
  await expect(page.getByRole("checkbox", { name: "Critical: Add signs" })).toBeChecked();

  await page.goBack();
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "Keep reviewing" }).click();
  await expect(page.getByRole("heading", { level: 2, name: "Meadow paths" })).toBeVisible();

  await page.getByRole("button", { name: "fleet", exact: true }).click();
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "Discard changes and leave" }).click();
  await expect(page.getByRole("heading", { level: 2, name: "Meadow paths" })).toHaveCount(0);

  await page.getByRole("button", { name: "work", exact: true }).click();
  await page.getByRole("button", { name: /^Plans to review/ }).click();
  await page.getByRole("button", { name: "Review plan: Meadow paths" }).click();
  await expect(page.getByRole("checkbox", { name: "Critical: Add signs" })).not.toBeChecked();
});

test("loading, unreadable, childless and sparse plans each say what they are", async ({ page }) => {
  const sparse = { ...meadow(), id: "cb-s", title: "Sparse", children: [], risks: "", guides: "" };
  const state = await board(page, sparse);
  let release = () => {};
  state.delay = new Promise(resolve => { release = resolve; });
  await openList(page);
  await page.getByRole("button", { name: "Review plan: Sparse" }).click();
  await expect(page.getByText("Loading plan…")).toBeVisible();
  await expect(page.getByRole("button", { name: "Save changes" })).toBeDisabled();
  await expect(approveButton(page)).toBeDisabled();
  release();

  await expect(page.getByText("No children are listed in this plan yet.")).toBeVisible();
  await expect(page.getByText("No shared risks noted.")).toBeVisible();
  await expect(page.getByText("No guides to update.")).toBeVisible();
  await expect(approveButton(page)).toBeDisabled();
  await expect(page.getByRole("button", { name: "Request changes" })).toBeVisible();

  state.fail.add("plan");
  await page.reload();
  await expect(page.getByRole("alert")).toContainText("We couldn't load this plan.");
  state.fail.delete("plan");
  await page.getByRole("button", { name: "Try again" }).click();
  await expect(page.getByText("No children are listed in this plan yet.")).toBeVisible();
});

test("on a narrow screen a long plan is one column that scrolls, never sideways", async ({ page }) => {
  await page.setViewportSize({ width: 375, height: 700 });
  const long = meadow();
  long.children = Array.from({ length: 20 }, (_, i) => ({ id: `cb-m.${i + 1}`, title: `Step ${i + 1} with a rather long title that wraps`, note: "", critical: false }));
  long.approach = "word ".repeat(400);
  await board(page, long);
  await openPlan(page);
  // The page's own region; the console's header above it is not this page's.
  const overflow = await page.locator("main").evaluate(main => main.scrollWidth - main.clientWidth);
  expect(overflow).toBeLessThanOrEqual(0);
  const sections = await page.locator("main section").evaluateAll(all => all.map(section => section.getBoundingClientRect().right));
  for (const right of sections) expect(right).toBeLessThanOrEqual(375);
  await approveButton(page).scrollIntoViewIfNeeded();
  await expect(approveButton(page)).toBeInViewport();
});
