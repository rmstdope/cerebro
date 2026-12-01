"""evidence-page --at <commit> [--since <commit>] and evidence-version --at (cb-zeih.6).

The fleet view serves the evidence of the head the navigator decides on, not whatever the shared
checkout holds, and for a hand-over after an approval what changed since the approved head.
"""

import json
import pathlib
import subprocess
import sys
import urllib.error
import urllib.request

root = pathlib.Path(sys.argv[1])
scripts = root / ".cerebro/cerebro/scripts"
page = scripts / "evidence-page"
version = scripts / "evidence-version"
git = ["git", "-C", str(root), "-c", "user.name=test", "-c", "user.email=test@example.com"]
evidence = root / ".cerebro/evidence"


def commit(message, files):
    for name, text in files.items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)
        subprocess.run([*git, "add", name], check=True)
    subprocess.run([*git, "commit", "-q", "-m", message], check=True)
    return subprocess.run([*git, "rev-parse", "HEAD"], capture_output=True, text=True, check=True).stdout.strip()


def version_of(*extra):
    return subprocess.run([str(version), "cb-test", *extra], capture_output=True, text=True, check=True).stdout.split()


def serve(*extra):
    process = subprocess.Popen(["python3", "-u", str(page), "cb-test", *extra],
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True)
    url = process.stdout.readline().strip()
    assert url.startswith("http://127.0.0.1:"), (url, process.poll(), process.stderr.read())
    return process, url


def get(url, path):
    try:
        with urllib.request.urlopen(url + path, timeout=5) as response:
            return response.status, response.read()
    except urllib.error.HTTPError as error:
        return error.code, error.read()


commit("code one", {"app.txt": "one\n", "lib.txt": "same\n"})
approved = commit("evidence one", {".cerebro/evidence/cb-test.json": '{"title":"one"}',
                                   ".cerebro/evidence/cb-test/gate.log": "exit 0\n"})
at_approved = version_of()
commit("code two", {"app.txt": "two\nmore\n", "docs/retrospectives/cb-test.md": "notes\n"})
head = commit("evidence two", {".cerebro/evidence/cb-test.json": '{"title":"two"}',
                               ".cerebro/evidence/cb-test/gate.log": "exit 1\n"})
(evidence / "cb-test.json").write_text('{"title":"uncommitted"}')

assert version_of("--at", approved) == at_approved, (version_of("--at", approved), at_approved)
assert version_of("--at", head) != at_approved

for bad in (["--at", "nonesuch"], ["--at", "--help"], ["--since", approved]):
    run = subprocess.run(["python3", str(page), "cb-test", *bad], capture_output=True, text=True, timeout=10)
    assert run.returncode != 0, (bad, run.stdout)
assert subprocess.run([str(version), "cb-test", "--at", "nonesuch"], capture_output=True).returncode != 0

process, url = serve("--at", approved)
try:
    assert get(url, "/evidence") == (200, b'{"title":"one"}'), get(url, "/evidence")
    assert get(url, "/proof/gate.log") == (200, b"exit 0\n")
    assert get(url, "/proof/missing.log")[0] == 404
    status, body = get(url, "/reviewed")
    assert status == 200 and json.loads(body) == {"commit": at_approved[0], "patch": at_approved[1]}, body
    assert get(url, "/since")[0] == 404
finally:
    process.terminate()
    process.wait(timeout=5)

process, url = serve("--at", head, "--since", approved)
try:
    assert get(url, "/evidence") == (200, b'{"title":"two"}')
    status, body = get(url, "/since")
    assert status == 200, status
    since = json.loads(body)
    assert since["from"] == approved and since["to"] == head, since
    assert since["files"] == [{"path": "app.txt", "added": 2, "removed": 1}], since
finally:
    process.terminate()
    process.wait(timeout=5)

process, url = serve("--at", approved[:12])
try:
    assert get(url, "/evidence") == (200, b'{"title":"one"}')
finally:
    process.terminate()
    process.wait(timeout=5)

# An approved head this checkout no longer has does not cost the navigator the page: only the
# changes block says it could not be read.
process, url = serve("--at", head, "--since", "0123456789abcdef0123456789abcdef01234567")
try:
    assert get(url, "/evidence") == (200, b'{"title":"two"}')
    assert get(url, "/since")[0] == 500
finally:
    process.terminate()
    process.wait(timeout=5)

# A head that caught up with the default branch after the approval: the navigator is shown what
# the builder changed since, never what the default branch brought in (cb-zeih.6 review).
default = subprocess.run([str(scripts / "default-branch")], capture_output=True, text=True,
                         check=True).stdout.strip()
subprocess.run([*git, "checkout", "-q", "--", ".cerebro/evidence/cb-test.json"], check=True)
subprocess.run([*git, "update-ref", f"refs/remotes/origin/{default}", head], check=True)
subprocess.run([*git, "checkout", "-q", "-b", "feature"], check=True)
approved = commit("feature work", {"app.txt": "feature\n"})
subprocess.run([*git, "checkout", "-q", "--detach", head], check=True)
main_moved = commit("main moved on", {"main.txt": "from main\n"})
subprocess.run([*git, "update-ref", f"refs/remotes/origin/{default}", main_moved], check=True)
subprocess.run([*git, "checkout", "-q", "feature"], check=True)
subprocess.run([*git, "merge", "-q", "--no-edit", main_moved], check=True)
caught_up = commit("after the approval", {"lib.txt": "changed\n"})

process, url = serve("--at", caught_up, "--since", approved)
try:
    status, body = get(url, "/since")
    assert status == 200, status
    files = [entry["path"] for entry in json.loads(body)["files"]]
    assert files == ["lib.txt"], files
finally:
    process.terminate()
    process.wait(timeout=5)

# A replay that conflicts with what the default branch brought in is a failed read, never a guess.
subprocess.run([*git, "checkout", "-q", "--detach", main_moved], check=True)
main_clashes = commit("main changes the same line", {"app.txt": "from main\n"})
subprocess.run([*git, "update-ref", f"refs/remotes/origin/{default}", main_clashes], check=True)
subprocess.run([*git, "checkout", "-q", "feature"], check=True)
subprocess.run([*git, "merge", "-q", "--no-edit", "-X", "ours", main_clashes], check=True)
clashed = subprocess.run([*git, "rev-parse", "HEAD"], capture_output=True, text=True,
                         check=True).stdout.strip()

process, url = serve("--at", clashed, "--since", approved)
try:
    assert get(url, "/since")[0] == 500
finally:
    process.terminate()
    process.wait(timeout=5)
