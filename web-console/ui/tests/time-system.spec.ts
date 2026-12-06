import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { mkdirSync, mkdtempSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { type AddressInfo, createServer } from "node:net";
import { tmpdir } from "node:os";
import path from "node:path";
import { expect, test } from "@playwright/test";

// SES-6 over the whole path (cb-ps3l): a throwaway consumer's own transition log, read by
// scripts/fleet-history through a real cerebro-web, drawn by the Time tab. time.spec.ts answers
// /api/time itself; here that one read is forwarded to the fixture's service.

const repo = path.resolve(import.meta.dirname, "../../..");
let consumer = "";
let service: ChildProcess | undefined;
let base = "";

/// A line of the transition log: AGENT went to TO, HOURS ago.
const transition = (hours: number, agent: string, to: string, phase: string | null) =>
  JSON.stringify({ ts: ago(hours), agent, from: "working", to, phase, bead: null, changed: true });
const started = (hours: number, agent: string, role: string) => JSON.stringify({ event: "start", ts: ago(hours), agent, role });
const ago = (hours: number) => new Date(Date.now() - hours * 3_600_000).toISOString().replace(/\.\d+Z$/, "Z");

function fixtureConsumer() {
  const root = realpathSync(mkdtempSync(path.join(tmpdir(), "cerebro-time-")));
  const scripts = path.join(root, ".cerebro/cerebro/scripts");
  const state = path.join(root, ".cerebro/state");
  mkdirSync(scripts, { recursive: true });
  mkdirSync(state);
  for (const script of ["fleet-history", "consumer-root", "root-hints.sh"]) symlinkSync(path.join(repo, "scripts", script), path.join(scripts, script));
  execFileSync("git", ["init", "-q"], { cwd: root });
  // Storm worked 2 h and then asked for 1 h; Psylocke did nothing but ask, for 3 h.
  writeFileSync(path.join(state, "transitions.jsonl"), [
    transition(8, "Storm", "working", "build"),
    transition(6, "Storm", "asking", "build"),
    transition(5, "Storm", "waiting", null),
    transition(4, "Psylocke", "asking", "verify"),
    transition(1, "Psylocke", "waiting", null),
  ].join("\n") + "\n");
  writeFileSync(path.join(state, "decisions.jsonl"), [started(9, "Storm", "producer"), started(5, "Psylocke", "verifier")].join("\n") + "\n");
  return root;
}

/// The cerebro-web executable, built here and run directly: never as cargo's child.
function serviceBinary() {
  const out = execFileSync("cargo", ["build", "-p", "cerebro-web", "--locked", "--message-format=json-render-diagnostics"],
    { cwd: repo, encoding: "utf8", maxBuffer: 64 * 1024 * 1024, stdio: ["ignore", "pipe", "pipe"], timeout: 170_000 });
  const built = out.split("\n").filter(Boolean).map(line => JSON.parse(line))
    .find(message => message.reason === "compiler-artifact" && message.target.name === "cerebro-web" && message.executable);
  return built.executable as string;
}

const freePort = () => new Promise<number>((resolve, reject) => {
  const probe = createServer().once("error", reject).listen(0, "127.0.0.1", () => {
    const { port } = probe.address() as AddressInfo;
    probe.close(() => resolve(port));
  });
});

/// The service over ROOT. A probed port is not a reserved one, so a start that lost it to somebody
/// else is tried again on another; any other exit is the failure.
async function serve(binary: string, root: string) {
  for (let attempt = 0; attempt < 10; attempt++) {
    const port = await freePort();
    let errors = "";
    const child = spawn(binary, [], {
      cwd: root, stdio: ["ignore", "ignore", "pipe"],
      env: { ...process.env, CEREBRO_CONSUMER_ROOT: root, CEREBRO_CONSUMER_SHARED_ROOT: root,
             CEREBRO_CONSUMER_MOUNT: ".cerebro/cerebro", CEREBRO_SCRIPTS: path.join(root, ".cerebro/cerebro/scripts"),
             CEREBRO_WEB_ADDRESS: `127.0.0.1:${port}`, CLAUDE_CONFIG_DIR: path.join(root, "claude") },
    });
    service = child;
    child.stderr!.on("data", chunk => { errors += chunk; });
    // `close`, not the exit code, says all of stderr has arrived.
    const closed = new Promise(resolve => child.once("close", resolve));
    const url = `http://127.0.0.1:${port}`;
    for (let poll = 0; poll < 100 && child.exitCode === null; poll++) {
      if (await fetch(`${url}/api/control`, { signal: AbortSignal.timeout(1000) }).then(answer => answer.ok, () => false)) {
        if (child.exitCode === null) return url;
      }
      await new Promise(resolve => setTimeout(resolve, 100));
    }
    child.kill("SIGKILL");
    await closed;
    if (!/address already in use/i.test(errors)) throw new Error(`cerebro-web did not start: ${errors}`);
  }
  throw new Error("cerebro-web found no port it could bind in 10 attempts");
}

test.beforeAll(async () => {
  test.setTimeout(180_000); // A cold build; tests/web-console-ui has already built it.
  consumer = fixtureConsumer();
  base = await serve(serviceBinary(), consumer);
});

test.afterAll(() => {
  service?.kill("SIGKILL");
  if (consumer) rmSync(consumer, { recursive: true, force: true });
});

test("shows a fixture consumer's time without asking until Waiting on you is ticked", async ({ page }) => {
  await page.route(/\/api\/time(\?|$)/, async route => {
    const { pathname, search } = new URL(route.request().url());
    await route.fulfill({ response: await route.fetch({ url: base + pathname + search }) });
  });
  await page.goto("/");
  await page.getByRole("navigation", { name: "Console sections" }).getByRole("button", { name: "time" }).click();
  const box = page.getByRole("checkbox", { name: "Waiting on you" });
  const map = page.getByRole("group", { name: "Time map" });

  await expect(box).not.toBeChecked();
  await expect(page.getByText("2 h working", { exact: true })).toBeVisible();
  await expect(map.getByRole("button", { name: "producer, 2 h" })).toBeVisible();
  await expect(map.getByRole("button", { name: /^verifier,/ })).toHaveCount(0);

  await box.check();

  await expect(page.getByText("6 h in all · 4 h of it waiting on you (grey)")).toBeVisible();
  await expect(map.getByRole("button", { name: "producer, 3 h" })).toBeVisible();
  await expect(map.getByRole("button", { name: "verifier, 3 h" })).toBeVisible();
});
