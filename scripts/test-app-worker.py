"""Exercise signed worker releases on Linux x86-64. Requires workerd and Bubblewrap."""
import argparse
import contextlib
import http.client
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
import time
from urllib.parse import urlsplit


def exercise(home, binary, runtime, router):
    repo = "https://github.com/acme/clock"
    env = dict(PATH=str(binary.parent) + os.pathsep + os.environ["PATH"], HOME=str(home),
               ONE_APP_WORKERD=str(runtime))
    command = [str(router), "one"] if router else [str(binary)]

    def invoke(*args, expected=0, settings=None):
        proc = subprocess.run(command + list(args), env=settings or env, cwd=home, capture_output=True,
                              stdin=subprocess.DEVNULL, text=True, timeout=30)
        assert proc.returncode == expected, (args[0], proc.returncode, proc.stderr, proc.stdout[:250])
        if args[:2] == ("app", "pack") and expected == 2:
            assert "ASCII" in proc.stderr and "bundler" in proc.stderr
        return proc.stdout

    @contextlib.contextmanager
    def serving(*args):
        process = subprocess.Popen(command + [*args, "--json"], cwd=home, env=env, text=True,
                                   stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, start_new_session=True)
        try:
            line = process.stdout.readline()
            if not line:
                raise RuntimeError(process.stderr.read()[:300])
            ready = json.loads(line)
            assert ready["status"] == "serving" and ready["outbound"] == "disabled", ready.get("reason")
            assert ready["form"] == "worker" and ready["gateway"] == "local"
            addr = urlsplit(ready["url"])
            assert addr.hostname.endswith(".localhost")

            def fetch(path, host=addr.netloc):
                connection = http.client.HTTPConnection("127.0.0.1", addr.port, timeout=4)
                try:
                    connection.request("GET", path, headers={"Host": host})
                    response = connection.getresponse()
                    if response.status == 200:
                        assert "default-src 'self'" in response.getheader("content-security-policy", "")
                        assert not response.getheader("set-cookie")
                    return response.status, response.read()
                finally:
                    connection.close()

            assert fetch("/", "foreign.invalid")[0] == 404
            yield fetch
        finally:
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGINT)
            process.communicate(timeout=15)

    def eventually(check):
        deadline = time.monotonic() + 14
        while not check():
            if time.monotonic() > deadline:
                raise RuntimeError("local worker did not reach expected state")
            time.sleep(.2)

    invoke("app", "new", "clock", "--template", "worker", "--no-git")
    invoke("app", "check", "clock/.works/works.yml")
    entry = home / "clock/dist/index.js"
    modules = entry.parent
    with serving("dev", "--dir", "clock") as fetch:
        assert json.loads(fetch("/")[1])["message"] == "Hello from your App"
        assert json.loads(fetch("/health.json")[1])["status"] == "ok"
        assert fetch("/unknown")[0] == 404
        (modules / "text.js").write_text('export const message = "café";\n', encoding="utf-8")
        updated = """import { message } from "./text.js";
export default {
  async fetch(req) {
    if (new URL(req.url).pathname === "/network") {
      try { await fetch("http://127.0.0.1:8123/"); return new Response("unexpected"); }
      catch { return new Response("offline"); }
    }
    return new Response(message, { headers: { "Set-Cookie": "ignored=1" } });
  }
};
"""
        entry.write_text(updated)
        eventually(lambda: fetch("/") == (200, "café".encode()))
        assert fetch("/network") == (200, b"offline")
        entry.write_text("export default {")
        eventually(lambda: fetch("/")[0] >= 500)
        entry.write_text(updated)
        eventually(lambda: fetch("/") == (200, "café".encode()))

    invoke("app", "keygen", "--out", "publisher.der")
    # The shared package accepts ASCII JS. Exercise a literal in dev, then
    # retain the same response using the escape a bundler would produce.
    invoke("app", "pack", "--dir", "clock", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a"*40, expected=2)
    (modules / "text.js").write_text('export const message = "caf\\u00e9";\n')
    packed = json.loads(invoke("app", "pack", "--dir", "clock", "--repository", repo, "--tag", "v1.0.0",
                              "--key", "publisher.der", "--commit", "a"*40, "--json"))
    options = ["install", repo, "--publisher-key", "publisher.pem", "--release-file", "ever-app-release.json"]
    assert json.loads(invoke(*options, "--json", "--dry-run"))["package"] == packed["package"]
    unset = {k: v for k, v in env.items() if k != "ONE_APP_WORKERD"}
    invoke(*options, "--remember-publisher", "--json", settings=unset, expected=2)
    assert not (home / ".ever/apps").exists()
    invoke(*options, "--resource", "res_test", "--dry-run", "--json", expected=2)
    with serving(*options, "--remember-publisher") as fetch:
        assert fetch("/") == (200, "café".encode())
    entry.write_text("export default {}")
    with serving("app", "run", "clock") as fetch:
        assert fetch("/") == (200, "café".encode())
    assert json.loads(invoke("app", "versions", "clock", "--json"))["versions"][0]["current"]
    print("Worker starter, reload, pause, recovery, isolated HTTP, signature and offline run passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("workerd", type=Path)
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-worker-test-") as directory:
        exercise(Path(directory), args.binary.resolve(), args.workerd.resolve(),
                 args.router and args.router.resolve())
