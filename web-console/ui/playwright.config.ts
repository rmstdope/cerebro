import { resolve } from "node:path";
import { defineConfig } from "@playwright/test";

// The ports come from CEREBRO_PORT_BASE, which `scripts/smoke-port' sets to a block it has
// reserved for exactly this run (tests/web-console-ui runs the suite under it): the service on the
// base, Vite on the next port. Unset, they are the ports `pnpm test:e2e' has always used, and a
// server already listening there is reused (a dev server started by hand). A reserved block is
// never reused: whatever answers on it is not this checkout's.
const base = Number(process.env.CEREBRO_PORT_BASE) || 0;
const servicePort = base ? base : 7171;
const vitePort = base ? base + 1 : 5199;
const repoRoot = resolve(import.meta.dirname, "../..");

export default defineConfig({
  testDir: "./tests",
  // Specs in the same file may be scheduled across workers (cb-uri6): they share nothing but the one
  // cerebro-web/Vite pair below. Each runs in its own browser context, and what it sends the
  // service unmocked is a read; every write (priority, session input, agent actions) is answered
  // by its own page.route and never reaches the service. Workers stay at Playwright's default, half
  // the logical cores (2 on a 4-vCPU CI runner), so it is not oversubscribed beside the two servers.
  fullyParallel: true,
  use: {
    baseURL: `http://127.0.0.1:${vitePort}`,
  },
  webServer: [
    {
      command: "cargo run -p cerebro-web --locked",
      cwd: "../..",
      // The four roots scripts/cerebro-web would export; the binary refuses to start without them.
      // The page is Vite's here, so the service's own page directory is never read.
      env: {
        CEREBRO_WEB_ADDRESS: `127.0.0.1:${servicePort}`,
        CEREBRO_CONSUMER_ROOT: repoRoot,
        CEREBRO_CONSUMER_SHARED_ROOT: repoRoot,
        CEREBRO_CONSUMER_MOUNT: ".cerebro/cerebro",
        CEREBRO_SCRIPTS: `${repoRoot}/scripts`,
      },
      url: `http://127.0.0.1:${servicePort}/api/fleet`,
      reuseExistingServer: !process.env.CI && !base,
      // A cold `cargo run' compiles the workspace; tests/web-console-ui builds it first, but a
      // by-hand run may not have.
      timeout: 180_000,
    },
    {
      command: `pnpm exec vite --host 127.0.0.1 --port ${vitePort} --strictPort`,
      env: { CEREBRO_WEB_PORT: String(servicePort) },
      url: `http://127.0.0.1:${vitePort}`,
      reuseExistingServer: !process.env.CI && !base,
    },
  ],
});
