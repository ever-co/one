"""Black-box local gateway check, including a rejected policy change while serving."""
import argparse
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit


def check_opener(app, command, env, url):
    """Run with a dedicated Linux opener in an isolated mount namespace."""
    launcher = app.parent / "opener"
    launcher.write_text("""#!/bin/sh
set -eu
[ "$#" -eq 1 ]
[ "$PWD" = / ]
[ -z "${BROWSER:-}" ]
printf '%s' "$1" > "$HOME/opened"
""")
    launcher.chmod(0o700)
    isolated = [
        "bwrap", "--die-with-parent", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc",
        "--bind", str(app.parent), str(app.parent), "--tmpfs", "/usr/bin",
        "--ro-bind", "/usr/bin/dash", "/usr/bin/sh",
    ]
    for desktop in (False, True):
        opener = ["--ro-bind", str(launcher), "/usr/bin/xdg-open"] if desktop else []
        result = subprocess.run(
            isolated + opener + ["--", *command, "dev", "open"], cwd=app,
            env={**env, "BROWSER": "ignored"}, capture_output=True, timeout=8, text=True,
        )
        assert result.returncode == 0, (result.returncode, result.stderr[:130])
        assert url in result.stdout
        opened = app.parent / "opened"
        if desktop:
            assert opened.read_text() == url
        else:
            assert "No desktop launcher" in result.stderr and not opened.exists()
    print("Desktop handoff and no-launcher fallback passed in an isolated Linux process.")


def exercise(home, binary, router, check_launcher):
    root = Path(home)
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TEMP", "TMP") if k in os.environ}
    env.update(HOME=home, USERPROFILE=home, PATH=str(binary.parent) + os.pathsep + env["PATH"])
    command = [str(router), "one"] if router else [str(binary)]
    subprocess.run(command + ["app", "new", "paper", "--no-git"], env=env, cwd=root, check=True)
    app = root / "paper"
    verify = [*command, "dev", "test", "--json"]
    probe = "import os; assert 'ONE_API_KEY' not in os.environ; print('child'); raise SystemExit(17)"
    for arguments, code in [([], 0), (["--", sys.executable, "-c", probe], 17)]:
        check = subprocess.run(verify + arguments, cwd=app, env={**env, "ONE_API_KEY":"local-fixture"},
                               text=True, capture_output=True, timeout=15)
        assert check.returncode == code, (check.returncode, check.stderr[:150])
        assert json.loads(check.stdout) == {"status":"passed" if not code else "failed",
                                            "exitCode":code, "ephemeral":True}
        assert not (app / ".ever/gateway.lock").exists()
    print("Fresh static gateway check and test program exit passed.")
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

        if os.name == "posix":
            lock = app / ".ever/gateway.lock"
            ticket = json.loads(lock.read_bytes())
            assert lock.stat().st_mode & 0o777 == 0o600
            assert ticket["pid"] == proc.pid and ticket["port"] == url.port
            assert len(bytes.fromhex(ticket["key"])) == 32 and ticket["key"] not in line

            def repeat(*args, expected=0):
                result = subprocess.run(command + ["dev", "--json", *args], cwd=app, env=env,
                                        capture_output=True, text=True, timeout=8)
                assert result.returncode == expected, (result.returncode, result.stderr[:150])
                assert ticket["key"] not in result.stdout + result.stderr
                if expected:
                    assert ready["url"] not in result.stdout + result.stderr
                elif args == ("open",):
                    assert json.loads(result.stdout) == {k: ready[k] for k in ("name", "status", "url", "form")}
                else:
                    assert json.loads(result.stdout) == {**ready, "reused": True}

            repeat()
            repeat("open")
            if check_launcher:
                check_opener(app, command, env, ready["url"])
            repeat("open", "--as", "Ana", expected=2)
            repeat("--port", str(url.port))
            repeat("--port", str(url.port % 65535 + 1), expected=2)
            original = lock.read_bytes()
            lock.write_bytes(original + b" ")
            repeat(expected=2)
            repeat("open", expected=2)
            lock.write_bytes(original)
            lock.chmod(0o644)
            repeat(expected=2)
            lock.chmod(0o600)
            repeat()
            assert get("/.ever/gateway.lock")[0] == 404
            print("Second start proved the running gateway, refused drift and kept the original address.")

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
        if os.name == "posix":
            repeat()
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

    if os.name == "posix":
        repeat("open", expected=2)
        again = subprocess.Popen(command + ["dev", "--json"], env=env, cwd=app, text=True,
                                 stdout=subprocess.PIPE, start_new_session=True)
        try:
            next_ready = json.loads(again.stdout.readline())
            assert "reused" not in next_ready and next_ready["url"] != ready["url"]
            replacement = json.loads(lock.read_bytes())
            assert replacement["pid"] == again.pid and replacement["key"] != ticket["key"]
        finally:
            if again.poll() is None:
                os.killpg(again.pid, signal.SIGINT)
            again.communicate(timeout=10)
        assert again.returncode == 0
        # A made-up folder lock, an alias of another file, or a tracked lock
        # must never become a valid dev session.
        for kind in ("unknown", "symlink", "hardlink", "tracked"):
            fixture = root / kind
            subprocess.run(command + ["app", "new", kind, "--no-git"], env=env, cwd=root,
                           capture_output=True, check=True)
            fixed = fixture / ".ever/gateway.lock"
            fixed.parent.mkdir()
            if kind == "symlink":
                fixed.symlink_to(lock)
            elif kind == "hardlink":
                fixed.hardlink_to(lock)
            else:
                fixed.write_bytes(lock.read_bytes())
                fixed.chmod(0o600)
            if kind == "tracked":
                subprocess.run(["git", "init", "-q"], cwd=fixture, check=True)
                subprocess.run(["git", "add", "-f", ".ever/gateway.lock"], cwd=fixture, check=True)
            blocked = subprocess.run(command + ["dev", "--json"], cwd=fixture, env=env,
                                     capture_output=True, timeout=8)
            assert blocked.returncode == 2 and not blocked.stdout
            assert replacement["key"].encode() not in blocked.stderr
            if kind == "tracked":
                assert b"untracked and ignored" in blocked.stderr
        print("Restart rotated the key. Unrecognised, linked and tracked records were refused.")
        check_unproved_process(root, command, env)


def check_unproved_process(root, command, env):
    """The owner record alone grants no permission to reuse a port."""
    import fcntl
    import hashlib
    import http.server
    import threading

    class OtherListener(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            challenges.append(self.headers.get("X-Ever-Local-Challenge"))
            assert self.path == "/.ever/local/proof"
            assert self.headers["host"] == f"apps.localhost:{self.server.server_port}"
            assert key not in str(self.headers)
            self.send_response(200)
            self.send_header("Content-Length", "64")
            self.end_headers()
            self.wfile.write(b"0" * 64)

        def log_message(self, *_):
            pass

    challenges = []
    app = root / "waiting"
    subprocess.run(command + ["app", "new", "waiting", "--no-git"], env=env, cwd=root,
                   capture_output=True, check=True)
    identity = hashlib.sha256(os.fsencode(app.resolve())).hexdigest()
    profile = root / ".ever/dev/gateways" / identity
    lock = app / ".ever/gateway.lock"
    lock.parent.mkdir()
    key = "bc" * 32  # Synthetic test key only.
    with http.server.HTTPServer(("127.0.0.1", 0), OtherListener) as listener:
        listener.timeout = 4
        lock.write_text(json.dumps({"pid": os.getpid(), "port": listener.server_port, "key": key}))
        lock.chmod(0o600)
        digest = hashlib.sha256(lock.read_bytes()).hexdigest()
        report = {"name": "waiting", "form": "static", "url": "http://unverified.invalid/"}
        with profile.open("x") as record:
            profile.chmod(0o600)
            fcntl.flock(record, fcntl.LOCK_EX)
            record.write(json.dumps({"digest": digest, "report": report}))
            record.flush()
            for action in ([], ["open"]):
                handler = threading.Thread(target=listener.handle_request, daemon=True)
                handler.start()
                result = subprocess.run(command + ["dev", "--json", *action], env=env, cwd=app,
                                        capture_output=True, timeout=6)
                handler.join(timeout=5)
                assert result.returncode == 2 and not result.stdout
                assert b"did not prove" in result.stderr
                assert key.encode() not in result.stderr and b"unverified.invalid" not in result.stderr
    assert len(set(challenges)) == 2 and all(len(bytes.fromhex(c)) == 32 for c in challenges)
    print("A different process answering on the recorded port could not supply a valid proof.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    parser.add_argument("--check-launcher", action="store_true", help="Linux with Bubblewrap and dash")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-dev-app-") as directory:
        exercise(directory, args.binary.resolve(), args.router and args.router.resolve(), args.check_launcher)
