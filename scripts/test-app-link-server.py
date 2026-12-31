"""Exercise folder link/upload/status on a fresh PostgreSQL and loopback One server.

Requires a non-root POSIX account, PostgreSQL tools (initdb and pg_ctl), git and zstd.
The server uses the test compute target and builder adapters, never host containers.
"""
import argparse
import http.cookiejar
import io
import json
import os
from pathlib import Path
import socket
import subprocess
import tarfile
import tempfile
import time
from urllib.error import HTTPError
from urllib.parse import parse_qs, quote, urlsplit
from urllib.request import build_opener, HTTPCookieProcessor, ProxyHandler, Request


def wait_for(fn, timeout=30):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = fn()
        if value:
            return value
        time.sleep(0.2)
    raise RuntimeError("Timed out waiting for " + fn.__name__)


def exercise(directory, binary, router, *, task=None, public_reader=False):
    root = Path(directory)
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        bind = "127.0.0.1:" + str(sock.getsockname()[1])
    origin = "http://" + bind
    env = {k: os.environ[k] for k in ("PATH", "LD_LIBRARY_PATH") if k in os.environ}
    env.update(HOME=directory, TMPDIR=directory, USERPROFILE=directory,
               PATH=str(binary.parent) + os.pathsep + env["PATH"])

    def run(*cmd):
        return subprocess.run(cmd, cwd=root, env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=60, check=True)

    db = root / "pg"
    run("initdb", "-D", db, "-U", "onesmoke", "-A", "trust", "--locale=C",
        "--encoding=UTF8", "--no-sync")
    run("pg_ctl", "-D", db, "-o", f"-h '' -k {root} -F", "-l", root / "pg.log", "-w", "start")
    try:
        # Only a private Unix socket, never the default PG socket, and no TCP listener.
        plugins = {
            "mail": {"capture": True, "transport": "log"},
            "storage-fs": {"root": str(root / "storage")},
            "renderer-zero": {"enabled": False}, "integrations": {"enabled": False},
            "builder-fake": {"enabled": True}, "deploy-fake": {"enabled": True, "fake_builder": False, "delay_ms": 20},
            "registry-fake": {"enabled": True}, "payments-fake": {"enabled": True},
        }
        if public_reader:
            plugins["vcs-github"] = {"public_read": True}
        srv = {**env, "ONE_BIND": bind, "ONE_PUBLIC_URL": origin,
               "DATABASE_URL": "postgres://onesmoke@localhost/postgres?host=" + quote(directory, safe=""),
               "ONE_PLUGIN_CONFIG": json.dumps(plugins), "RUST_LOG": "error",
               "ONE_SEAL_KEYS": run(binary, "keygen").stdout.decode().strip()}
        with tempfile.TemporaryFile(dir=root) as log:
            server = subprocess.Popen([binary, "serve", "--with-worker"], cwd=root,
                                      stdin=subprocess.DEVNULL, env=srv, stdout=log, stderr=log)
            try:
                def listening():
                    if server.poll() is not None:
                        raise RuntimeError("One did not start")
                    try:
                        socket.create_connection(("127.0.0.1", int(bind.split(":")[1])), 1).close()
                        return True
                    except OSError:
                        return False
                wait_for(listening, 60)
                if any(p["id"] == "app-gateway" for p in json.loads(run(binary, "plugins").stdout)):
                    try:
                        with build_opener(ProxyHandler({})).open(
                                origin + "/v1/app-gateway/link/policy?after=0", timeout=10):
                            raise AssertionError("Anonymous gateway policy request succeeded")
                    except HTTPError as exc:
                        assert exc.code == 401, ("Unsigned policy request", exc.code)
                    print("Gateway control route rejected unsigned policy request.")
                (task or scenario)(root, env, origin, binary, router)
            finally:
                server.terminate()
                try:
                    server.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    server.kill()
                    server.wait(timeout=5)
    finally:
        run("pg_ctl", "-D", db, "-m", "fast", "-w", "stop")


def browser_owner(origin):
    """Sign in through the isolated test mailbox on this server."""
    cookies = http.cookiejar.CookieJar()
    browser = build_opener(ProxyHandler({}), HTTPCookieProcessor(cookies))

    def api(path, body=None, method=None):
        headers = {"Content-Type": "application/json"}
        for cookie in cookies:
            if cookie.name == "one_csrf":
                headers["x-one-csrf"] = cookie.value
        req = Request(origin + path, json.dumps(body).encode() if body is not None else None,
                      headers, method=method)
        try:
            with browser.open(req, timeout=10) as response:
                return json.loads(response.read() or "null")
        except HTTPError as exc:
            raise RuntimeError(f"Local {path} returned {exc.code}") from None

    email = "owner@example.test"
    api("/v1/auth/email", {"email": email})

    def test_mail():
        return api("/v1/mail/captured?to=" + email + "&limit=1")

    link = wait_for(test_mail)[0]["link"]
    api("/v1/auth/verify", {"token": parse_qs(urlsplit(link).query)["token"][0]})
    return api


def scenario(root, env, origin, binary, router):
    api = browser_owner(origin)
    api("/v1/teams", {"name": "Link Test"})
    project = api("/v1/projects", {"name": "link-test", "kind": "app"})
    env.update(ONE_URL=origin, ONE_API_KEY=api("/v1/account/api-keys", {"name": "link CLI"})["key"])
    print("Loopback server, test mailbox, workspace and project ready.")
    target = api("/v1/compute/targets", {"kind": "fake", "name": "test-node"})
    api("/v1/registry/registries", {
        "name": "Main", "provider": "fake", "flavour": "generic",
        "endpoint": "registry.builds.test", "namespace": "acme", "default_push": True,
    })
    spec = {"build": {"strategy": "static", "output_dir": "public"}, "source": {"kind": "none"},
            "deploy": {"rollout": {"verify_seconds": 2}}}
    created = api("/v1/resources", {"project": project["slug"], "environment": "development",
                                   "kind": "app", "name": "paper", "spec": spec,
                                   "placement": {"target": target["id"]}})
    rid = created["id"]
    assert created["spec"] == spec and created["placement"]["target"] == target["id"]
    command = [str(router), "one"] if router else [str(binary)]
    app = root / "paper"
    subprocess.run(command + ["app", "new", "paper", "--no-git"], cwd=root, env=env,
                   capture_output=True, check=True, timeout=25)
    subprocess.run(["git", "init", "-q", "--template=", "-b", "main"], cwd=app, env=env,
                   check=True, timeout=10)

    def invoke(*args, expected=0):
        proc = subprocess.run(command + list(args) + ["--json"], cwd=app, env=env,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=330, text=True)
        doc = json.loads(proc.stdout or "{}")
        assert proc.returncode == expected, (args[0], proc.returncode, expected, doc.get("state"), doc.get("reason"))
        return doc

    # The server resolves membership. An empty group must never select the test
    # target implicitly, even on a workspace with just one compute target.
    group = api("/v1/compute/server-groups/west", {"selector": "zone=west"}, method="PUT")
    assert group["servers"] == []
    assert invoke("app", "targets", "--server-group", "west") == {"serverGroup": "west", "targets": []}
    assert invoke("app", "targets")["targets"] == []
    assert invoke("status", expected=1)["state"] == "unlinked"
    assert invoke("deploy", "--plan", expected=6)["state"] == "unlinked"
    assert invoke("link", rid, expected=6)["state"] == "approval_required"
    doc = app / ".works/works.yml"
    private = doc.read_text()
    doc.write_text(private + "  access:\n    default: public\n")
    absent = invoke("deploy", "--app-project", project["slug"], "--server-group", "west", "--plan", expected=2)
    assert "no healthy workspace node" in absent["reason"]
    print("Real workspace server group and empty fleet checks passed.")
    if os.name == "posix":
        from app_terminal import deploy
        replies = [("Enter cancels", "new"), ("Number", "1")]
        menu = deploy(command, app, env, replies, 2)
        assert project["slug"] in menu and "no healthy matching workspace targets" in menu
        assert target["id"] not in menu and not (app / ".ever/link.json").exists()
        declined = deploy(command, app, env, [("Enter cancels", rid), ("[y/N]", "n")], 6)
        assert "approval_required" in declined
        assert not api("/v1/sources/resources/" + rid + "/uploads")["uploads"]
        print("Real terminal project selection, hidden test target and declined existing link deploy passed.")
    assert invoke("link", rid)["state"] == "linked"
    assert env["ONE_API_KEY"] not in (app / ".ever/link.json").read_text()
    first = invoke("status", expected=1)
    assert not first["ready"]
    empty = invoke("status", "--all", expected=1)
    assert empty["attention"] >= 1 and not empty["limited"]
    assert any(item["resource"] == rid and not item["ready"] for item in empty["apps"])
    (app / ".env").write_text("private fixture")
    (app / ".ever/secrets.env").write_text("private fixture")
    (app / "unrelated.txt").write_text("unrelated fixture")
    plan = invoke("deploy", "--plan")
    assert plan["state"] == "planned" and plan["files"] == 3
    assert invoke("deploy", expected=6)["state"] == "approval_required"
    uploads = f"/v1/sources/resources/{rid}/uploads"
    assert not api(uploads)["uploads"]
    def snapshot():
        return {name: (app / name).read_bytes() for name in (
            ".works/works.yml", "public/index.html", "public/health.json", "public/ever-app.css"
        )}

    def verify_source(generation, expected, count):
        current = api(f"/v1/resources/{rid}")
        assert current["generation"] == generation
        assert current["placement"]["target"] == target["id"]
        assert current["spec"]["build"] == spec["build"]
        source = current["spec"]["source"]
        assert source["kind"] == "upload"
        rows = api(uploads)["uploads"]
        assert len(rows) == count
        entry = next(item for item in rows if item["id"] == source["upload_id"])
        assert entry["resource"] == rid and entry["status"] == "ready"
        assert entry["via"] == "direct" and entry["entries"] == 4 and entry["stripped"] is None
        name = entry["id"].lower() + ".tar.zst"
        files = list((root / "storage").rglob(name))
        assert len(files) == 1
        decoded = subprocess.run(["zstd", "-d", "-q", "-c", files[0]], env=env,
                                 capture_output=True, check=True, timeout=10)
        with tarfile.open(fileobj=io.BytesIO(decoded.stdout)) as archive:
            members = archive.getmembers()
            assert sorted(m.name for m in members) == sorted(expected)
            for member in members:
                assert member.isfile()
                assert archive.extractfile(member).read() == expected[member.name]

    def verify_ready(report, count):
        current = api(f"/v1/resources/{rid}")
        state = invoke("status")
        assert report["ready"] and state["ready"]
        assert state["generation"] == report["generation"] == current["generation"]
        assert state["observedGeneration"] == current["observed_generation"] == current["generation"]
        assert state["state"] == current["status"]["phase"] == "running"
        assert state["release"] == report["release"] == current["current_release_id"]
        workspace = invoke("status", "--all")
        listed = next(item for item in workspace["apps"] if item["resource"] == rid)
        assert not listed["needsAttention"] and listed["projectSlug"] == project["slug"]
        for item in (listed, state):
            assert item["lastDeployment"] == report["deployment"] and item["lastState"] == "ready"
            assert item["lastRelease"] == report["release"] and item["lastBuild"] == report["build"]
            assert env["ONE_API_KEY"] not in json.dumps(item)
        builds = invoke("builds", "list", "--resource", rid)["builds"]
        assert len(builds) == count
        build = api("/v1/builds/" + report["build"])
        assert build["status"] == "succeeded" and build["source"]["kind"] == "upload"
        assert build["source"]["upload_id"] == current["spec"]["source"]["upload_id"]
        deployments = invoke("deployments", "list", "--resource", rid)["items"]
        assert len(deployments) == count
        deployment = invoke("deployments", "get", report["deployment"])
        assert deployment["releaseId"] == report["release"] and deployment["status"] == "ready"
        assert deployment["buildId"] == report["build"]

    expected = snapshot()
    pushed = invoke("deploy", "--yes")
    assert pushed["state"] == "ready" and pushed["content"] == plan["content"]
    assert pushed["generation"] == created["generation"] + 1
    assert invoke("deploy", "--yes")["state"] == "unchanged"
    verify_source(pushed["generation"], expected, 1)
    verify_ready(pushed, 1)
    print("Linked upload passed. Checked four files in real storage, build, release and test target status.")

    # A release for the same resource carries separately approved publisher trust.
    repo = "https://github.com/acme/paper"

    def author(*args):
        subprocess.run(command + ["app", *args], cwd=root, env=env, check=True,
                       stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, timeout=25)

    def sign(name):
        author("pack", "--dir", "paper", "--repository", repo, "--tag", "v1.0.0",
               "--key", "publisher.der", "--commit", "a" * 40, "--out", name)

    author("keygen", "--out", "publisher.der")
    public = doc.read_text()
    doc.write_text(private)
    sign("private.json")
    doc.write_text(public)
    (app / "public/index.html").write_text("Signed static publication\n")
    expected = snapshot()
    sign("public.json")
    (app / "public/index.html").write_text("local edits after signing")
    signed = ["install", repo, "--resource", rid, "--publisher-key", "publisher.pem",
              "--release-file"]
    folder = app
    app = root
    assert invoke(*signed, "private.json", "--dry-run", expected=2)["status"] == "refused"
    signed.append("public.json")
    release = invoke(*signed, "--dry-run")
    assert release["status"] == "planned" and release["target"] == target["id"]
    assert release["content"] != plan["content"] and release["package"].startswith("sha256:")
    assert release["repository"] == repo and len(release["publisherFingerprint"]) == 64
    assert invoke(*signed, expected=6)["status"] == "approval_required"
    wrong = ["--approve-plan", "sha256:" + ("a" * 64)]
    assert invoke(*signed, *wrong, expected=2)["status"] == "refused"
    assert len(api(uploads)["uploads"]) == 1
    approved = ["--approve-plan", release["planHash"]]
    accepted = invoke(*signed, *approved)
    assert accepted["status"] == "ready"
    assert invoke(*signed, *approved)["status"] == "unchanged"
    assert not (root / ".ever/link.json").exists()
    assert len(api(uploads)["uploads"]) == 2
    app = folder
    assert accepted["generation"] == pushed["generation"] + 1
    verify_source(accepted["generation"], expected, 2)
    verify_ready(accepted, 2)
    print("Signed upload passed. Verified approval, refusal, signed bytes and idempotency.")
    print("Real One build and deployment controllers reached ready twice with test executors.")

    # A new release can also request a resource in an existing development project.
    app = root
    other = api("/v1/projects", {"name": "new-destination", "kind": "app"})
    options = ["install", repo, "--publisher-key", "publisher.pem", "--release-file", "public.json",
               "--project", other["slug"], "--target", target["id"]]
    invalid = options.copy()
    invalid[invalid.index("public.json")] = "private.json"
    assert invoke(*invalid, "--dry-run", expected=2)["status"] == "refused"
    auto = invoke(*options, "--dry-run")
    assert auto["status"] == "planned" and auto["environment"] == "development"
    assert auto["create"]["placement"]["target"] == target["id"]
    assert auto["create"]["spec"]["processes"][0]["ports"][0]["port"] == 8080
    assert auto["create"]["spec"]["processes"][0]["probes"] == {
        "port": "http", "readiness": "/"}
    assert invoke(*options, *wrong, expected=2)["status"] == "refused"
    assert invoke(*options, expected=6)["status"] == "approval_required"
    def placed():
        return invoke("resources", "list", "--project", other["slug"], "--env", "development")
    assert placed() == []
    approval = ["--approve-plan", auto["planHash"]]
    created = invoke(*options, *approval)
    assert created["status"] == "ready" and created["ready"]
    assert created["target"] == target["id"] and created["environment"] == "development"
    rows = placed()
    assert len(rows) == 1 and rows[0]["id"] == created["resource"]
    assert rows[0]["current_release_id"] == created["release"]
    assert rows[0]["observed_generation"] == created["generation"]
    replay = invoke(*options, *approval)
    assert replay["status"] == "unchanged" and replay["deployment"] == created["deployment"]
    assert len(placed()) == 1
    print("New public development resource, reviewed plan, rollout and repeat passed.")

    # A new local App can create its own development destination without Git or a publisher.
    fresh = api("/v1/projects", {"name": "local-destination", "kind": "app"})
    subprocess.run(command + ["app", "new", "notebook", "--public", "--no-git"],
                   cwd=root, env=env, capture_output=True, check=True, timeout=25)
    app = root / "notebook"
    first_args = ["deploy", "--app-project", fresh["slug"], "--target", target["id"]]
    proposed = invoke(*first_args, "--plan")
    assert proposed["source"] == "folder" and proposed["state"] == "planned"
    assert proposed["name"] == "notebook" and proposed["files"] == 3
    assert proposed["target"] == target["id"] and proposed["environment"] == "development"
    assert invoke(*first_args, expected=6)["state"] == "approval_required"
    index = app / "public/index.html"
    index.write_text(index.read_text() + "\n<!-- reviewed edit -->\n")
    stale = ["--approve-plan", proposed["planHash"]]
    assert invoke(*first_args, *stale, expected=2)["state"] == "error"
    assert not (app / ".ever").exists()
    assert invoke("resources", "list", "--project", fresh["slug"], "--env", "development") == []
    reviewed = invoke(*first_args, "--plan")
    assert reviewed["planHash"] != proposed["planHash"]
    exact = ["--approve-plan", reviewed["planHash"]]
    actual = invoke(*first_args, *exact)
    assert actual["state"] == "ready" and actual["ready"]
    saved_link = (app / ".ever/link.json").read_text()
    assert env["ONE_API_KEY"] not in saved_link
    assert json.loads(saved_link)["resource"] == actual["resource"]
    assert invoke("status")["ready"]
    retry = invoke("deploy", "--yes")
    assert retry["state"] == "unchanged" and retry["deployment"] == actual["deployment"]
    assert invoke(*first_args, *exact)["state"] == "unchanged"
    assert len(invoke("resources", "list", "--project", fresh["slug"], "--env", "development")) == 1
    assert len(api("/v1/sources/resources/" + actual["resource"] + "/uploads")["uploads"]) == 1
    print("First public folder deploy, changed-file refusal, automatic link and reuse passed.")
    app = root
    workspace = invoke("status", "--all")
    assert workspace["count"] == 3 and not workspace["attention"] and not workspace["limited"]
    assert [row["projectSlug"] for row in workspace["apps"]] == sorted(
        [project["slug"], other["slug"], fresh["slug"]])
    assert {row["resource"]: row["lastDeployment"] for row in workspace["apps"]} == {
        rid: accepted["deployment"], created["resource"]: created["deployment"],
        actual["resource"]: actual["deployment"]}
    assert all(row["ready"] and row["lastRelease"] == row["release"] for row in workspace["apps"])
    print("Workspace status matched all three projects and their exact current deployments.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-link-") as home:
        exercise(home, args.binary.resolve(), args.router and args.router.resolve())
