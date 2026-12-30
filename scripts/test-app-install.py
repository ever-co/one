"""Black-box smoke test. Pass a built ever-one and optionally the ever router. No external API."""
import argparse
import http.client
import http.server
import threading
import json
import os
from pathlib import Path
import signal
import subprocess
import tempfile
from urllib.parse import urlsplit


def check_deploy_plan(root, repo, invoke):
    """The ordinary One controller is the only destination of a signed container plan."""
    requests = []

    class Target(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            requests.append((self.path, body, self.headers.get("Authorization")))
            if self.path == "/v1/deploy-flow/detect":
                reply = {"flow": "dfl_fixture", "detection": {"kind": "image"}}
            elif self.path == "/v1/deploy-flow/plans":
                reply = {"plan_hash": "0123456789abcdef", "blocked": False, "findings": [],
                         "operations": [{"op": "deploy", "seq": 1, "subject": "paper"}], "skipped": []}
            else:
                self.send_error(400)
                return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(reply).encode())

    image = "registry.example.com/acme/paper@sha256:" + "a"*64
    with http.server.HTTPServer(("127.0.0.1", 0), Target) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            for access in ("members", "public"):
                (root / "paper/.works/works.yml").write_text(
                    "version: 2\nkind: app\nname: paper\nspec:\n  appSpecVersion: 2\n"
                    "  runtime:\n    form: container\n  access:\n    default: " + access + "\n")
                filename = access + ".json"
                invoke("app", "pack", "--dir", "paper", "--repository", repo, "--tag", "v2.0.0",
                       "--key", "publisher.der", "--commit", "a"*40, "--image", image, "--out", filename)
                result = json.loads(invoke("install", repo, "--release-file", filename,
                    "--publisher-key", "publisher.pem", "--target", "tgt_fixture", "--dry-run", "--json",
                    extra={"ONE_API_KEY": "fixture-only", "ONE_URL": f"http://127.0.0.1:{server.server_port}"},
                    expected=0 if access == "public" else 2))
                if access == "members":
                    assert not requests and result["status"] == "refused"
                else:
                    assert result["deploys"] and result["plan"]["plan_hash"] == "0123456789abcdef"
            assert requests == [
                ("/v1/deploy-flow/detect", {"repository": image, "target": "tgt_fixture",
                                            "surface": "cli"}, "Bearer fixture-only"),
                ("/v1/deploy-flow/plans", {"flow": "dfl_fixture", "name": "paper",
                                           "database": "none", "push": False}, "Bearer fixture-only"),
            ]
        finally:
            server.shutdown()
            thread.join(timeout=3)


def exercise(root, binary, router):
    repo = "https://github.com/acme/paper"
    command = [str(router), "one"] if router else [str(binary)]
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TEMP", "TMP") if k in os.environ}
    env.update(HOME=str(root), USERPROFILE=str(root), PATH=str(binary.parent) + os.pathsep + env["PATH"])

    def invoke(*args, expected=0, extra=None):
        completed = subprocess.run(
            command + list(args), env={**env, **(extra or {})}, cwd=root,
            capture_output=True, text=True, timeout=30, check=False,
        )
        assert completed.returncode == expected, (args[0], completed.returncode, completed.stderr)
        return completed.stdout

    invoke("app", "new", "paper", "--no-git")
    invoke("app", "new", "paper", "--no-git", expected=2)
    invoke("app", "check", "paper/.works/works.yml", "--json")
    invoke("app", "keygen", "--out", "publisher.der")
    packed = json.loads(invoke("app", "pack", "--dir", "paper", "--repository", repo, "--tag", "v1.0.0",
                              "--key", "publisher.der", "--commit", "0123456789abcdef0123456789abcdef01234567",
                              "--json"))
    attachment = "ever-app-release.json"
    selected = ["--publisher-key", "publisher.pem"]
    options = ["--release-file", attachment, "--dry-run", "--json"]
    missing = json.loads(invoke("install", repo, *options, expected=6))
    assert missing["status"] == "approval_required"
    dry = json.loads(invoke("install", repo, *options, *selected))
    assert dry["status"] == "verified" and dry["name"] == "paper"
    proposal = dry["review"]
    assert proposal["previous"] is None and proposal["target"] == "local"
    assert proposal["package"] == dry["package"] and proposal["tag"] == dry["tag"]
    assert proposal["attachment"] == packed["attachment"]
    assert proposal["publisher"] == "sha256:" + dry["publisherFingerprint"]
    assert not proposal["expandedRights"] and not proposal["tools"]
    assert proposal["rights"] and all(item["change"] == "same" for item in proposal["rights"])
    text = invoke("install", repo, "--release-file", attachment, "--dry-run", *selected)
    assert "Requested permissions" in text and "members" in text
    verified = json.loads(invoke("app", "verify", repo, *selected, "--digest", dry["package"], "--json"))
    assert verified["status"] == "verified" and verified["package"] == packed["package"] == dry["package"]
    assert verified["attachment"] == packed["attachment"] and verified["size"] == packed["size"]
    tagged = repo + "/releases/tag/v1.0.0"
    invoke("install", tagged, *options, *selected, "--digest", dry["package"])
    for other in (repo + "-other", repo + "/releases/tag/v2.0.0", "https://user@github.com/acme/paper"):
        invoke("install", other, *options, *selected, expected=2)
    invoke("install", repo, *options, *selected, "--digest", "sha256:" + "0"*64, expected=2)
    data = json.loads((root / attachment).read_bytes())
    data["blobs"][0]["bytes"] = "bm90IHRoZSBzaWduZWQgYXBw"
    (root / "damaged.json").write_text(json.dumps(data))
    invoke("install", repo, "--release-file", "damaged.json", *selected, expected=2)
    damaged = json.loads(invoke("install", repo, "--release-file", "damaged.json", "--dry-run",
                                 "--json", *selected, expected=2))
    assert damaged["status"] == "refused" and "review" not in damaged
    for verb in ["verify", "publish"]:
        refused = json.loads(invoke("app", verb, repo, "--release-file", "damaged.json",
                                   *selected, "--json", expected=2))
        assert refused["status"] == "refused"
    assert not (root / ".ever" / "apps").exists(), "inspection changed the installation profile"

    assert json.loads(invoke("app", "list", "--json")) == {"apps": [], "unverified": 0}
    assert not (root / ".ever" / "apps").exists()

    def start(file, *trust, selector=None):
        args = (["app", "run", selector, "--json", *trust] if selector else
                ["install", repo, "--release-file", str(file), "--json", *trust])
        proc = subprocess.Popen(
            command + args,
            env=env,
            cwd=root, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            start_new_session=True,
        )
        try:
            line = proc.stdout.readline()
            assert line, "installer did not report readiness"
            ready = json.loads(line)
            assert ready["status"] == "serving" and ready["package"] == dry["package"]
            url = urlsplit(ready["url"])
            assert url.hostname.endswith(".localhost")

            def fetch(path, host=url.netloc):
                connection = http.client.HTTPConnection("127.0.0.1", url.port, timeout=5)
                try:
                    connection.request("GET", path, headers={"Host": host})
                    response = connection.getresponse()
                    return response.status, response.read()
                finally:
                    connection.close()

            assert fetch("/") == (200, (root / "paper/public/index.html").read_bytes())
            assert fetch("/health.json?probe=1") == (200, (root / "paper/public/health.json").read_bytes())
            assert fetch("/ever-app.css")[0] == 200
            assert fetch("/", "foreign.invalid")[0] == 404
            assert ready["gateway"] == "local"
            for path in ("/.works/works.yml", "/missing"):
                assert fetch(path)[0] == 404
            for path in ("/../publisher.der", "/%2e%2e/publisher.der"):
                assert fetch(path)[0] == 400
            saved = Path(ready["releaseFile"])
            assert saved.read_bytes() == (root / attachment).read_bytes()
            return saved
        finally:
            if proc.poll() is None:
                if os.name == "posix":
                    os.killpg(proc.pid, signal.SIGINT)
                else:
                    proc.terminate()
            proc.communicate(timeout=10)

    saved = json.loads(invoke("install", repo, "--release-file", attachment, *selected, "--no-run", "--json"))
    assert saved["status"] == "installed" and not saved["remembered"] and "url" not in saved
    assert json.loads(invoke("app", "list", "--json"))["apps"] == []
    invoke("app", "run", "paper", "--json", expected=2)
    cached = start(attachment, *selected, "--remember-publisher")
    invoke("install", repo + "-other", *options, expected=6)
    assert start(cached) == cached
    listed = json.loads(invoke("app", "list", "--json"))
    assert len(listed["apps"]) == 1 and listed["unverified"] == 0
    assert listed["apps"][0]["package"] == packed["package"] and listed["apps"][0]["repository"] == repo
    assert start(None, "--digest", dry["package"], selector="paper") == cached
    assert start(None, selector=tagged) == cached
    invoke("app", "run", repo + "/releases/tag/v2.0.0", "--json", expected=2)
    invoke("app", "run", "paper", "--digest", "sha256:" + "0"*64, "--json", expected=2)
    # Even a trusted publisher cannot silently redirect an installed tag to different content.
    invoke("app", "pack", "--dir", "paper", "--repository", repo, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "b"*40, "--out", "moved.json")
    moved = json.loads(invoke("install", repo, "--release-file", "moved.json", "--dry-run", "--json", expected=2))
    assert "review" not in moved
    invoke("install", repo, "--release-file", "moved.json", "--no-run", expected=2)
    assert json.loads(invoke("app", "list", "--json")) == listed
    # Retain version-specific receipts even when installation selects another tag.
    first = dry["package"]
    next_release = json.loads(invoke("app", "pack", "--dir", "paper", "--repository", repo,
        "--tag", "v1.1.0", "--key", "publisher.der", "--commit", "c"*40,
        "--out", "upgrade.json", "--json"))
    update = ["app", "update", "paper", "--release-file", "upgrade.json", "--json"]
    preview = json.loads(invoke(*update))
    assert preview["previousTag"] == "v1.0.0" and preview["tag"] == "v1.1.0"
    assert preview["review"]["previous"]["package"] == first
    assert preview["review"]["previousRightsHash"] == preview["review"]["rightsHash"]
    assert not preview["review"]["expandedRights"]
    # Show proposed rights against the same verified release in both read-only entry points.
    manifest = root / "paper/.works/works.yml"
    original = manifest.read_bytes()
    try:
        manifest.write_bytes(original + b"\n  access: { default: public }\n")
        invoke("app", "pack", "--dir", "paper", "--repository", repo, "--tag", "v1.2.0",
               "--key", "publisher.der", "--commit", "d"*40, "--out", "wider.json")
    finally:
        manifest.write_bytes(original)
    proposed = ["--release-file", "wider.json", "--json"]
    change = json.loads(invoke("app", "update", "paper", *proposed))["review"]
    assert change == json.loads(invoke("install", repo, "--dry-run", *proposed))["review"]
    assert change["expandedRights"] and change["rightsHash"] != change["previousRightsHash"]
    assert any(line["change"] == "wider" and line["right"]["name"] == "public"
               and line["before"][0]["name"] == "members" for line in change["rights"])
    assert json.loads(invoke("app", "list", "--json")) == listed
    invoke(*update, "--digest", first, expected=2)
    invoke(*update, "--tag", "v2.0.0", "--digest", next_release["package"], expected=2)
    assert json.loads(invoke("app", "list", "--json")) == listed
    installed = json.loads(invoke(*update, "--tag", "v1.1.0", "--digest", next_release["package"]))
    assert installed["status"] == "selected"
    versions = json.loads(invoke("app", "versions", "paper", "--json"))
    assert versions["unverified"] == 0
    assert [(v["tag"], v["current"]) for v in versions["versions"]] == [
        ("v1.0.0", False), ("v1.1.0", True)]
    rollback = ["app", "rollback", "paper", "--tag", "v1.0.0"]
    invoke(*rollback, "--digest", "sha256:" + "0"*64, "--json", expected=2)
    invoke("app", "rollback", repo, "--tag", "missing", "--digest", first, expected=2)
    invoke("app", "rollback", repo, "--tag", "../x", "--digest", first, expected=2)
    preview = json.loads(invoke(*rollback, "--digest", first, "--json", "--dry-run"))
    assert preview["previousTag"] == "v1.1.0" and preview["status"] == "verified"
    assert json.loads(invoke("app", "versions", repo, "--json")) == versions
    for _ in range(2):
        restored = json.loads(invoke(*rollback, "--digest", first, "--json"))
        assert restored["status"] == "selected" and restored["tag"] == "v1.0.0"
    assert start(None, selector=repo) == cached
    # Retiring a local app neither exports implicit secrets nor allows silent reactivation.
    archive = ["app", "archive", "paper", "--json"]
    restore = ["app", "restore", repo, "--json"]
    history = json.loads(invoke("app", "versions", repo, "--json"))
    original = (cached.parent / "current.json").read_bytes()
    assert json.loads(invoke(*archive))["package"] == first
    invoke(*archive, "--digest", next_release["package"], expected=2)
    assert (cached.parent / "current.json").read_bytes() == original
    assert json.loads(invoke(*archive, "--digest", first))["status"] == "archived"
    assert json.loads(invoke("app", "list", "--json")) == {"apps": [], "unverified": 0}
    archived = json.loads(invoke("app", "list", "--archived", "--json"))
    assert [app["status"] for app in archived["apps"]] == ["archived"]
    for args in [["app", "run", "paper", "--json"], ["app", "run", tagged, "--json"],
                 update, [*rollback, "--digest", first], ["install", repo, "--release-file", attachment, "--no-run"],
                 [*archive, "--digest", first], [*restore, "--digest", next_release["package"]]]:
        invoke(*args, expected=2)
    export = ["app", "export", repo, "--out", "backup.json", "--json"]
    invoke(*export, expected=2)
    invoke(*export, "--archived", "--digest", next_release["package"], expected=2)
    assert not (root / "backup.json").exists()
    exported = json.loads(invoke(*export, "--archived", "--digest", first))
    assert exported["attachment"] == packed["attachment"]
    assert (root / "backup.json").read_bytes() == (root / attachment).read_bytes()
    invoke(*export, "--archived", expected=2)
    isolated = root / "clean"
    isolated.mkdir()
    imported = json.loads(invoke("install", tagged, "--release-file", "backup.json", *selected,
                                 "--no-run", "--json", extra={"HOME":str(isolated), "USERPROFILE":str(isolated)}))
    assert imported["package"] == first and not imported["remembered"]
    assert json.loads(invoke(*restore))["status"] == "verified"
    assert json.loads(invoke("app", "list", "--archived", "--json")) == archived
    assert json.loads(invoke(*restore, "--digest", first))["status"] == "restored"
    assert (cached.parent / "current.json").read_bytes() == original
    assert json.loads(invoke("app", "versions", repo, "--json")) == history
    assert start(None, selector="paper") == cached
    # Damage to older files leaves the working release in place.
    Path(installed["releaseFile"]).write_bytes((root / "damaged.json").read_bytes())
    invoke("app", "rollback", repo, "--tag", "v1.1.0", "--digest",
           next_release["package"], "--json", expected=2)
    retained = json.loads(invoke("app", "versions", repo, "--json", expected=2))
    assert retained["unverified"] == 1 and len(retained["versions"]) == 1
    assert json.loads(invoke("app", "list", "--json")) == listed
    # Two independent repositories may use the same App name.
    other = "https://github.com/other/paper"
    invoke("app", "pack", "--dir", "paper", "--repository", other, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a"*40, "--out", "other.json")
    invoke("install", other, "--release-file", "other.json", "--remember-publisher", *selected, "--no-run")
    assert len(json.loads(invoke("app", "list", "--json"))["apps"]) == 2
    invoke("app", "run", "paper", "--json", expected=2)
    assert start(None, selector=repo) == cached
    invoke("app", "archive", "paper", "--digest", first, expected=2)
    # Corrupted content must never be relaunched or silently treated as a good entry.
    cached.write_bytes((root / "damaged.json").read_bytes())
    invoke("app", "archive", repo, "--digest", first, expected=2)
    invoke("app", "export", repo, "--out", "bad.json", expected=2)
    assert not (root / "bad.json").exists()
    invoke("app", "run", repo, "--json", expected=2)
    listed = json.loads(invoke("app", "list", "--json", expected=2))
    assert listed["unverified"] == 1 and len(listed["apps"]) == 1
    assert listed["apps"][0]["repository"] == other
    check_deploy_plan(root, repo, invoke)
    print("App author, signed install, refusal, private HTTP, offline list/run, archive/export/restore, duplicate names, damage refusal and target plan passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-app-install-") as directory:
        exercise(Path(directory), args.binary.resolve(), args.router and args.router.resolve())
