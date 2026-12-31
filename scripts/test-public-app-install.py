"""Opt-in public release test. Verifies a pinned key, release, HTTP response and local trust."""
import argparse
import hashlib
import http.client
import json
import os
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit

REPO = "https://github.com/ever-co/one-app-example"
TAG = "v1.0.0"
DIGEST = "sha256:d27e82d8a6dc2fa06e46de109a163f8606c46f6dec1ff10dceff7b77aa200e8f"
KEY_SHA256 = "361043043e1dc834192949c2151d35fba68c982c7670fa8eda163de73a571454"
PEM_SHA256 = "a47c6a707401fdeffb6a49c1cf75e3be07de2a2b3223128d70840634bd934945"


def exercise(directory, binary, router, pem, *, offline=False, reopen=False):
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TEMP", "TMP") if k in os.environ}
    env.update(HOME=directory, USERPROFILE=directory, PATH=str(binary.parent) + os.pathsep + env["PATH"])
    command = [str(router), "one"] if router else [str(binary)]
    assert hashlib.sha256(pem.read_bytes().replace(b"\r\n", b"\n")).hexdigest() == PEM_SHA256

    def launch(*args, interactive=False, saved=False):
        master = slave = None
        if interactive:
            import pty
            master, slave = pty.openpty()
        process = subprocess.Popen(
            command + (["app", "run"] if saved else ["install"]) + list(args),
            env=env, cwd=directory, text=True, start_new_session=True,
            stdin=slave if interactive else subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )
        try:
            if interactive:
                os.write(master, (KEY_SHA256 + "\nyes\n").encode())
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
            if interactive:
                os.close(master)
                os.close(slave)

    if reopen:
        interfaces = Path("/proc/net/dev").read_text().splitlines()[2:]
        assert [line.split(":")[0].strip() for line in interfaces] == ["lo"]
        launch("one-app-example", saved=True)
        launch(REPO, "--digest", DIGEST, "--json", saved=True)
        print("Saved public release reopened by name and by URL with only loopback available.")
        return

    if os.name == "posix":
        # Fresh profile, just the URL, an independent fingerprint and opt-in saving.
        launch(REPO, interactive=True)
        assert len(list((Path(directory) / ".ever/apps").glob("*/publisher.pem"))) == 1
        launch(REPO)
        if offline:
            # Browser-side requests and the App must run in the same network namespace.
            # Keep the original temporary profile. No key or credentials are passed to the CLI.
            child = """from pathlib import Path
import runpy, sys
_, script, directory, binary, router, pem = sys.argv
runpy.run_path(script)['exercise'](directory, Path(binary), Path(router) if router else None,
                                   Path(pem), reopen=True)
"""
            subprocess.run(["bwrap", "--unshare-net", "--die-with-parent", "--ro-bind", "/", "/",
                            "--dev", "/dev", "--proc", "/proc", "--bind", directory, directory,
                            sys.executable, "-c", child, str(Path(__file__).resolve()), directory,
                            str(binary), str(router or ""), str(pem)], check=True, timeout=100, env=env)
        env.update(HOME=str(Path(directory) / "explicit"), USERPROFILE=str(Path(directory) / "explicit"))
    launch(REPO + "/releases/tag/" + TAG, "--publisher-key", str(pem), "--remember-publisher",
           "--digest", DIGEST, "--json")
    # Use exactly the public one-argument install for the second run.
    launch(REPO)
    def check(*args):
        result = subprocess.run(command + ["app", *args, "--json"], env=env, cwd=directory,
                                capture_output=True, timeout=100, check=True, stdin=subprocess.DEVNULL)
        return json.loads(result.stdout)

    before = check("list")
    assert len(before["apps"]) == 1 and before["apps"][0]["package"] == DIGEST
    update = check("check-update", "one-app-example", "--digest", DIGEST)
    assert update["status"] == "current" and update["latestPackage"] == DIGEST
    review = update["review"]
    assert review["package"] == review["previous"]["package"] == DIGEST
    assert review["tag"] == review["previous"]["tag"] == TAG
    assert not review["expandedRights"] and review["rightsHash"] == review["previousRightsHash"]
    assert update["latestTag"] == TAG and check("list") == before
    # Compare the public release against the exported signed baseline without a new download.
    saved = check("export", REPO, "--out", "original.json", "--digest", DIGEST)
    assert saved["attachment"] == "sha256:433cc4636a193dd8d365760864e2171230ea2cf241e746539cedb5f4678f0d09"
    repeated = check("verify", REPO + "/releases/tag/" + TAG, "--publisher-key", str(pem),
                     "--release-file", "original.json", "--digest", DIGEST,
                     "--previous", "original.json", "--previous-digest", DIGEST)
    comparison = repeated["review"]
    assert comparison["previous"]["attachment"] == comparison["attachment"] == saved["attachment"]
    assert comparison["rightsHash"] == review["rightsHash"] and not comparison["expandedRights"]
    assert comparison["toolChanges"] == comparison["schemaChanges"] == comparison["serviceChanges"] == []
    history = check("versions", REPO)
    assert history["unverified"] == 0 and len(history["versions"]) == 1
    assert history["versions"][0]["current"] and history["versions"][0]["package"] == DIGEST
    candidate = check("update", REPO, "--tag", TAG)
    assert candidate["status"] == "current" and candidate["review"] == review
    assert check("update", REPO, "--tag", TAG, "--digest", DIGEST)["status"] == "selected"
    assert check("rollback", REPO, "--tag", TAG, "--digest", DIGEST)["status"] == "selected"
    assert check("list") == before
    print("GitHub download, URL install, trust, pinning, verified version selection and repeat passed.")


def workspace_check(binary, router, pem):
    """Only public example bytes go to the test workspace. No user login or credentials."""
    suite = runpy.run_path(str(Path(__file__).with_name("test-app-link-server.py")))
    assert hashlib.sha256(pem.read_bytes().replace(b"\r\n", b"\n")).hexdigest() == PEM_SHA256

    def scenario(root, env, origin, binary, router):
        api = suite["browser_owner"](origin)
        api("/v1/teams", {"name": "Publisher review"})
        workspace = api("/v1/auth/me")["workspace"]["id"]
        env.update(ONE_URL=origin, ONE_API_KEY=api("/v1/account/api-keys", {"name": "Verifier"})["key"])
        command = [str(router), "one"] if router else [str(binary)]

        def verify(*extra, expected=0, repo=REPO):
            proc = subprocess.run(command + ["app", "verify", repo, "--workspace", workspace,
                                             "--json", *extra], cwd=root, env=env, text=True,
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=150)
            assert env["ONE_API_KEY"] not in proc.stdout + proc.stderr
            assert proc.returncode == expected, (proc.returncode, expected)
            return json.loads(proc.stdout)

        def refused():
            report = verify(expected=2)
            assert report["status"] == "refused" and "workspace verification refused" in report["reason"]

        def install(*extra, expected=0):
            proc = subprocess.run(command + ["install", REPO, "--publisher-workspace", workspace,
                                             "--json", *extra], cwd=root, env=env, text=True,
                                  stdin=subprocess.DEVNULL, capture_output=True, timeout=150)
            assert env["ONE_API_KEY"] not in proc.stdout + proc.stderr
            assert proc.returncode == expected, (proc.returncode, expected)
            return json.loads(proc.stdout)

        def run_local():
            import selectors
            child = subprocess.Popen(command + ["install", REPO, "--publisher-workspace", workspace,
                                                "--json"], cwd=root, env=env, text=True,
                                     stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                     stderr=subprocess.PIPE, start_new_session=True)
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(child.stdout, selectors.EVENT_READ)
                    assert selector.select(150), "workspace install did not report readiness"
                report = json.loads(child.stdout.readline())
                assert report["status"] == "serving" and report["workspace"] == workspace
                assert report["package"] == DIGEST and report["remembered"] is False
                address = urlsplit(report["url"])
                assert address.hostname.endswith(".localhost")
                connection = http.client.HTTPConnection("127.0.0.1", address.port, timeout=5)
                try:
                    connection.request("GET", "/", headers={"Host": address.netloc})
                    response = connection.getresponse()
                    assert response.status == 200 and b"<h1>One App Example</h1>" in response.read()
                finally:
                    connection.close()
            finally:
                if child.poll() is None:
                    os.killpg(child.pid, signal.SIGINT)
                child.communicate(timeout=10)

        def signers(action, **fields):
            return api("/v1/actions/app-document.signers." + action, {"input": {
                "workspace_id": workspace, "fingerprint": KEY_SHA256, **fields}})["changed"]

        refused()
        assert signers("add", public_key=pem.read_text("ascii"), name="Example publisher",
                       valid_from="2025-01-01T00:00:00Z", valid_until="2099-01-01T00:00:00Z")
        latest = verify()
        assert latest["status"] == "verified" and latest["workspace"] == workspace
        assert latest["publisherFingerprint"] == KEY_SHA256 and latest["package"] == DIGEST
        assert latest["tag"] == TAG and latest["repository"] == REPO
        assert latest["attachment"] == "sha256:433cc4636a193dd8d365760864e2171230ea2cf241e746539cedb5f4678f0d09"
        assert verify("--digest", DIGEST, repo=REPO + "/releases/tag/" + TAG) == latest
        bad = verify("--digest", "sha256:" + "0" * 64, expected=2)
        assert "differs from the requested digest" in bad["reason"]
        assert install("--dry-run")["status"] == "verified"
        assert not (root / ".ever" / "apps").exists()
        saved = install("--no-run", "--digest", DIGEST)
        assert saved["status"] == "installed" and saved["workspace"] == workspace
        assert saved["attachment"] == latest["attachment"] and saved["remembered"] is False
        run_local()
        library = root / ".ever" / "apps"
        assert not list(library.rglob("publisher.pem"))

        def independent(*extra):
            result = subprocess.run(command + ["install", REPO, "--release-file", saved["releaseFile"],
                                               "--no-run", "--json", *extra], cwd=root, env=env,
                                    stdin=subprocess.DEVNULL, capture_output=True, timeout=30, check=True)
            assert json.loads(result.stdout)["remembered"]

        # Give the local library its own approval, then prove a workspace run
        # neither rewrites the local selection nor falls back to it after withdrawal.
        independent("--publisher-key", str(pem), "--remember-publisher")
        def state():
            return {p: (p.stat().st_mtime_ns, hashlib.sha256(p.read_bytes()).digest())
                    for p in library.rglob("*") if p.is_file()}
        before = state()
        assert install("--no-run")["remembered"] is False
        assert state() == before
        assert signers("withdraw")
        refused()
        denied = install("--no-run", expected=2)
        assert "workspace verification refused" in denied["reason"]
        assert state() == before
        independent()
        print("Public workspace verification refused before approval and after withdrawal. Both approved checks matched.")
        print("Workspace-selected one-time install, launch, HTTP and refusal after withdrawal passed.")

    with tempfile.TemporaryDirectory(prefix="one-publishers-") as home:
        suite["exercise"](home, binary, router, task=scenario)


def source_check(binary, router):
    """Use the ordinary Git host reader and an isolated One workspace."""
    suite = runpy.run_path(str(Path(__file__).with_name("test-app-link-server.py")))

    def scenario(root, env, origin, binary, router):
        api = suite["browser_owner"](origin)
        api("/v1/teams", {"name": "App source"})
        key = api("/v1/account/api-keys", {"name": "source preview"})["key"]
        env.update(ONE_URL=origin, ONE_API_KEY=key)
        command = [str(router), "one"] if router else [str(binary)]
        result = subprocess.run(command + ["deploy", REPO, "--plan", "--json"],
                                cwd=root, env=env, stdin=subprocess.DEVNULL,
                                capture_output=True, timeout=100, text=True)
        assert key not in result.stdout + result.stderr
        answer = json.loads(result.stdout or "{}")
        assert result.returncode == 1 and "detection" in answer, (
            result.returncode, answer.get("ending"), result.stderr[:240])
        detected = answer["detection"]
        assert detected["source"]["repo"] == "ever-co/one-app-example"
        assert detected["source"]["visibility"] == "public"
        app = detected["app_document"]
        assert app["detected"] == ["app", "v2", "static"] and not app["public_default"]
        assert app["digest"] == "sha256:b21474bd745c1e7bc274b895dcc337aa11d14d70005bd2d407c69cf2e0d6e886"
        assert detected["read"]["files"] == 1 and detected["builder"] is None
        plan = answer["plan"]
        assert plan["blocked"] and not answer["deploys"] and plan["operations"] == []
        assert plan["source"]["app_document"] == app
        print("Public App source checked at", detected["source"]["commit"], "without a generic build.")

    with tempfile.TemporaryDirectory(prefix="one-app-source-") as home:
        suite["exercise"](home, binary, router, task=scenario, public_reader=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("publisher_key", type=Path, help="Public PEM for the v1.0.0 example")
    parser.add_argument("--router", type=Path)
    parser.add_argument("--prove-offline", action="store_true", help="Reopen the saved example with only loopback (Linux and Bubblewrap)")
    parser.add_argument("--workspace", action="store_true", help="Also check the public release against an isolated One and PostgreSQL")
    parser.add_argument("--source", action="store_true", help="Also inspect the source through a temporary One server and the public GitHub API")
    args = parser.parse_args()
    if args.prove_offline and not sys.platform.startswith("linux"):
        parser.error("--prove-offline requires Linux and Bubblewrap")
    with tempfile.TemporaryDirectory(prefix="one-live-example-") as home:
        exercise(home, args.binary.resolve(), args.router and args.router.resolve(), args.publisher_key.resolve(),
                 offline=args.prove_offline)
    if args.workspace:
        workspace_check(args.binary.resolve(), args.router and args.router.resolve(), args.publisher_key.resolve())
    if args.source:
        source_check(args.binary.resolve(), args.router and args.router.resolve())
