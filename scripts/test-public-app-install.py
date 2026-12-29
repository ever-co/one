"""Opt-in public release test. Verifies a pinned key, release, HTTP response and local trust."""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
from urllib.parse import urlsplit

REPO = "https://github.com/ever-co/one-app-example"
TAG = "v1.0.0"
DIGEST = "sha256:d27e82d8a6dc2fa06e46de109a163f8606c46f6dec1ff10dceff7b77aa200e8f"
PEM_SHA256 = "a47c6a707401fdeffb6a49c1cf75e3be07de2a2b3223128d70840634bd934945"


def exercise(directory, binary, router, pem):
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TEMP", "TMP") if k in os.environ}
    env.update(HOME=directory, USERPROFILE=directory, PATH=str(binary.parent) + os.pathsep + env["PATH"])
    command = [str(router), "one"] if router else [str(binary)]
    assert hashlib.sha256(pem.read_bytes().replace(b"\r\n", b"\n")).hexdigest() == PEM_SHA256

    def launch(*args):
        process = subprocess.Popen(
            command + ["install", *args], env=env, cwd=directory, text=True, start_new_session=True,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        try:
            if "--json" in args:
                report = json.loads(process.stdout.readline())
                if report.get("status") != "serving":
                    raise RuntimeError(report.get("reason", "App did not start"))
                assert report["package"] == DIGEST and report["tag"] == TAG
                address = report["url"]
            else:
                address = None
                for line in process.stdout:
                    if line.startswith("url "):
                        address = line.split()[1]
                        break
                assert address, "installation by repository URL alone did not start"
            url = urlsplit(address)
            assert url.hostname.endswith(".localhost")
            for path, expected in (("/", b"<h1>One App Example</h1>"), ("/health.json", b'{"status":"ok"}')):
                connection = http.client.HTTPConnection("127.0.0.1", url.port, timeout=5)
                try:
                    connection.request("GET", path, headers={"Host": url.netloc})
                    response = connection.getresponse()
                    assert response.status == 200 and expected in response.read()
                finally:
                    connection.close()
        finally:
            if process.poll() is None:
                if os.name == "posix":
                    os.killpg(process.pid, signal.SIGINT)
                else:
                    process.terminate()
            process.communicate(timeout=10)

    launch(REPO + "/releases/tag/" + TAG, "--publisher-key", str(pem), "--remember-publisher",
           "--digest", DIGEST, "--json")
    # Use exactly the public one-argument install for the second run.
    launch(REPO)
    print("GitHub release tag, exact digest, remembered publisher and repository-only install passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("publisher_key", type=Path, help="Public PEM for the v1.0.0 example")
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-live-example-") as home:
        exercise(home, args.binary.resolve(), args.router and args.router.resolve(), args.publisher_key.resolve())
