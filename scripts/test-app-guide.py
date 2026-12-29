"""Run the offline author workflow through the router with a fresh home."""
import argparse
import http.client
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import tempfile
from urllib.parse import urlsplit


def installed_sdk(home, invoke, guide, sdk):
    project = home / "pinned"
    invoke("app", "new", "pinned", "--no-git")
    agents = project / "AGENTS.md"
    agents.write_text(agents.read_text() +
                      "\n[App SDK](node_modules/@ever-co/app-sdk/agents/authoring.md)\n")
    root = project / "node_modules"
    scoped = root / "@ever-co"
    scoped.mkdir(parents=True)
    package = scoped / "app-sdk"
    store = root / ".pnpm" / "app-sdk" / "node_modules" / "@ever-co" / "app-sdk"
    topics = store / "agents"
    topics.mkdir(parents=True)
    package.symlink_to(Path("..") / store.relative_to(root), target_is_directory=True)
    meta = store / "package.json"
    entry = topics / "authoring.md"
    identity = topics / "identity.md"
    check = ["app", "guide", "check", "--dir", "pinned", "--json"]
    write = ["app", "guide", "write", "--dir", "pinned", "--json"]
    show = ["app", "guide", "show", "--dir", "pinned"]
    invoke(*check, fail=True)
    for version in ("0.1.2", "0.1.3"):
        meta.write_text(json.dumps({"name": "@ever-co/app-sdk", "version": version,
                                    "scripts": {"prepare": "exit 1"}}))
        # Missing or outdated guidance must never be treated as up to date.
        invoke(*check, fail=True)
        invoke(*show, fail=True)
        entry.write_text(f"<!-- @ever-co/app-sdk {version} -->\n[Identity](identity.md)\n")
        identity.write_text(f"Identity {version}\n[Guide](authoring.md)\n")
        assert invoke(*show) == entry.read_text()
        assert invoke(*show, "--topic", "identity") == identity.read_text()
        assert invoke(*show, "--bundled") == guide
        for action in (check, write):
            result = json.loads(invoke(*action))
            assert result["sdk"] == version and result["topics"] == 2 and not result["saved"]
        assert not (project / ".ever").exists()
    for bad in ("../identity", "identity.md", "../../package", "unknown", "/etc/passwd"):
        invoke(*show, "--topic", bad, fail=True)
    identity.write_text("[Broken](gone.md)\n")
    invoke(*check, fail=True)
    identity.write_text("[Outside](../package.json)\n")
    invoke(*check, fail=True)
    identity.write_text("invalid escape" + chr(27))
    invoke(*show, "--topic", "identity", fail=True)
    identity.rename(topics / "invalid.md")
    identity.symlink_to(agents)
    invoke(*check, fail=True)
    invoke(*show, "--topic", "identity", fail=True)
    package.rename(scoped / "local")
    external = home / "other" / "node_modules" / "@ever-co" / "app-sdk"
    external.mkdir(parents=True)
    package.symlink_to(external, target_is_directory=True)
    invoke(*show, fail=True)
    invoke(*check, fail=True)
    package.rename(scoped / "outside")
    if sdk:
        # A local, unpacked SDK tarball supplied by the test operator.
        shutil.copytree(sdk, package, symlinks=True)
        version = json.loads((package / "package.json").read_text())["version"]
        installed = json.loads(invoke(*check))
        assert installed["sdk"] == version and installed["topics"] >= 11
        assert invoke(*show) == (package / "agents/authoring.md").read_text()
        for topic in ("identity", "testing", "security", "setup", "build"):
            assert invoke(*show, "--topic", topic) == (package / f"agents/{topic}.md").read_text()
        assert not (project / ".ever").exists()
        print(f"Installed SDK {version} checked with {installed['topics']} linked topics.")


def exercise(home, binary, router, sdk):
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
    setup = invoke("prompt", "setup")
    for term in ("Person", "Agent", "Stop", "Never request", "name servers", "--plan", "Ctrl+C"):
        assert term in setup
    steps = setup.strip().split("\n\n", 1)[1].splitlines()
    assert len(steps) == 7
    for i, step in enumerate(steps, 1):
        person = i in (2, 4, 5, 7)
        assert step.startswith(f"{i}. {'Person' if person else 'Agent'} — ")
        assert "stop" in step.lower()
    for phrase in ("send your password", "paste your key", "give me the code", "https://"):
        assert phrase not in setup.lower()
    installed_sdk(home, invoke, guide, sdk)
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
    parser.add_argument("--sdk", type=Path, help="Unpacked App SDK package directory")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-guide-") as directory:
        exercise(Path(directory), args.binary.resolve(), args.router and args.router.resolve(),
                 args.sdk and args.sdk.resolve())
