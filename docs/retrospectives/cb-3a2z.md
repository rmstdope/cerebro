# cb-3a2z — new service tests that spawn processes made two others flaky on macOS

## What happened
The new `/api/time` cases in `web-console/tests/service.rs` run `git init` and `scripts/fleet-history`.
With them, `without_a_live_fleet_view_nobody_is_on_standby` failed in 29 of 150 runs of the suite
(0 of 150 with them skipped): a "dead" view's socket, made by binding a `UnixListener` and dropping
it, still answered. The full gate had passed once at that head, so the first sight of it was a later
`cargo test`, and a `cargo … | grep && git commit` chain committed and pushed past that failure.

## Why
A child spawned by a concurrent test can inherit the listener's descriptor: on macOS close-on-exec
is set after the socket is made, not with it. The listener then lives as long as that child.
(Inferred from the with/without counts and the fix holding for 200 runs; the descriptor itself was
not observed.)

## Cost
About ten minutes, and one pushed commit with a red test behind it. Separately, four earlier gate
runs at load averages of 40-90 were red, three of them on different timing suites (fleet-keys,
fleet-retry, fleet-role-triggers, ux-brief, smoke-port) — about forty minutes of waiting.

## Prevent by
- A "nothing answers" socket fixture is a `UnixDatagram` bound and dropped, never a dropped
  listener: done here for both cases in `service.rs`.
- Never gate a commit on a pipeline ending in `grep`; test the command's own status.

## Seen before
`.cerebro/traps.md`, *A port a probe just released is not a port you can bind*, is the same family:
a socket assumed gone that another process can hold.
