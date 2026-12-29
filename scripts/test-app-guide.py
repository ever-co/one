"""Run the offline author workflow through the router with a fresh home."""
import argparse
import http.client
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
from urllib.parse import urlsplit


def exercise(home, binary, router):
    command = [str(router), "one"] if router else [str(binary)]
    sentinel = "fixture-credential-private"
    env = dict(PATH=str(binary.parent) + os.pathsep + os.environ["PATH"], HOME=str(home),
               ONE_URL="https://private-workspace.invalid", ONE_API_KEY=sentinel)

    def invoke(*args, fail=False):
        result = subprocess.run([*command, *args], cwd=home, env=env, stdin=subprocess.DEVNULL,
                                timeout=25, text=True, capture_output=True)
        assert sentinel not in result.stdout + result.stderr
        assert env["ONE_URL"] not in result.stdout + result.stderr
        assert (result.returncode != 0) == fail, (result.returncode, result.stderr[:160])
        return result.stdout

    guide = invoke("app", "guide", "show")
    assert "Identity and roles" in guide and "Stop for the owner" in guide
    prompt = invoke("prompt", "build", "--idea", "Team checklist")
    for term in ("Team checklist", "ever one app new notes --no-git", "ever one app check",
                 "ever one dev", "Stop and ask", "signing", "deployment"):
        assert term in prompt
    invoke("prompt", "build", "--idea", env["ONE_URL"], fail=True)
    invoke("prompt", "build", "--idea", "bad\nnew line", fail=True)
    for name in ("notes", "worker"):
        options = ["--template", "worker"] if name == "worker" else []
        invoke("app", "new", name, "--no-git", *options)
        project = home / name
        invoke("app", "check", f"{name}/.works/works.yml")
        check = ["app", "guide", "check", "--dir", name, "--json"]
        report = json.loads(invoke(*check))
        assert report["links"] == 2 and not report["saved"]
        assert not (project / ".ever").exists()
        write = ["app", "guide", "write", "--dir", name, "--json"]
        invoke(*write)
        invoke(*write)
        assert json.loads(invoke(*check))["saved"]
        saved = project / ".ever/agents/authoring.md"
        assert saved.read_text() == guide
        agents = project / "AGENTS.md"
        original = agents.read_text()
        assert len(original.splitlines()) <= 150
        (project / "linked").symlink_to(home, target_is_directory=True)
        for link in ("missing.md", "../notes/README.md", "linked/notes/README.md",
                     "/tmp/file", "https://example.invalid", "missing.md#section"):
            agents.write_text(original + f"\n[Bad link]({link})\n")
            invoke(*check, fail=True)
        agents.write_text(original)
        if name == "worker":
            saved.write_text("owner edits")
            invoke(*check, fail=True)
            invoke(*write, fail=True)
            assert saved.read_text() == "owner edits"
    process = subprocess.Popen([*command, "dev", "--json"], env=env, cwd=home / "notes",
                               text=True, start_new_session=True, stdout=subprocess.PIPE,
                               stdin=subprocess.DEVNULL, stderr=subprocess.PIPE)
    try:
        record = json.loads(process.stdout.readline())
        addr = urlsplit(record["url"])
        assert addr.hostname.endswith(".localhost")
        for path, code in [("/", 200), ("/health.json", 200), ("/.ever/agents/authoring.md", 404)]:
            conn = http.client.HTTPConnection("127.0.0.1", addr.port, timeout=4)
            try:
                conn.request("GET", path, headers={"Host": addr.netloc})
                response = conn.getresponse()
                body = response.read()
                assert response.status == code, (path, response.status)
                if path == "/health.json":
                    assert json.loads(body)["status"] == "ok"
            finally:
                conn.close()
    finally:
        if process.poll() is None:
            os.killpg(process.pid, signal.SIGINT)
        process.communicate(timeout=15)
    assert not (home / "notes/.ever/link.json").exists()
    assert not (home / "notes/ever-app-release.json").exists()
    print("Both guides, offline instructions, broken links, preserved edits and local preview passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-guide-") as directory:
        exercise(Path(directory), args.binary.resolve(), args.router and args.router.resolve())
