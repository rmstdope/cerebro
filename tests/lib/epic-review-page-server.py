"""Drives scripts/epic-review-page against stubbed epic-evidence and epic-review (cb-zeih.9)."""

import json
import os
import pathlib
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

root = pathlib.Path(sys.argv[1])
stubs = pathlib.Path(sys.argv[2])
stubs.mkdir(parents=True)
scripts = root / ".cerebro/cerebro/scripts"
script = scripts / "epic-review-page"

(scripts / "epic-evidence").write_text("""#!/usr/bin/env bash
printf '%s\\n' "$*" >> "$EPIC_STUBS/evidence.argv"
case "${2:-}" in --version) cat "$EPIC_STUBS/version" ;; --count) echo 3 ;; *) cat "$EPIC_STUBS/review.json" ;; esac
exit "$(cat "$EPIC_STUBS/evidence.exit" 2>/dev/null || echo 0)"
""")
(scripts / "epic-review").write_text("""#!/usr/bin/env bash
for a in "$@"; do printf '%s\\n' "$a"; done > "$EPIC_STUBS/review.argv"
[ "$1" = send-back ] && cat "$3" > "$EPIC_STUBS/finding"
if [ -e "$EPIC_STUBS/hang" ]; then
  sleep 60 &
  echo $! > "$EPIC_STUBS/grandchild"
  wait
fi
cat "$EPIC_STUBS/reopened" 2>/dev/null
echo pushed
exit "$(cat "$EPIC_STUBS/review.exit" 2>/dev/null || echo 0)"
""")
for name in ("epic-evidence", "epic-review"):
    (scripts / name).chmod(0o755)

version = "a" * 64
(stubs / "version").write_text(version + "\n")
rollup = {"version": version, "epic": {"id": "ep-1", "title": "Epic", "outcome": "Done"}, "pieces": [],
          "components": [], "shared": []}
(stubs / "review.json").write_text(json.dumps(rollup))

for bad in (["../x"], ["-x"], []):
    assert subprocess.run(["python3", str(script), *bad], capture_output=True).returncode != 0, bad

env = dict(os.environ, EPIC_STUBS=str(stubs), CEREBRO_EPIC_REVIEW_PAGE_CHILD_SECONDS="3")
process = subprocess.Popen(["python3", "-u", str(script), "ep-1"], stdout=subprocess.PIPE,
                           stderr=subprocess.PIPE, text=True, env=env)
try:
    url = process.stdout.readline().strip()
    parsed = urllib.parse.urlsplit(url)
    assert url.startswith("http://127.0.0.1:") and parsed.path == "/", (url, process.poll())
    token = urllib.parse.parse_qs(parsed.query)["token"][0]
    assert len(token) >= 32, token
    base = f"{parsed.scheme}://{parsed.netloc}"

    def call(path, body=None, headers=None, raw=None, method=None):
        data = raw if raw is not None else (None if body is None else json.dumps(body).encode())
        sent = {"X-Review-Token": token}
        if data is not None:
            sent["Content-Type"] = "application/json"
        sent.update(headers or {})
        sent = {k: v for k, v in sent.items() if v is not None}
        request = urllib.request.Request(base + path, data=data, headers=sent, method=method)
        try:
            with urllib.request.urlopen(request, timeout=10) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    # The page itself: only with the token in its query, and only on its own Host.
    status, page = call("/?token=" + token, headers={"X-Review-Token": None})
    assert status == 200 and b"EPIC REVIEW" in page, status
    assert call("/", headers={"X-Review-Token": None})[0] == 403
    assert call("/?token=wrong", headers={"X-Review-Token": None})[0] == 403
    assert call("/?token=" + token, headers={"Host": "example.org", "X-Review-Token": None})[0] == 403
    assert call("/closed?token=" + token, headers={"X-Review-Token": None})[0] == 200
    assert call("/closed", headers={"X-Review-Token": None})[0] == 403

    # Reads: the token header, nothing else.
    assert call("/review", headers={"X-Review-Token": None})[0] == 403
    assert call("/review", headers={"X-Review-Token": "x" * len(token)})[0] == 403
    status, body = call("/review")
    assert status == 200 and json.loads(body) == rollup, (status, body)
    status, body = call("/version")
    assert status == 200 and json.loads(body) == {"version": version}, (status, body)
    status, body = call("/count")
    assert status == 200 and json.loads(body) == {"count": 3}, (status, body)
    assert (stubs / "evidence.argv").read_text().splitlines() == ["ep-1", "ep-1 --version", "ep-1 --count"]
    (stubs / "evidence.exit").write_text("1")
    assert call("/review")[0] == 500
    assert call("/version")[0] == 500
    assert call("/count")[0] == 500
    (stubs / "evidence.exit").unlink()
    assert call("/nothing")[0] == 404

    # Approve: epic-review's argv, and its status back.
    status, body = call("/approve", {"version": version})
    assert status == 200 and json.loads(body)["ok"] is True, (status, body)
    assert (stubs / "review.argv").read_text().splitlines() == ["approve", "ep-1", version]
    for code, http in ((4, 409), (5, 409), (1, 500)):
        (stubs / "review.exit").write_text(str(code))
        status, body = call("/approve", {"version": version})
        assert status == http and json.loads(body) == {"ok": False, "status": code}, (code, status, body)
    (stubs / "review.exit").unlink()

    # Send back: the pieces as arguments, the finding through a file.
    (stubs / "review.argv").unlink()
    finding = "The two halves disagree.\n$(touch /tmp/never) `x`"
    status, body = call("/send-back", {"pieces": ["ep-1.2", "ep-1.1"], "finding": finding})
    assert status == 200 and json.loads(body)["ok"] is True, (status, body)
    argv = (stubs / "review.argv").read_text().splitlines()
    assert argv[:2] == ["send-back", "ep-1"] and argv[3:] == ["ep-1.2", "ep-1.1"], argv
    assert (stubs / "finding").read_text() == finding
    assert not pathlib.Path(argv[2]).exists(), "the finding's file outlived the call"
    (stubs / "review.exit").write_text("2")
    assert call("/send-back", {"pieces": ["ep-1.1"], "finding": "x"})[0] == 400
    (stubs / "review.exit").unlink()

    # A send-back that failed after reopening some pieces names them, so the page can say so.
    (stubs / "review.exit").write_text("6")
    (stubs / "reopened").write_text("reopened ep-1.2\n")
    status, body = call("/send-back", {"pieces": ["ep-1.2", "ep-1.1"], "finding": "x"})
    assert status == 500 and json.loads(body) == {"ok": False, "status": 6, "reopened": ["ep-1.2"]}, (status, body)
    (stubs / "review.exit").unlink()
    (stubs / "reopened").unlink()

    # A decision that outlives its bound is killed with everything it started, and answered as unknown.
    (stubs / "hang").write_text("")
    started = time.monotonic()
    status, body = call("/approve", {"version": version})
    assert status == 504 and json.loads(body) == {"ok": False, "status": "timeout"}, (status, body)
    assert time.monotonic() - started < 9, "the bound did not hold"
    grandchild = int((stubs / "grandchild").read_text())
    deadline = time.monotonic() + 5
    while time.monotonic() < deadline:
        try:
            os.kill(grandchild, 0)
        except ProcessLookupError:
            break
        time.sleep(0.1)
    else:
        raise AssertionError("the decision's own child outlived its bound")
    (stubs / "hang").unlink()

    # Nothing reaches epic-review that is not a well-formed request from the page.
    (stubs / "review.argv").unlink()
    refused = [
        ("/approve", None, {"X-Review-Token": None}, json.dumps({"version": version}).encode()),
        ("/approve", None, {"Content-Type": "text/plain"}, json.dumps({"version": version}).encode()),
        ("/approve", None, {"Origin": "http://evil.example"}, json.dumps({"version": version}).encode()),
        ("/approve", None, None, b"not json"),
        ("/approve", {"version": "short"}, None, None),
        ("/approve", {"version": version, "more": 1}, None, None),
        ("/send-back", {"pieces": [], "finding": "x"}, None, None),
        ("/send-back", {"pieces": ["-rf"], "finding": "x"}, None, None),
        ("/send-back", {"pieces": ["ep-1.1"], "finding": "  \n"}, None, None),
        ("/send-back", {"pieces": ["ep-1.1"], "finding": "x" * 20001}, None, None),
        ("/send-back", {"pieces": "ep-1.1", "finding": "x"}, None, None),
        ("/send-back", None, None, b"{" + b" " * 70000 + b"}"),
        ("/review", {"x": 1}, None, None),
    ]
    for path, body, headers, raw in refused:
        status, _ = call(path, body, headers, raw)
        assert status in (400, 403, 404, 405, 413, 415), (path, body, headers, status)
    assert not (stubs / "review.argv").exists(), "a refused request reached epic-review"
    status, _ = call("/approve", {"version": version}, {"Origin": base})
    assert status == 200, status
finally:
    process.terminate()
    process.wait(timeout=5)
