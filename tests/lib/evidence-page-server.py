import json
import pathlib
import subprocess
import sys
import urllib.error
import urllib.request

root = pathlib.Path(sys.argv[1])
script = root / ".cerebro/cerebro/scripts/evidence-page"
bad = subprocess.run(["python3", str(script), "../secret"], capture_output=True)
assert bad.returncode != 0

evidence = root / ".cerebro/evidence"
evidence.mkdir()
(root / "app.txt").write_text("code\n")
git = ["git", "-C", str(root), "-c", "user.name=test", "-c", "user.email=test@example.com"]
subprocess.run([*git, "add", "app.txt"], check=True)
subprocess.run([*git, "commit", "-q", "-m", "code"], check=True)
proof = evidence / "cb-test"
proof.mkdir()
(proof / "gate.log").write_text("exit 0\n")
(proof / "notes.json").write_text("{}")
(evidence / "cb-test.json").write_text('{"title":"first"}')
(evidence / "cb-other.json").write_text('{"title":"secret"}')
process = subprocess.Popen(
    ["python3", "-u", str(script), "cb-test"],
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)
try:
    url = process.stdout.readline().strip()
    assert url.startswith("http://127.0.0.1:"), (url, process.poll())

    def get(path):
        try:
            with urllib.request.urlopen(url + path, timeout=3) as response:
                return response.status, response.read()
        except urllib.error.HTTPError as error:
            return error.code, error.read()

    assert get("/")[0] == 200
    assert get("/evidence")[1] == b'{"title":"first"}'
    assert get("/cb-other.json")[0] == 404
    assert get("/../.cerebro/evidence/cb-other.json")[0] == 404
    try:
        urllib.request.urlopen(urllib.request.Request(url + "/evidence", headers={"Host": "example.org"}), timeout=3)
        raise AssertionError("an untrusted host was accepted")
    except urllib.error.HTTPError as error:
        assert error.code == 403
    status, body = get("/reviewed")
    assert status == 200, status
    expected = subprocess.run([str(root / ".cerebro/cerebro/scripts/evidence-version"), "cb-test"],
                              capture_output=True, text=True, check=True).stdout.split()
    assert json.loads(body) == {"commit": expected[0], "patch": expected[1]}, body
    status, body = get("/proof/gate.log")
    assert (status, body) == (200, b"exit 0\n"), (status, body)
    assert get("/proof/notes.json")[0] == 404
    assert get("/proof/../cb-other.json")[0] == 404
    assert get("/proof/%2e%2e%2fcb-other.json")[0] == 404
    assert get("/proof/missing.log")[0] == 404
    (evidence / "cb-test.json").write_text('{"title":"second"}')
    assert get("/evidence")[1] == b'{"title":"second"}'
    (evidence / "cb-test.json").unlink()
    assert get("/evidence")[0] == 404
finally:
    process.terminate()
    process.wait(timeout=5)
