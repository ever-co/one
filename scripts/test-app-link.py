"""Exercise One's linked folder commands and source upload API locally. Requires Git and zstd."""
import argparse
import datetime
import http.server
import io
import json
import os
from pathlib import Path
import subprocess
import tarfile
import tempfile
import threading

RESOURCE = "res_01ARZ3NDEKTSV4RRFFQ69G5FAV"
UPLOAD = "upl_01ARZ3NDEKTSV4RRFFQ69G5FAX"


def exercise(directory, binary, router):
    root = Path(directory)
    requests = []
    deployment = "dpl_01arz3ndektsv4rrffq69g5fax"
    release_id = "rel_01ARZ3NDEKTSV4RRFFQ69G5FAW"
    outcome = "ready"
    history = []
    workspace_apps = []
    archives = []
    resource = {
        "id": RESOURCE, "name": "paper", "project_id": "project-fixture",
        "environment_id": "env_fixture", "environment": "development", "kind": "app",
        "spec": {"build": {"strategy": "static", "output_dir": "public"}, "source": {"kind": "none"}},
        "placement": {"target": "tgt_fixture", "pool": "blue"},
        "generation": 4, "observed_generation": 4, "status": {"phase": "running"},
    }

    target = {"id": "tgt_fixture", "scope": "workspace", "kind": "gitops",
              "created_at": "2026-01-01T00:00:00Z", "health": "healthy",
              "config": {"repository": "acme/desired", "branch": "main", "layout": "flat"}}
    gitops = {**target["config"], "id": target["id"], "scope": "workspace", "host": "github",
              "connection": "conn_fixture", "path": "deploy", "controller": "flux",
              "auto_merge": False, "observer": "tgt_cluster"}
    now = datetime.datetime.now(datetime.timezone.utc)
    target["health_at"] = (now - datetime.timedelta(minutes=1)).isoformat()
    target["capabilities"] = {"protocols":{"tcp": True}, "arch":["x86_64"], "regions":["do-not-print"]}
    cluster = dict(target, id="tgt_cluster", kind="kubernetes",
                   health_at=(now - datetime.timedelta(hours=1)).isoformat(),
                   config={"private":"do-not-print"})
    change_after_read = []
    group = {"id": "grp_fixture", "name": "west", "selector": "zone=west",
             "policy": {}, "servers": ["srv_primary", "srv_other"]}
    extra_targets = []
    group_change = []

    class Control(http.server.BaseHTTPRequestHandler):
        def log_message(self, *_):
            pass

        def do_POST(self):
            assert self.headers["Authorization"] == "Bearer local-fixture"
            body = self.rfile.read(int(self.headers["Content-Length"]))
            requests.append(self.path)
            if self.path == f"/v1/sources/resources/{RESOURCE}/uploads":
                archives.append(body)
                result = {"id": UPLOAD, "resource": RESOURCE, "status": "checking"}
            else:
                data = json.loads(body)["input"]
                if self.path == "/v1/actions/resources.get":
                    assert data == {"resource": RESOURCE}
                    result = resource
                elif self.path == "/v1/actions/projects.list":
                    assert data == {}
                    result = [{"slug": "samples", "kind": "app"}, {"slug": "unrelated"}]
                elif self.path == "/v1/actions/deployments.list":
                    assert data["limit"] == 1
                    assert data["resource"] == RESOURCE or any(r["id"] == data["resource"] for r in workspace_apps)
                    result = {"items": history}
                elif self.path == "/v1/actions/projects.get":
                    assert data == {"slug": "samples"}
                    result = {"slug": "samples", "kind": "app"}
                elif self.path == "/v1/actions/resources.environments.list":
                    result = [{"name": "development", "kind": "development", "protected": False,
                               "id": "env_fixture", "project_id": "project-fixture"}]
                elif self.path == "/v1/actions/resources.list":
                    result = workspace_apps if data == {"project": "samples", "kind": "app", "limit": 500} else []
                elif self.path == "/v1/actions/compute.targets.list":
                    assert data == {"scope": "workspace"}
                    result = [target, *extra_targets]
                elif self.path == "/v1/actions/compute.server_groups.list":
                    assert data == {}
                    result = [dict(group)]
                    if group_change:
                        group.update(group_change.pop())
                elif self.path == "/v1/actions/compute.targets.get":
                    assert data in ({"target": "tgt_fixture"}, {"target":"tgt_cluster"})
                    result = cluster if data["target"] == "tgt_cluster" else target
                elif self.path == "/v1/actions/kubernetes.gitops_target":
                    assert data == {"target": "tgt_fixture"}
                    result = dict(gitops)
                    if change_after_read:
                        gitops.update(change_after_read.pop())
                elif self.path == "/v1/actions/sources.upload_get":
                    assert data == {"upload": UPLOAD}
                    result = {"id": UPLOAD, "status": "ready", "resource": RESOURCE, "stripped": None}
                elif self.path == "/v1/actions/resources.create":
                    assert data["name"] == "new-paper" and data["project"] == "samples"
                    assert data["placement"] == {"target": "tgt_fixture", "constraints": {"group": "west"}}
                    resource.clear()
                    resource.update(data, id=RESOURCE, project_id="project-fixture", environment_id="env_fixture",
                                    generation=1, observed_generation=0, status={"phase": "running"})
                    result = resource
                elif self.path == "/v1/actions/resources.update":
                    assert data["resource"] == RESOURCE and data["expected_generation"] == resource["generation"]
                    assert data["expected_generation"] == (1 if resource["name"] == "new-paper" else 4)
                    assert data["spec"]["source"] == {"kind": "upload", "upload_id": UPLOAD}
                    assert data["spec"]["build"] == resource["spec"]["build"]
                    resource.update(generation=resource["generation"] + 1, spec=data["spec"])
                    result = resource
                elif self.path == "/v1/actions/deployments.deploy":
                    expected = 2 if resource["name"] == "new-paper" else 5
                    assert data == {"resource": RESOURCE, "upload_id": UPLOAD, "expected_generation": expected}
                    result = {"deployment": deployment, "queued": True}
                elif self.path == "/v1/actions/deployments.get":
                    assert data == {"deployment": deployment}
                    if outcome == "ready":
                        resource.update(observed_generation=resource["generation"], current_release_id=release_id)
                    result = {"id": deployment, "status": outcome, "resourceId": RESOURCE,
                              "target": "tgt_fixture", "releaseId": release_id}
                else:
                    self.send_error(404)
                    return
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(json.dumps(result).encode())

    app = root / "paper"
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "TEMP", "TMP") if k in os.environ}
    env.update(HOME=directory, USERPROFILE=directory, PATH=str(binary.parent) + os.pathsep + env["PATH"])
    command = [str(router), "one"] if router else [str(binary)]
    subprocess.run(command + ["app", "new", "paper", "--no-git"], cwd=root, env=env, check=True)
    subprocess.run(["git", "init", "-q", "--template=", "-b", "main"], cwd=app, env=env, check=True)

    def invoke(*args, expected=0):
        proc = subprocess.run(command + list(args) + ["--json"], cwd=app, env=env,
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=25, text=True)
        assert proc.returncode == expected, (args, proc.returncode, proc.stderr, proc.stdout)
        return json.loads(proc.stdout)

    with http.server.HTTPServer(("127.0.0.1", 0), Control) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            env.update(ONE_URL=f"http://127.0.0.1:{server.server_port}", ONE_API_KEY="local-fixture")
            assert invoke("status", expected=1)["state"] == "unlinked"
            assert invoke("deploy", "--plan", expected=6)["state"] == "unlinked"
            assert not requests
            assert invoke("link", RESOURCE, expected=6)["state"] == "approval_required"
            assert not (app / ".ever/link.json").exists()
            doc = app / ".works/works.yml"
            private = doc.read_text()
            public = private + "  access:\n    default: public\n"
            doc.write_text(public)
            report = ["app", "targets", "--report", "tgt_fixture"]
            live = invoke(*report)
            assert live["kind"] == "kubernetes" and live["x-ever-one"]["delivery"] == "gitops"
            assert live["privateNetwork"] is False and live["needs"] == {}
            assert "do-not-print" not in str(live) and "conn_fixture" not in str(live)
            assert datetime.datetime.fromisoformat(live["checkedAt"].replace("Z","+00:00")) == now - datetime.timedelta(hours=1)
            (root / "workspace.json").write_text(json.dumps(live))
            assert invoke("app", "check", "--target-report", str(root / "workspace.json"))["valid"]
            for key, bad in [
                ("health", "unknown"), ("kind", "node"), ("scope", "platform"),
                ("health_at", (now - datetime.timedelta(days=2)).isoformat()),
                ("capabilities", {"protocols":{"tcp":True}}),
                ("capabilities", {"arch":["x86_64"]}),
            ]:
                previous = cluster[key]
                cluster[key] = bad
                assert invoke(*report, expected=2)["state"] == "error"
                cluster[key] = previous
            gitops["observer"] = None
            assert invoke(*report, expected=2)["state"] == "error"
            gitops["observer"] = "tgt_cluster"
            assert invoke(*report) == live
            print("Workspace report used the observer and refused stale, missing and incompatible compute.")
            gitops["layout"] = "fleet-v1"
            assert invoke("link", RESOURCE, expected=2)["state"] == "error"
            gitops["layout"] = "flat"
            target["config"]["branch"] = "mismatch"
            assert invoke("link", RESOURCE, expected=2)["state"] == "error"
            target["config"]["branch"] = "main"
            target["health"] = "unknown"
            assert invoke("link", RESOURCE, expected=2)["state"] == "error"
            target["health"] = "healthy"
            assert not (app / ".ever/link.json").exists()
            linked = invoke("link", RESOURCE)
            assert linked["state"] == "linked" and linked["targetKind"] == "gitops"
            assert linked["gitops"]["repository"] == "acme/desired" and not linked["gitops"]["autoMerge"]
            assert "conn_fixture" not in json.dumps(linked)
            gitops["observer"] = None
            assert invoke("deploy", "--yes", expected=2)["state"] == "error"
            gitops["observer"] = "tgt_cluster"
            assert "local-fixture" not in (app / ".ever/link.json").read_text()
            assert not invoke("status", expected=1)["ready"]
            resource["current_release_id"] = "rel_missing"
            assert not invoke("status", expected=1)["ready"]
            resource["current_release_id"] = release_id
            assert invoke("status")["ready"]
            assert invoke("status", "--all")["count"] == 0
            workspace_apps.extend(dict(resource, id=f"res_{i:026d}", name=f"app-{i}") for i in range(500))
            large = invoke("status", "--all", expected=1)
            assert large["count"] == 500 and large["limited"] and not large["attention"]
            workspace_apps[:] = [resource]
            assert invoke("status", "--all")["apps"][0]["history"] == "empty"
            history.append({"id": deployment, "status": "error", "resourceId": RESOURCE,
                            "releaseId": None, "env": "development", "projectId": "project-fixture",
                            "message": "untrusted-detail", "url": "https://private.invalid"})
            state = invoke("status", expected=1)
            assert state["ready"] and state["needsAttention"] and state["lastState"] == "error"
            assert state["lastRelease"] is None and state["release"] == release_id
            assert "untrusted-detail" not in json.dumps(state) and "private.invalid" not in json.dumps(state)
            resource["spec"]["routes"] = [{"hosts": ["paper.example.org", "*.test", "bad/test"]}]
            workspace = invoke("status", "--all", expected=1)
            assert workspace["count"] == workspace["attention"] == 1
            assert workspace["apps"][0]["configuredHosts"] == ["paper.example.org"]
            assert workspace["next"] == "ever one deployments get " + deployment
            resource["spec"].pop("routes")
            history[0]["resourceId"] = "res_other"
            assert invoke("status", "--all", expected=2)["state"] == "error"
            history[0].update(resourceId=RESOURCE, status="ready", releaseId=release_id)
            assert invoke("status", "--all")["attention"] == 0
            history.clear()
            resource["status"]["phase"] = "degraded"
            assert not invoke("status", expected=1)["ready"]
            resource["status"]["phase"] = "running"
            doc.write_text(private)
            assert invoke("deploy", "--yes", expected=6)["state"] == "approval_required"
            doc.write_text(public)
            other = root / "other"
            other.mkdir()
            env.update(HOME=str(other), USERPROFILE=str(other))
            assert invoke("deploy", "--yes", expected=2)["state"] == "error"
            env.update(HOME=directory, USERPROFILE=directory)
            (app / ".env").write_text("private fixture")
            (app / "unrelated.txt").write_text("not shipped")
            (app / ".ever/secrets.env").write_text("private fixture")
            plan = invoke("deploy", "--plan")
            assert plan["state"] == "planned" and plan["files"] == 3
            assert invoke("deploy", expected=6)["state"] == "approval_required"
            assert not archives
            actual = invoke("deploy", "--yes")
            assert actual["state"] == "ready" and actual["content"] == plan["content"]
            assert actual["release"] == release_id and actual["deployment"] == deployment
            resource["observed_generation"] = 4
            lagging = invoke("status", expected=1)
            assert lagging["generation"] == 5 and not lagging["ready"]
            assert lagging["observedGeneration"] == 4 and lagging["state"] == "running"
            resource["observed_generation"] = 5
            assert invoke("status")["ready"]
            assert invoke("deploy", "--yes")["state"] == "unchanged"
            outcome = "waiting_approval"
            assert invoke("deploy", "--yes", expected=6)["state"] == outcome
            outcome = "error"
            assert invoke("deploy", "--yes", expected=1)["state"] == outcome
            outcome = "ready"
            assert requests.count("/v1/actions/deployments.deploy") == 1
            resource["placement"]["pool"] = "other"
            assert invoke("deploy", "--yes", expected=2)["state"] == "error"
            assert len(archives) == 1 and requests.count("/v1/actions/resources.update") == 1
            tar = subprocess.run(["zstd", "-d", "-q", "-c"], input=archives[0], capture_output=True, check=True)
            with tarfile.open(fileobj=io.BytesIO(tar.stdout)) as uploaded:
                names = uploaded.getnames()
                assert sorted(names) == [".works/works.yml", "public/ever-app.css",
                                         "public/health.json", "public/index.html"]
                for name in names:
                    assert uploaded.extractfile(name).read() == (app / name).read_bytes()
            print("Link, plan, approval, upload, status, idempotency, changed placement and file selection passed.")

            # Signed installations never consult or change a folder link.
            resource["placement"]["pool"] = "blue"
            resource.update(generation=4, observed_generation=4)
            resource["spec"]["source"] = {"kind": "none"}
            repo = "https://github.com/acme/paper"

            def author(*args):
                subprocess.run(command + ["app", *args], cwd=root, env=env, check=True,
                               stdout=subprocess.DEVNULL, timeout=25)

            def sign(name):
                author("pack", "--dir", "paper", "--repository", repo, "--tag", "v1.0.0",
                       "--key", "publisher.der", "--commit", "a" * 40, "--out", name)

            author("keygen", "--out", "publisher.der")
            doc.write_text(private)
            sign("private.json")
            doc.write_text(public)
            sign("public.json")
            signed = ["install", repo, "--resource", RESOURCE, "--publisher-key", "publisher.pem",
                      "--release-file"]
            app = root
            before = len(requests)
            assert invoke(*signed, "private.json", "--dry-run", expected=2)["status"] == "refused"
            assert len(requests) == before
            signed.append("public.json")
            new_app = [*signed[:2], "--project", "samples", "--target", "tgt_fixture", *signed[4:]]
            for kind in ("gitops", "kubernetes", "node"):
                target["kind"] = kind
                current = invoke(*report)
                assert current["kind"] == ("node" if kind == "node" else "kubernetes")
                assert current["x-ever-one"]["delivery"] == kind
                planned = invoke(*new_app, "--dry-run")
                spec = planned["create"]["spec"]
                port = spec["processes"][0]["ports"][0]
                assert spec["processes"][0]["probes"] == {
                    "port": "http", "readiness": "/"}
                if kind == "node":
                    assert port["expose"] == "public" and len(spec["routes"]) == 1
                else:
                    assert port["expose"] == "internal" and not spec["routes"]
                    assert planned["exposure"] == "cluster internal on port 8080"
            original = dict(target)
            target.update(name="primary", config={"server_id": "srv_primary", "path": "hidden"})
            by_group = [*signed[:2], "--project", "samples", "--server-group", "west", *signed[4:]]
            extra = dict(target, id="tgt_other", name="other", config={"server_id": "srv_other"})
            extra_targets.extend([dict(extra, health="unknown"), dict(extra, scope="platform")])
            scoped = invoke(*report, "--server-group", "west")
            assert scoped["kind"] == "node" and "srv_primary" not in str(scoped)
            members = group["servers"]
            group["servers"] = ["srv_other"]
            assert invoke(*report, "--server-group", "west", expected=2)["state"] == "error"
            group["servers"] = members
            assert invoke(*report, "--server-group", "west") == scoped
            choices = invoke("app", "targets", "--server-group", "west")
            assert choices == {"serverGroup": "west",
                               "targets": [{"id": "tgt_fixture", "name": "primary", "kind": "node"}]}
            planned = invoke(*by_group, "--dry-run")
            assert planned["target"] == "tgt_fixture" and planned["serverGroup"] == "west"
            assert planned["create"]["placement"] == {
                "target": "tgt_fixture", "constraints": {"group": "west"}}
            assert "hidden" not in str(planned) and "srv_primary" not in str(planned)
            extra_targets.append(extra)
            assert invoke(*by_group, "--dry-run", expected=2)["status"] == "refused"
            explicit = [*by_group, "--target", "tgt_fixture"]
            pinned = invoke(*explicit, "--dry-run")
            group["selector"] = "region=west"
            assert invoke(*explicit, "--approve-plan", pinned["planHash"], expected=2)["status"] == "refused"
            group["selector"] = "zone=west"
            group_change.append({"servers": ["srv_other"]})
            assert invoke(*explicit, "--approve-plan", pinned["planHash"], expected=2)["status"] == "refused"
            assert invoke(*explicit, "--dry-run", expected=2)["status"] == "refused"
            assert "/v1/actions/resources.create" not in requests
            extra_targets.clear()
            target.clear()
            target.update(original, kind="gitops")
            print("Server group selection, visibility, ambiguity and drift checks passed.")
            for hosts in ([], ["*.example.test"], [""]):
                resource["spec"]["routes"] = [{"hosts": hosts}]
                assert invoke(*signed, "--dry-run", expected=2)["status"] == "refused"
            resource["spec"]["routes"] = [{"hosts": ["paper.example.test"]}]
            assert "paper.example.test" in invoke(*signed, "--dry-run")["exposure"]
            resource["spec"].pop("routes")
            print("Cluster internal default, scoped ingress and node route checks passed.")
            release = invoke(*signed, "--dry-run")
            assert release["status"] == "planned" and release["target"] == "tgt_fixture"
            assert release["content"] == plan["content"] and release["package"].startswith("sha256:")
            assert release["repository"] == repo and len(release["publisherFingerprint"]) == 64
            assert not (root / ".ever/apps").exists()
            assert invoke(*signed, expected=6)["status"] == "approval_required"
            approved = ["--approve-plan", release["planHash"]]
            assert release["gitops"] == linked["gitops"]
            change_after_read.append({"auto_merge": True})
            assert invoke(*signed, *approved, expected=2)["status"] == "refused"
            assert gitops["auto_merge"] and len(archives) == 1
            changed = invoke(*signed, "--dry-run")
            assert changed["gitops"]["autoMerge"] and changed["planHash"] != release["planHash"]
            assert invoke(*signed, *approved, expected=2)["status"] == "refused"
            gitops["auto_merge"] = False
            gitops["connection"] = "conn_new"
            assert invoke(*signed, *approved, expected=2)["status"] == "refused"
            gitops["connection"] = "conn_fixture"
            print("GitOps layout, target health, observer, branch, merge and connection pinning passed.")
            resource["placement"]["pool"] = "green"
            assert invoke(*signed, *approved, expected=2)["status"] == "refused"
            resource["placement"]["pool"] = "blue"
            resource["generation"] = 6
            assert invoke(*signed, *approved, expected=2)["status"] == "refused"
            resource["generation"] = 4
            resource["environment"] = "production"
            assert invoke(*signed, "--dry-run", expected=6)["status"] == "approval_required"
            resource["environment"] = "development"
            assert len(archives) == 1
            doc.write_text(private)
            (root / "paper/public/index.html").write_text("local edits after signing")
            assert invoke(*signed, *approved)["status"] == "ready"
            assert invoke(*signed, *approved)["status"] == "unchanged"
            gitops["auto_merge"] = True
            assert invoke(*signed, *approved, expected=2)["status"] == "refused"
            assert invoke(*signed, "--dry-run")["status"] == "planned"
            assert len(archives) == 2 and archives[1] == archives[0]
            assert requests.count("/v1/actions/deployments.deploy") == 2
            assert not (root / ".ever/link.json").exists()
            print("Signed release approval, policy checks, exact bytes and repeat installs passed.")

            if os.name == "posix":
                from app_terminal import deploy
                author("new", "new-paper", "--public", "--no-git")
                app = root / "new-paper"
                target.update(name="primary", kind="node", config={"server_id": "srv_primary", "path": "hidden"})
                group["servers"] = members
                extra_targets.extend([dict(extra, health="unknown"), dict(extra, scope="platform")])
                step = "Enter cancels"
                start = [(step, "new west"), (step, "1"), (step, "1")]
                assert "Existing One resource" in deploy(command, app, env, [(step, "")], 6)
                assert "App project" in deploy(command, app, env, start[:1] + [(step, "")], 6)
                assert "Deployment target" in deploy(command, app, env, start[:2] + [(step, "")], 6)
                assert "choose a number" in deploy(command, app, env, start[:2] + [(step, "2")], 2)
                review = deploy(command, app, env, start + [("[y/N]", "n")], 6)
                assert all(x in review for x in ["primary", "samples", "development", "public HTTP", "west", "planHash"])
                assert not any(x in review for x in ["srv_primary", "hidden", "unrelated", "tgt_other"])
                target.update(kind="kubernetes", config={"provider":"hidden"})
                cluster_plan = deploy(command, app, env, [(step, "new"), *start[1:], ("[y/N]", "n")], 6)
                assert "cluster internal" in cluster_plan and "hidden" not in cluster_plan
                target.update(kind="node", config={"server_id":"srv_primary"})
                assert not (app / ".ever/link.json").exists()
                assert "/v1/actions/resources.create" not in requests and len(archives) == 2
                placed = deploy(command, app, env, start + [("[y/N]", "yes")], 0)
                assert "ready" in placed and release_id in placed
                assert invoke("deploy", "--yes")["state"] == "unchanged"
                assert requests.count("/v1/actions/resources.create") == 1
                assert requests.count("/v1/actions/deployments.deploy") == 3 and len(archives) == 3
                print("Interactive folder deployment, cancellation, cluster plan, group selection and reuse passed.")
        finally:
            server.shutdown()
            thread.join(timeout=3)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-link-app-") as home:
        exercise(home, args.binary.resolve(), args.router and args.router.resolve())
