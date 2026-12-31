"""Exercise signed publication, digest-only install and offline restart.
Run in a Linux network namespace with only loopback, with a Distribution 3
registry binary or Zot. No checkout, Docker daemon or login is needed.
"""
import argparse
import base64
from datetime import datetime, timedelta, timezone
import hashlib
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


def request(port, path, host="127.0.0.1"):
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=5)
    try:
        headers = {"Host": host}
        if path.startswith("/v2/"):
            headers["Accept"] = ("application/vnd.oci.image.manifest.v1+json, "
                                 "application/vnd.oci.image.index.v1+json")
        conn.request("GET", path, headers=headers)
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def start(root, registry, port, zot):
    config = root / "config.json"
    storage = str(root / "registry")
    if zot:
        settings = {"distSpecVersion": "1.1.1", "storage": {"rootDirectory": storage},
                    "http": {"address": "127.0.0.1", "port": str(port)}, "log": {"level": "error"}}
    else:
        settings = {"version": "0.1", "storage": {"filesystem": {"rootdirectory": storage}},
                    "http": {"addr": f"127.0.0.1:{port}"}, "log": {"level": "error"}}
    config.write_text(json.dumps(settings))
    process = subprocess.Popen([registry, "serve", config], cwd=root,
                               env=dict(HOME=str(root), PATH=os.environ["PATH"],
                                        OTEL_TRACES_EXPORTER="none"),
                               stdout=subprocess.DEVNULL)
    try:
        for _ in range(160):
            assert process.poll() is None, "registry exited before readiness"
            try:
                if request(port, "/v2/")[0] == 200:
                    return process
            except OSError:
                pass
            time.sleep(.1)
        raise AssertionError("registry did not become ready")
    except BaseException:
        process.terminate()
        process.wait(timeout=10)
        raise


def exercise(root, binary, registry, zot, router, recovery, deployment, private_cli):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    command = [router, "one"] if router else [binary]
    repo = "https://github.com/acme/paper"
    host = f"127.0.0.1:{port}"
    dest = f"{host}/acme/paper"
    author, consumer = root / "author", root / "consumer"
    author.mkdir()
    consumer.mkdir()
    env = dict(PATH=str(binary.parent) + os.pathsep + os.environ["PATH"],
               GH_TOKEN="must-stay-local", ONE_API_KEY="must-stay-local")

    def invoke(*args, home=author, refused=False):
        result = subprocess.run([*command, *args], env=dict(env, HOME=str(home)), cwd=home,
                                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=40)
        assert "must-stay-local" not in result.stdout + result.stderr
        assert (result.returncode == 2 if refused else result.returncode == 0), (
            args[:3], result.returncode, result.stdout[:512], result.stderr[:256])
        return json.loads(result.stdout) if "--json" in args and result.stdout else None

    invoke("app", "keygen", "--out", "publisher.der")
    invoke("app", "keygen", "--out", "other.der")
    invoke("app", "new", "paper", "--no-git")
    key = ["--publisher-key", author / "publisher.pem"]
    pack = ["app", "pack", "--dir", "paper", "--repository", repo, "--tag", "v1.0.0",
            "--key", "publisher.der", "--commit", "a" * 40, "--json"]
    packed = invoke(*pack)
    publish = ["app", "publish", repo, *key, "--registry", dest, "--json"]
    pull = ["--registry", dest, "--digest", packed["package"], "--json"]
    planned = invoke(*publish, "--dry-run", "--registry-grant-file", "never-opened")
    assert planned["status"] == "planned" and planned["registry"] == dest
    assert planned["attachment"] == packed["attachment"]
    pin = ["--signature-digest", planned["signatureDigest"]]
    invoke("install", repo, *key, "--registry", dest, "--dry-run", refused=True)
    for name in [dest + ":latest", "http://" + dest, "bad@" + dest, "name/only", host + "/a/../b"]:
        invoke("app", "publish", repo, *key, "--registry", name, "--dry-run", refused=True)
    server = start(root, registry, port, zot)
    try:
        for _ in range(2):
            result = invoke(*publish, "--yes")
            assert result["status"] == "published" and result["signatureDigest"] == pin[1]
            assert result["attachment"] == packed["attachment"]
        original = (author / "ever-app-release.json").read_bytes()
        manifest = base64.b64decode(json.loads(original)["manifest"])
        assert hashlib.sha256(manifest).hexdigest() == packed["package"][7:]
        assert request(port, "/v2/acme/paper/manifests/" + packed["package"]) == (200, manifest)
        report = invoke("app", "verify", repo, *pull, *key, home=consumer)
        assert report["signatureDigest"] == pin[1]
        invoke("app", "verify", repo, *pull, *key, "--require-records", home=consumer, refused=True)
        assert report["attachment"] == packed["attachment"] and report["package"] == packed["package"]
        grant = root / "grant.json"
        grant.touch(mode=0o600)
        verify = ["app", "verify", repo, *pull, *key, "--registry-grant-file", grant]

        def write_grant(registry=host, path="acme/paper", actions=("pull",), minutes=5):
            expiry = datetime.now(timezone.utc) + timedelta(minutes=minutes)
            grant.write_text(json.dumps({"registry": registry, "username": "fixture",
                "secret": {"kind": "token", "value": "must-stay-local"},
                "scopes": [{"repository": path, "actions": actions}], "expires_at": expiry.isoformat()}))

        for changes in (dict(registry="other.invalid"), dict(path="other/path"), dict(minutes=-1),
                        dict(minutes=90), dict(actions=("pull", "push"))):
            write_grant(**changes)
            invoke(*verify, home=consumer, refused=True)
        write_grant()
        invoke(*publish, "--yes", "--registry-grant-file", grant, refused=True)
        grant.chmod(0o644)
        invoke(*verify, home=consumer, refused=True)
        grant.chmod(0o600)
        assert invoke(*verify, home=consumer)["attachment"] == packed["attachment"]
        write_grant(actions=("pull", "push"))
        assert invoke(*publish, "--yes", "--registry-grant-file", grant)["signatureDigest"] == pin[1]
        for url in [repo + "-other", repo + "/releases/tag/v2.0.0"]:
            invoke("app", "verify", url, *pull, *key, refused=True, home=consumer)
        invoke("install", repo, *pull, "--publisher-key", author / "other.pem",
               "--dry-run", refused=True, home=consumer)
        invoke("install", repo, *pull, *key, "--signature-digest", "sha256:" + "0"*64,
               "--dry-run", refused=True, home=consumer)
        assert not (consumer / ".ever/apps").exists()
        check = invoke("install", repo, *pull, *key, "--dry-run", home=consumer)
        assert check["review"]["attachment"] == packed["attachment"]
        # Signing the same package again can yield another valid statement.
        # Neither publication may change the other's immutable reference.
        again = invoke(*pack, "--out", "second.json")
        assert again["package"] == packed["package"]
        other = invoke(*publish, "--release-file", "second.json", "--yes")
        if other["signatureDigest"] != pin[1]:
            refused = invoke("app", "verify", repo, *pull, *key, refused=True, home=consumer)
            assert "--signature-digest" in refused["reason"]
        digests = {pin[1], other["signatureDigest"]}
        path = ("/v2/acme/paper/referrers/" + packed["package"] if zot else
                "/v2/acme/paper/manifests/" + packed["package"].replace(":", "-"))
        status, content = request(port, path)
        assert status == 200
        listed = json.loads(content)["manifests"]
        assert {m["digest"] for m in listed} == digests and len(listed) == len(digests)
        installed = invoke("install", repo, *pull, *pin, *key, "--remember-publisher", "--no-run",
                           home=consumer)
        assert installed["package"] == packed["package"] and installed["attachment"] == packed["attachment"]
        assert installed["signatureDigest"] == pin[1]
        invoke("app", "export", "paper", "--out", "backup.json", home=consumer)
        assert (consumer / "backup.json").read_bytes() == original
        print("Signed registry publication, repeat, refusal, fresh install and exact export passed.")
        for template in ("worker", "web", "container"):
            args = []
            if template == "container":
                image = "registry.example.com/acme/service@sha256:" + "3" * 64
                document = author / template / ".works/works.yml"
                document.parent.mkdir(parents=True)
                document.write_text("version: 2\nkind: app\nname: service\nspec:\n  appSpecVersion: 2\n"
                                    "  runtime:\n    form: container\n  access:\n    default: members\n")
                args = ["--image", image]
            else:
                invoke("app", "new", template, "--no-git", "--template", template)
            filename = template + ".json"
            source = repo + "-" + template
            records = template + "-records.json"
            packed_other = invoke("app", "pack", "--dir", template, "--repository", source,
                                  "--tag", "v1.0.0", "--key", "publisher.der", "--out", filename,
                                  "--records-out", records, "--commit", "b"*40, *args, "--json")
            original_records = (author / records).read_bytes()
            assert "sha256:" + hashlib.sha256(original_records).hexdigest() == packed_other["recordsDigest"]
            offline = invoke("app", "verify", source, *key, "--json", "--release-file", filename,
                             "--records-file", records)
            assert offline["records"]["digest"] == packed_other["recordsDigest"]
            assert offline["records"]["provenance"]["commit"] == "b"*40
            assert offline["records"]["provenance"]["attachment"] == packed_other["attachment"]
            assert offline["records"]["provenance"]["package"] == packed_other["package"]
            assert [p["name"] for p in offline["records"]["parts"]][:2] == ["config", "spec"]
            options = [source, *key, "--registry", dest + "-" + template, "--json"]
            damaged = author / ("damaged-" + records)
            damaged.write_bytes(original_records.replace(b'"ever-one"', b'"altered"', 1))
            assert damaged.read_bytes() != original_records
            invoke("app", "publish", *options, "--yes", "--release-file", filename,
                   "--records-file", damaged, refused=True)
            published = invoke("app", "publish", *options, "--yes", "--release-file", filename,
                               "--records-file", records)
            assert published["attachment"] == packed_other["attachment"]
            assert published["records"] == offline["records"]
            if recovery and template == "container":
                context = dict(PATH=env["PATH"], HOME=str(consumer), EVER_TEST_REGISTRY=host,
                               EVER_TEST_SIGNATURE=published["signatureDigest"])
                if deployment:
                    context.update(DATABASE_URL=os.environ["DATABASE_URL"], EVER_TEST_APP_DEPLOYMENT="1")
                if private_cli:
                    context.update(EVER_TEST_APP_ROUTER=str(router))
                completed = subprocess.run(
                    [recovery, "--ignored", "--exact", "--nocapture",
                     "app_release::registry::restore::restore_registered_package"],
                    cwd=author, stdin=subprocess.DEVNULL, capture_output=True, text=True,
                    timeout=120 if deployment else 40, env=context)
                assert completed.returncode == 0 and "1 passed" in completed.stdout, (
                    completed.stdout[-1024:], completed.stderr[-3072:])
                if private_cli:
                    assert "private App CLI confirmed" in completed.stderr
                    print("Private App CLI plan, request and post-activation retry passed")
                if deployment:
                    assert "private App controller confirmed" in completed.stderr
                    print("Private App deployment, browser review and activation passed")
                print("Workspace recovery and publisher withdrawal passed")
            options.extend(["--digest", packed_other["package"]])
            fetched = invoke("app", "verify", *options, "--require-records",
                             "--records-out", records, home=consumer)
            assert fetched["attachment"] == published["attachment"]
            assert fetched["records"] == offline["records"]
            assert (consumer / records).read_bytes() == original_records
            invoke("app", "verify", *options, "--records-out", records, home=consumer, refused=True)
            assert (consumer / records).read_bytes() == original_records
            if template == "web":
                assert fetched["tools"] and fetched["migrations"]
                assert fetched["records"]["noticeCount"] == 2
                notices = json.loads(original_records)["notices"]
                assert {n["path"] for n in notices} == {"licenses.md", "worker-licenses.md"}
                for entry in notices:
                    text = (author / "web/public" / entry["path"]).read_text()
                    assert entry["text"] == text and "text" not in fetched["records"]
                    assert json.dumps(text) not in json.dumps(fetched)
                invoke("install", *options, "--dry-run", home=consumer, refused=True)
            if template == "container":
                assert fetched["image"] == image
                invoke("install", *options, "--dry-run", home=consumer, refused=True)
            print(template, "verified over the registry")
    finally:
        server.terminate()
        server.wait(timeout=15)

    launch = subprocess.Popen([*command, "app", "run", "paper", "--json"], cwd=consumer,
                              env=dict(env, HOME=str(consumer)), stdout=subprocess.PIPE,
                              text=True, start_new_session=True)
    try:
        receipt = json.loads(launch.stdout.readline())
        assert receipt["package"] == packed["package"]
        address = urlsplit(receipt["url"])
        expected = (author / "paper/public/index.html").read_bytes()
        assert request(address.port, "/", address.netloc) == (200, expected)
        print("After registry shutdown, the saved App served the original bytes over HTTP.")
    finally:
        if launch.poll() is None:
            os.killpg(launch.pid, signal.SIGINT)
        launch.communicate(timeout=10)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("registry", type=Path)
    parser.add_argument("--zot", action="store_true")
    parser.add_argument("--router", type=Path)
    parser.add_argument("--recovery", type=Path, help="compiled ever-one server test executable")
    parser.add_argument("--deployment", action="store_true", help="exercise the assembled private App controller")
    parser.add_argument("--private-cli", action="store_true", help="use the real router for private deployment")
    options = parser.parse_args()
    if options.private_cli:
        assert options.router and options.deployment
    if options.deployment:
        assert options.recovery and os.environ.get("DATABASE_URL") == "postgres://onesmoke@127.0.0.1/postgres"
    assert [line.split(":")[0].strip() for line in Path("/proc/net/dev").read_text().splitlines()[2:]] == ["lo"]
    with tempfile.TemporaryDirectory(prefix="oci-app-") as directory:
        exercise(Path(directory), options.binary.resolve(), options.registry.resolve(), options.zot,
                 options.router.resolve() if options.router else None,
                 options.recovery.resolve() if options.recovery else None, options.deployment, options.private_cli)
