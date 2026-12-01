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
    (evidence / "cb-test.json").write_text('{"title":"second"}')
    assert get("/evidence")[1] == b'{"title":"second"}'
    (evidence / "cb-test.json").unlink()
    assert get("/evidence")[0] == 404
finally:
    process.terminate()
    process.wait(timeout=5)
