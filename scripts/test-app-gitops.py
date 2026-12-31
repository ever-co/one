#!/usr/bin/env python3
"""Exercise a signed install via the real router, One server and selected target.

Uses a new socket-only PostgreSQL cluster and a loopback-only Bubblewrap sandbox.
An offline guest can run either the GitOps proposal or a linked node agent.
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from urllib.parse import quote

TEST = "e2e::kubernetes::install::signed_release_install"
NODE_TEST = "e2e::link::app_install::signed_release_install"


def client():
    root = Path.cwd()
    if (root != Path.home() or not str(root).startswith("/tmp/one-gitops-")
            or not re.fullmatch(r"http://127\.0\.0\.1:[0-9]+", os.environ["ONE_URL"])):
        raise ValueError("The test client runs only in its temporary loopback sandbox")
    project, target = os.environ["ONE_TEST_PROJECT"], os.environ["ONE_TEST_TARGET"]
    repository = "https://github.com/acme/paper"
    command = ["ever", "one"]
    author_env = {k: os.environ[k] for k in ("PATH", "HOME", "TMPDIR")}

    def author(*args):
        subprocess.run(command + ["app", *args], env=author_env, capture_output=True,
                       check=True, timeout=30)

    def invoke(*args, expected=0, cwd=None):
        proc = subprocess.run(command + [*args, "--json"], cwd=cwd, capture_output=True,
                              timeout=330, text=True)
        doc = json.loads(proc.stdout or "{}")
        if proc.returncode != expected:
            if args[0] == "install" and "select a healthy workspace" in doc.get("reason", ""):
                print("The CLI refused an unhealthy or unavailable workspace target.", flush=True)
            if args[0] == "install" and os.environ.get("ONE_TEST_NODE"):
                rows = resources()
                if rows:
                    row = rows[0]
                    print("Last resource phase", row.get("status", {}).get("phase"),
                          "generation observed", row.get("generation") == row.get("observed_generation"),
                          flush=True)
            if args[0] == "install" and doc.get("deployment"):
                row = invoke("deployments", "get", doc["deployment"])
                print("Unexpected install response, last deployment state", row.get("status"), flush=True)
            raise RuntimeError((args[0], proc.returncode, expected, doc.get("status")))
        return doc

    def resources():
        return invoke("resources", "list", "--project", project, "--env", "development")

    author("new", "paper", "--public", "--no-git")
    author("keygen", "--out", "publisher.der")
    author("pack", "--dir", "paper", "--repository", repository, "--tag", "v1.0.0",
           "--key", "publisher.der", "--commit", "a" * 40, "--out", "public.json")
    node = os.environ.get("ONE_TEST_NODE")
    destination = ["--target", target]
    if node == "group":
        rows = invoke("app", "targets", "--server-group", "guests")
        assert rows["serverGroup"] == "guests" and len(rows["targets"]) == 1
        member = rows["targets"][0]
        assert member["id"] == target and member["kind"] == "node"
        destination = ["--server-group", "guests"]
        print("The server group selected the linked node without an explicit target ID.", flush=True)
    reports = ["app", "targets", "--report", target]
    if node == "group":
        reports.extend(["--server-group", "guests"])
    description = invoke(*reports)
    assert description["kind"] == ("node" if node else "kubernetes")
    assert description["x-ever-one"]["delivery"] == ("node" if node else "gitops")
    assert description["privateNetwork"] is False and description["needs"] == {}
    Path("target.json").write_text(json.dumps(description))
    result = invoke("app", "check", "paper/.works/works.yml", "--target-report", "target.json")
    assert result["valid"] and result["form"] == "static"
    print("Verified the signed App source against the healthy workspace target report.", flush=True)
    install = ["install", repository, "--publisher-key", "publisher.pem", "--release-file",
               "public.json", "--project", project, *destination]
    plan = invoke(*install, "--dry-run")
    assert plan["status"] == "planned" and plan["environment"] == "development"
    assert plan["create"]["placement"]["target"] == target
    spec = plan["create"]["spec"]
    port = spec["processes"][0]["ports"][0]
    if node:
        assert plan["targetKind"] == "node"
        assert port["expose"] == "public" and port["port"] == 8080
        assert spec["routes"] == [{"name": "web", "process": "web", "port": "http"}]
        if node == "group":
            assert plan["serverGroup"] == "guests"
            assert plan["create"]["placement"]["constraints"] == {"group": "guests"}
    else:
        assert port["expose"] == "internal" and not spec["routes"]
    assert invoke(*install, expected=6)["status"] == "approval_required"
    assert invoke(*install, "--approve-plan", "sha256:" + "0" * 64, expected=2)["status"] == "refused"
    assert resources() == []
    print("Signed release preview and approval refusals passed. No resources created.", flush=True)

    if (root / "test-interactive-folder").exists():
        from app_terminal import deploy
        # The controller owns one App project in this isolated workspace.
        targets = invoke("app", "targets", *([] if node != "group" else destination))["targets"]
        choice, = [i for i, t in enumerate(targets, 1) if t["id"] == target]
        steps = [("Enter cancels", "new guests" if node == "group" else "new"),
                 ("Number", "1"), ("Number", str(choice))]
        folder = root / "paper"
        declined = deploy(command, folder, os.environ, [*steps, ("[y/N]", "n")], 6)
        assert "planHash" in declined and project in declined and target in declined
        assert ("public HTTP" if node else "cluster internal") in declined
        assert resources() == [] and not (folder / ".ever/link.json").exists()
        confirmed = deploy(command, folder, os.environ, [*steps, ("[y/N]", "yes")], 0, timeout=330)
        result = invoke("deploy", "--yes", cwd=folder)
        assert result["state"] == "unchanged" and result["ready"]
        assert result["deployment"] in confirmed and result["release"] in confirmed
        assert result["target"] == target and result["environment"] == "development"
        if node == "group":
            assert result["serverGroup"] == "guests"
        print("Verified terminal selection, declined plan, confirmed first folder deployment and linked replay.", flush=True)
    else:
        approval = ["--approve-plan", plan["planHash"]]
        result = invoke(*install, *approval)
        assert result["status"] == "ready" and result["ready"]
        assert result["target"] == target and result["environment"] == "development"
        replay = invoke(*install, *approval)
        assert replay["status"] == "unchanged" and replay["deployment"] == result["deployment"]
    rows = resources()
    assert len(rows) == 1 and rows[0]["id"] == result["resource"]
    assert rows[0]["current_release_id"] == result["release"]
    assert rows[0]["observed_generation"] == result["generation"]
    assert len(invoke("builds", "list", "--resource", result["resource"])["builds"]) == 1
    deployment = invoke("deployments", "get", result["deployment"])
    assert deployment["releaseId"] == result["release"] and deployment["status"] == "ready"
    assert deployment["buildId"] == result["build"]
    assert deployment["target"] == target
    report = {key: result[key] for key in ("release", "resource", "build")}
    if node:
        report["selector"] = node
    Path("report.json").write_text(json.dumps(report))
    print("One release and build reached ready on the selected target. Repeat was unchanged.")


def check_guest(directory, release, digest, built=False):
    items = json.loads((directory / "result.json").read_text())
    objects = {row["kind"]: row for row in items}
    assert len(items) == 3 and set(objects) == {"Deployment", "ReplicaSet", "Pod"}
    deployment = objects["Deployment"]
    assert deployment["metadata"]["labels"]["one.ever.co/release"] == release
    expected = deployment["spec"]["template"]["spec"]["containers"][0]["image"]
    assert expected.endswith("@" + digest)
    for child, parent in (("Pod", "ReplicaSet"), ("ReplicaSet", "Deployment")):
        refs = objects[child]["metadata"]["ownerReferences"]
        assert any(ref.get("controller") and ref["uid"] == objects[parent]["metadata"]["uid"]
                   for ref in refs)
        template = objects[parent]["spec"]["template"]
        assert template["spec"]["containers"][0]["image"] == expected
        assert objects[parent]["status"]["readyReplicas"] == 1
    pod = objects["Pod"]
    assert pod["spec"]["containers"][0]["image"] == expected
    assert pod["status"]["phase"] == "Running"
    assert pod["status"]["containerStatuses"][0]["ready"]
    if built:
        assert pod["status"]["containerStatuses"][0]["imageID"].endswith(digest)
        assert pod["status"]["containerStatuses"][0]["restartCount"] == 0
    print("The approved image and release match the running guest workload and owner chain.")


def check_node(directory, report, digest):
    observed = json.loads((directory / "node-result.json").read_text())
    assert observed["release"] == report["release"]
    assert observed["resource"] == report["resource"]
    assert observed["digest"] == digest and observed["registryPull"] is True
    public = directory / "context" / "public"
    expected = {p.name: hashlib.sha256(p.read_bytes()).hexdigest() for p in public.iterdir()}
    assert set(expected) == {"index.html", "health.json", "ever-app.css"}
    assert observed["http"] == expected
    print("The managed container matches the approved resource, release, pushed image and served bytes.")


def exercise(root, args):
    env = {k: os.environ[k] for k in ("PATH", "LD_LIBRARY_PATH") if k in os.environ}
    env.update(HOME=str(root), TMPDIR=str(root))
    # The test client runs with a clean environment. Pass the test mode in
    # the isolated fixture directory, separate from the App's source.
    if args.interactive_folder:
        (root / "test-interactive-folder").touch(exist_ok=False)
    # A concurrent build can replace a CLI during the rollout. Replay must
    # use the same placement rules that produced the approved plan.
    for name, binary in (("ever", args.router), ("ever-one", args.one)):
        shutil.copy(binary.resolve(strict=True), root / name)
    sandbox = ["bwrap", "--unshare-user", "--unshare-net", "--unshare-pid", "--die-with-parent",
               "--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev", "--bind", root, root]
    if args.build_in_guest and not args.exchange:
        raise ValueError("--build-in-guest requires a fresh --exchange directory")
    if args.node_group:
        if not args.node:
            raise ValueError("--node-group requires --node")
        env["ONE_TEST_NODE_GROUP"] = "1"
    if args.node:
        if not args.build_in_guest:
            raise ValueError("--node requires --build-in-guest and a private offline guest")
        env["ONE_TEST_NODE_RELAY"] = str(Path(__file__).with_name("test-app-node-link.py").resolve(strict=True))
    if args.exchange:
        directory = args.exchange.resolve(strict=True)
        if any((directory / name).exists() for name in
               ("request.json", "receipt.json", "proposal.json", "result.json", "node-result.json", "context")):
            raise ValueError("The offline guest requires a fresh exchange directory")
        sandbox.extend(["--bind", directory, directory])
        env["ONE_TEST_EXCHANGE"] = str(directory)
        if args.build_in_guest:
            if (directory / "digest.txt").exists() or (directory / "image-files").exists():
                raise ValueError("A fresh guest build cannot use a prebuilt App")
            env["ONE_TEST_GUEST_BUILD"] = str(directory)
        else:
            digest = (directory / "digest.txt").read_text().strip()
            if not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
                raise ValueError("Expected the offline guest image digest")
            shutil.copytree(directory / "image-files", root / "image-files")
            env["ONE_TEST_IMAGE"] = digest

    def postgres(*cmd):
        subprocess.run(cmd, cwd=root, env=env, stdin=subprocess.DEVNULL,
                       capture_output=True, timeout=60, check=True)

    binary = args.test_binary.resolve(strict=True)
    selected = NODE_TEST if args.node else TEST
    tests = subprocess.check_output([binary, "--list", "--ignored", "--exact", selected],
                                    cwd=root, env=env, text=True, timeout=15)
    if f"{selected}: test" not in tests:
        raise ValueError("Build the One server test executable with the default features first")
    db = root / "pg"
    postgres("initdb", "-D", db, "-U", "onesmoke", "-A", "trust", "--locale=C",
             "--encoding=UTF8", "--no-sync")
    postgres("pg_ctl", "-D", db, "-o", f"-h '' -k {root} -F -c max_connections=320",
             "-l", root / "pg.log", "-w", "start")
    try:
        test_env = dict(env, PATH=str(root) + os.pathsep + env["PATH"],
                        ONE_TEST_CLIENT=str(Path(__file__).resolve()), ONE_TEST_ROOT=str(root),
                        ONE_E2E_DB_ROLES="isolated", ONE_E2E_APPS_AT_ONCE="1",
                        ONE_DB_PLUGIN_MAX_CONNECTIONS="2",
                        DATABASE_URL="postgres://onesmoke@localhost/postgres?host=" + quote(str(root), safe=""))
        subprocess.run(sandbox + [binary, "--ignored", "--exact", selected, "--nocapture"],
                       cwd=root, env=test_env, stdin=subprocess.DEVNULL, check=True,
                       timeout=560 if args.node else 480)
        report = json.loads((root / "report.json").read_text())
        if args.exchange:
            if args.build_in_guest:
                receipt = json.loads((directory / "receipt.json").read_text())
                assert receipt["request"] == json.loads((directory / "request.json").read_text())
                assert receipt["request"]["build"] == report["build"]
                digest = receipt["digest"]
                assert re.fullmatch(r"sha256:[0-9a-f]{64}", digest)
            if args.node:
                assert report["selector"] == ("group" if args.node_group else "direct")
                check_node(directory, report, digest)
            else:
                check_guest(directory, report["release"], digest, args.build_in_guest)
    finally:
        postgres("pg_ctl", "-D", db, "-m", "fast", "-w", "stop")


if __name__ == "__main__":
    if not __debug__:
        raise RuntimeError("Run without Python optimization to preserve assertions")
    if sys.argv[1:] == ["--client"]:
        client()
    else:
        parser = argparse.ArgumentParser(description=__doc__)
        parser.add_argument("--test-binary", type=Path, required=True)
        parser.add_argument("--router", type=Path, required=True)
        parser.add_argument("--one", type=Path, required=True)
        parser.add_argument("--exchange", type=Path, help="fresh offline guest exchange directory")
        parser.add_argument("--interactive-folder", action="store_true",
                            help="after the signed plan checks, deploy via a real interactive folder prompt")
        parser.add_argument("--build-in-guest", action="store_true",
                            help="send the verified files and generated recipe to the guest executor")
        parser.add_argument("--node", action="store_true",
                            help="deploy to the offline guest's real node agent instead of GitOps")
        parser.add_argument("--node-group", action="store_true",
                            help="on a linked node, select through a new disposable server group")
        with tempfile.TemporaryDirectory(prefix="one-gitops-", dir="/tmp") as directory:
            exercise(Path(directory), parser.parse_args())
