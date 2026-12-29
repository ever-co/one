"""Black-box local gateway check, including a rejected policy change while serving."""
import argparse
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import tempfile
import time
from urllib.parse import urlsplit


def exercise(home, binary, router):
    root = Path(home)
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TEMP", "TMP") if k in os.environ}
    env.update(HOME=home, USERPROFILE=home, PATH=str(binary.parent) + os.pathsep + env["PATH"])
    command = [str(router), "one"] if router else [str(binary)]
    subprocess.run(command + ["app", "new", "paper", "--no-git"], env=env, cwd=root, check=True)
    app = root / "paper"
    started = time.monotonic()
    proc = subprocess.Popen(command + ["dev", "--json"], env=env, cwd=app, text=True,
                            stdout=subprocess.PIPE, start_new_session=True)
    try:
        line = proc.stdout.readline()
        assert line, "dev did not start"
        ready = json.loads(line)
        assert ready["gateway"] == "local" and ready["status"] == "serving"
        url = urlsplit(ready["url"])
        assert url.hostname.endswith(".localhost")
        print(f"Gateway startup took {time.monotonic()-started:.3f}s")

        def get(path, host=url.netloc):
            conn = http.client.HTTPConnection("127.0.0.1", url.port, timeout=5)
            try:
                conn.request("GET", path, headers={"Host": host})
                response = conn.getresponse()
                return response.status, response.read()
            finally:
                conn.close()

        def until(predicate):
            begin = time.monotonic()
            while time.monotonic() - begin < 3:
                response = get("/")
                if predicate(*response):
                    return time.monotonic() - begin
                time.sleep(0.1)
            raise AssertionError("gateway did not refresh the app")

        code, content = get("/")
        assert code == 200 and b"<h1>Paper</h1>" in content, (code, len(content))
        assert get("/health.json") == (200, b'{"status":"ok"}\n')
        assert get("/.works/works.yml")[0] == 404
        assert get("/missing")[0] == 404
        assert get("/", "unrelated.invalid")[0] != 200
        assert get("/%2e%2e/README.md")[0] != 200
        (app / "public/index.html").write_bytes(b"<h1>Updated</h1>")
        elapsed = until(lambda status, data: status == 200 and data == b"<h1>Updated</h1>")
        print(f"Edited file visible after {elapsed:.3f}s")
        doc = app / ".works/works.yml"
        before = doc.read_text()
        doc.write_text(before + "  access:\n    default: invited\n")
        until(lambda status, _: status != 200)
        doc.write_text(before)
        until(lambda status, _: status == 200)
        print("Gateway routed assets, refused a foreign host and paused and resumed on policy changes.")
    finally:
        if proc.poll() is None:
            if os.name == "posix":
                os.killpg(proc.pid, signal.SIGINT)
            else:
                proc.terminate()
        proc.communicate(timeout=10)
        if os.name == "posix":
            assert proc.returncode == 0, proc.returncode
    with socket.socket() as check:
        check.settimeout(1)
        assert check.connect_ex(("127.0.0.1", url.port)) != 0, "dev listener survived Ctrl+C"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-dev-app-") as directory:
        exercise(directory, args.binary.resolve(), args.router and args.router.resolve())
