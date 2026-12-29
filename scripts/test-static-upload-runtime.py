"""Test the static upload path through One's actual build-step and static commands.

Run beside test-app-link-server.py on Linux with its prerequisites plus unprivileged
bubblewrap. No registry or container engine is used. The existing server scenario
uses test executors. We feed its normalized archives through a loopback checkout
fixture. At the buildctl boundary, stop before image export and apply only the
verified static COPY/ENV locally, then serve with the actual One binary.
"""
import argparse
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import io
import json
import os
from pathlib import Path
import runpy
import secrets
import shutil
import socket
import subprocess
import sys
import tarfile
import tempfile
from threading import Thread
import time


PUBLIC = ("index.html", "health.json", "ever-app.css")
RECIPE = [
    "FROM ghcr.io/ever-co/ever-one-static:prod",
    "COPY public /srv",
    "ENV EVER_STATIC_NOT_FOUND=page",
    "EXPOSE 8080",
]


def capture():
    """Observe exactly what build-step hands to buildctl. Never report image success."""
    argv = sys.argv[1:]
    local = dict(argv[i + 1].split("=", 1) for i, v in enumerate(argv) if v == "--local")
    assert "dockerfile.v0" in argv and "filename=Dockerfile" in argv
    assert "platform=linux/amd64" in argv
    assert any(v.startswith("type=docker,") for v in argv)
    context = Path(local["context"])
    assert (context / ".works/works.yml").is_file()
    assert {p.relative_to(context).as_posix() for p in context.rglob("*") if p.is_file()} == {
        ".works/works.yml", *("public/" + f for f in PUBLIC),
    }
    text = (Path(local["dockerfile"]) / "Dockerfile").read_text()
    recipe = [s for s in text.splitlines() if s and not s.startswith("#")]
    assert recipe == RECIPE
    Path("/work/Dockerfile").write_text(text)
    shutil.copytree(context / "public", "/srv", dirs_exist_ok=True)
    sys.exit(88)


def checkout():
    shim = Path("bin/buildctl")
    shim.parent.mkdir()
    shim.write_text("#!/usr/bin/python3\nimport runpy\nrunpy.run_path('/smoke.py')['capture']()\n")
    shim.chmod(0o700)
    blob = Path("archive.tar.zst").read_bytes()
    token = secrets.token_hex(32)
    calls = []

    class Lease(BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_GET(self):
            if (self.path != "/v1/sources/checkout" or "Authorization" in self.headers
                    or self.headers.get_all("x-one-upload") != [token]):
                self.send_error(403)
                return
            calls.append(True)
            self.send_response(200)
            self.send_header("Content-Length", str(len(blob)))
            self.end_headers()
            self.wfile.write(blob)

    with HTTPServer(("127.0.0.1", 0), Lease) as server:
        Thread(target=server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True).start()
        url = f"http://127.0.0.1:{server.server_port}/v1/sources/checkout#one-upload={token}"
        try:
            for index, digest in enumerate(("0" * 64, hashlib.sha256(blob).hexdigest()), 1):
                job = {
                    "build_id": "bld_01JC0000000000000000000001",
                    "workspace": "01J8ZQ4V0R6YJ5Q3K2M1N0P9AB",
                    "checkout": {"kind": "upload", "url": url, "sha256": digest},
                    "strategy": "static", "detect": {"output_dir": "public", "spa": False},
                    "platforms": ["linux/amd64"], "outputs": [],
                    "local": {"name": "ever.local/ws/paper"}, "no_cache": True,
                }
                Path("job.json").write_text(json.dumps(job))
                proc = subprocess.run(
                    ["/one", "build-step"], capture_output=True, timeout=20,
                    env=dict(os.environ, PATH="/work/bin:/usr/bin:/bin",
                             EVER_BUILD_JOB="/work/job.json", EVER_BUILD_OUT="/work/out"),
                )
                assert token.encode() not in proc.stdout + proc.stderr
                events = [json.loads(s) for s in proc.stdout.splitlines()]
                assert events[-1]["type"] == "finished"
                outcome = events[-1]["outcome"]
                assert outcome["status"] == "failed"
                if index == 1:
                    assert outcome["reason"] == "checkout" and "SHA-256" in outcome["message"]
                else:
                    assert any(event.get("line") == "detected: static" for event in events)
                    assert outcome["reason"] == "build"
                assert proc.returncode == 0 and len(calls) == index
                assert Path("Dockerfile").exists() == (index == 2)
        finally:
            server.shutdown()


def get(path):
    client = HTTPConnection("127.0.0.1", 8080, timeout=2)
    try:
        client.request("GET", path)
        response = client.getresponse()
        return response.status, response.getheader("Content-Type"), response.read()
    finally:
        client.close()


def serve():
    assert sorted(p.name for p in Path("/srv").iterdir()) == sorted(PUBLIC)
    proc = subprocess.Popen(
        ["/one", "static"], env=dict(os.environ, EVER_STATIC_NOT_FOUND="page"),
        stdout=subprocess.DEVNULL, stderr=subprocess.PIPE,
    )
    try:
        until = time.monotonic() + 10
        while proc.poll() is None and time.monotonic() < until:
            try:
                get("/")
                break
            except ConnectionRefusedError:
                time.sleep(0.05)
        else:
            raise RuntimeError("One static did not start")
        for f, mime in zip(PUBLIC, ["text/html", "application/json", "text/css"]):
            expected = (Path("expected") / f).read_bytes()
            status, kind, body = get("/" if f == "index.html" else "/" + f)
            assert status == 200 and kind.startswith(mime) and body == expected
            if f == "health.json":
                assert json.loads(body)["status"] == "ok"
        for path in ("/.works/works.yml", "/.ever/link.json", "/.env", "/missing", "/public/index.html"):
            assert get(path)[0] == (400 if path.startswith("/.") else 404)
        index = Path("expected/index.html").read_bytes()
        print(f"Static HTTP OK, index bytes={len(index)}, sha256={hashlib.sha256(index).hexdigest()}")
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def verify(binary, archive, work):
    work.mkdir()
    (work / "srv").mkdir()
    (work / "expected").mkdir()
    shutil.copyfile(archive, work / "archive.tar.zst")
    data = subprocess.run(["zstd", "-qd", "-c", archive], capture_output=True,
                          check=True, timeout=10).stdout
    with tarfile.open(fileobj=io.BytesIO(data)) as tar:
        for f in PUBLIC:
            (work / "expected" / f).write_bytes(tar.extractfile("public/" + f).read())
    subprocess.run([
        "bwrap", "--unshare-user", "--unshare-net", "--unshare-pid", "--die-with-parent",
        "--ro-bind", "/usr", "/usr", "--symlink", "usr/bin", "/bin",
        "--symlink", "usr/lib", "/lib", "--symlink", "usr/lib64", "/lib64",
        "--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp",
        "--ro-bind", binary, "/one", "--ro-bind", Path(__file__).resolve(), "/smoke.py",
        "--bind", work, "/work", "--bind", work / "srv", "/srv", "--chdir", "/work",
        "--", "/usr/bin/python3", "/smoke.py", "--inside",
    ], check=True, env={"PATH": "/usr/bin:/bin", "HOME": "/work"}, timeout=60)


def main():
    if not __debug__ or os.getuid() == 0:
        raise RuntimeError("Run as a non-root account with Python assertions enabled")
    if sys.argv[1:] == ["--inside"]:
        if {name for _, name in socket.if_nameindex()} != {"lo"}:
            raise RuntimeError("Requires isolated network namespace")
        checkout()
        serve()
        return

    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--fixture", type=Path, default=Path(__file__).with_name("test-app-link-server.py"))
    args = parser.parse_args()
    binary = args.binary.resolve()
    with tempfile.TemporaryDirectory(prefix="one-static-") as home:
        runpy.run_path(str(args.fixture))["exercise"](home, binary, None)
        root = Path(home)
        uploads = sorted((root / "storage").rglob("upl_*.tar.zst"))
        assert len(uploads) == 3
        for i, archive in enumerate(uploads):
            verify(binary, archive, root / f"static-{i}")
        print("Static checkout, generated recipe and HTTP passed for all three uploads.")
        print("BuildKit was intercepted. No container image was built or deployed.")


if __name__ == "__main__":
    main()
