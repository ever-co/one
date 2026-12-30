"""Offline local and saved target comparisons through the public App CLI."""
import argparse
import datetime
import json
import os
from pathlib import Path
import subprocess
import tempfile


def exercise(home, binary, runtime, router):
    command = [str(router), "one"] if router else [str(binary)]
    settings = dict(PATH=str(binary.parent) + os.pathsep + os.environ["PATH"], HOME=str(home))
    if runtime:
        settings["ONE_APP_WORKERD"] = str(runtime)

    def invoke(*args, expected=0, env=None):
        p = subprocess.run([*command, "app", *args], env=env or settings, cwd=home, text=True,
                           timeout=40, stdin=subprocess.DEVNULL, capture_output=True)
        assert "hidden-marker" not in p.stdout + p.stderr
        assert p.returncode == expected, (p.returncode, p.stdout[:300], p.stderr[:300])
        return p.stdout

    invoke("new", "paper", "--no-git")
    static = "paper/.works/works.yml"
    assert json.loads(invoke("check", static, "--local", "--json"))["form"] == "static"
    invoke("new", "notebook", "--template", "worker", "--no-git")
    path = home / "notebook/.works/works.yml"
    doc = path.read_text() + """  needs:
    - name: private-notes
      type: keyValue
      consistency: strong
"""
    path.write_text(doc)

    def check(*args, expected=0, env=None):
        return json.loads(invoke("check", str(path), *args, "--json", expected=expected, env=env))

    assert check() == {"valid": True, "issues": [], "version": 2}
    local = check("--local")
    assert local["valid"] and local["form"] == "worker"
    assert local["needs"][0]["kind"] == "keyValue"
    report = local["localReport"]
    assert report["kind"] == "local" and report["privateNetwork"] is False
    assert "strong" in report["needs"]["keyValue"]["options"]["consistency"]
    assert not (home / ".ever/dev").exists()
    assert not (home / "notebook/.ever/gateway.lock").exists()
    unavailable = dict(settings, ONE_APP_WORKERD="relative")
    result = check("--local", expected=1, env=unavailable)
    assert "form_unavailable" in [issue["code"] for issue in result["issues"]]

    def save(name, value):
        (home / name).write_text(json.dumps(value))

    save("local.json", report)
    assert check("--target-report", "local.json")["valid"]
    base = {"target":"hidden-marker", "checkedAt":report["checkedAt"], "forms":["worker"],
            "description":"hidden-marker", "needs":report["needs"]}
    save("edge.json", {**base, "kind":"edge-cloud",
                       "needs":{"keyValue":{"available":True,"options":{"consistency":["eventual"]}}}})
    save("cluster.json", {**base, "kind":"kubernetes", "forms":["container","static"]})
    save("host.json", {**base, "kind":"node"})
    args = ["--target-report","edge.json","--target-report","cluster.json","--target-report","host.json"]
    rejected = check(*args, expected=1)
    assert rejected["kind"] == "edge-cloud" and rejected["fits"] == ["report-3"]
    assert rejected["issues"][0]["code"] == "need_option_missing"
    assert rejected["issues"][0]["line"] > 10
    assert check(*args, expected=1) == rejected
    scoped = check("--target-report", "host.json", "--environment", "staging", "--rights")
    assert scoped["valid"] and scoped["review"]["target"] == "node"
    assert scoped["review"]["environment"] == "staging"
    assert scoped["review"]["needs"] == [{"name":"private-notes", "type":"keyValue"}]
    assert "review" not in check(*args, "--rights", expected=1)
    assert not (home / ".ever/dev").exists() and not (home / ".ever/apps").exists()
    assert "report-3" in invoke("check", str(path), *args, expected=1)
    save("stale.json", {**base,"kind":"node","checkedAt":(
        datetime.datetime.now(datetime.timezone.utc) - datetime.timedelta(days=2)).isoformat()})
    invoke("check", str(path), "--target-report", "stale.json", expected=2)
    save("invalid.json", {**base,"kind":"hidden-marker"})
    invoke("check", str(path), "--target-report", "invalid.json", expected=2)
    path.write_text(doc.replace("dist/index.js","dist/missing.js"))
    missing = check("--local", "--rights", expected=1)
    assert missing["issues"][-1]["code"] == "local_preview_unavailable"
    assert missing["review"] == check("--rights")["review"]
    path.write_text(doc.replace("keyValue","queue").replace("      consistency: strong\n",""))
    assert check("--local", expected=1)["issues"][0]["code"] == "need_unavailable"
    path.write_text(doc + "  hidden-marker: bad\n")
    assert check("--local", expected=1)["form"] is None
    print("S1 local worker, static, edge, Kubernetes and node reports, alternatives and stale report refusal passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("workerd", type=Path, nargs="?")
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-target-check-") as directory:
        exercise(Path(directory), args.binary.resolve(), args.workerd and args.workerd.resolve(),
                 args.router and args.router.resolve())
