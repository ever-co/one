#!/usr/bin/env python3
"""Exercise private template handoff on a real local One server with PostgreSQL."""
import argparse
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
from urllib.error import HTTPError
from urllib.request import build_opener, ProxyHandler, Request

SERVER = runpy.run_path(str(Path(__file__).with_name("test-app-link-server.py")))


def files(folder):
    return {f.relative_to(folder): f.read_bytes() for f in folder.rglob("*") if f.is_file()}


def exercise(root, env, origin, binary, router):
    api = SERVER["browser_owner"](origin)
    workspace = api("/v1/teams", {"name": "Templates"})["id"]
    key = api("/v1/account/api-keys", {"name": "local template handoff"})["key"]
    env.update(ONE_URL=origin, ONE_API_KEY=key)
    command = [str(router), "one"] if router else [str(binary)]
    local = root / "offline"
    local.mkdir()

    def cli(*args, folder=root, success=True):
        proc = subprocess.run(command + list(args), cwd=folder, env=env, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=30, text=True)
        assert key not in proc.stdout + proc.stderr
        assert proc.returncode == (0 if success else 2), (args, proc.returncode, proc.stderr)
        return proc.stdout

    def sessions(*args, **kwargs):
        return json.loads(cli("app", "sessions", *args, "--json", **kwargs))

    if absent:
        opener = build_opener(ProxyHandler({}))
        for path in ("/v1/app-studio/settings", "/v1/app-studio/sessions"):
            try:
                with opener.open(Request(origin + path, headers={"Authorization": "Bearer " + key})):
                    raise AssertionError("Unexpected Studio route")
            except HTTPError as exc:
                assert exc.code == 404, exc.code
        cli("app", "sessions", "list", success=False)
        cli("app", "new", "paper", "--no-git")
        assert (root / "paper/public/index.html").is_file()
        print("Absent feature, unavailable actions and working offline starter passed.")
        return

    assert sessions("list") == {"sessions": [], "next": None}
    for prompt in ("build", "setup"):
        body = api("/v1/app-studio/prompts/" + prompt)["text"]
        assert body.rstrip() == cli("prompt", prompt).rstrip()
    for template in ("static", "worker", "web"):
        name = "studio-" + template
        args = ["start", name, "--workspace", workspace, "--template", template]
        reply = sessions(*args)
        session = reply["session"]
        sid = session["id"]
        assert session["status"] == "waiting" and not (root / name).exists()
        assert session["source"] == api(f"/v1/app-studio/templates/builtin:{template}?name={name}")
        assert reply == sessions(*args, "--request-key", reply["request_key"])
        assert sessions("list")["sessions"][0] == session
        other = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
        cli("app", "sessions", "open", sid, "--workspace", other, "--no-git", success=False)
        assert not (root / name).exists()
        cmd = ["app", "sessions", "open", sid, "--workspace", workspace, "--no-git"]
        cli(*cmd)
        cli("app", "new", name, "--template", template, "--no-git", folder=local)
        expected = files(local / name)
        assert expected and files(root / name) == expected
        cli(*cmd, success=False)
        assert files(root / name) == expected
        assert sessions("cancel", sid, "--workspace", workspace)["status"] == "canceled"
        after = root / ("after-" + template)
        after.mkdir()
        cli(*cmd, folder=after, success=False)
        assert not (after / name).exists() and files(root / name) == expected
        assert api("/v1/app-studio/sessions/" + sid)["status"] == "canceled"
        print(template, len(expected), "files verified, retry, mismatch and cancellation passed.")
    assert len(api("/v1/app-studio/sessions")["sessions"]) == 3


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    parser.add_argument("--absent", action="store_true", help="Expect a build without Studio")
    args = parser.parse_args()
    absent = args.absent
    with tempfile.TemporaryDirectory(prefix="one-studio-") as home:
        SERVER["exercise"](home, args.binary.resolve(), args.router and args.router.resolve(), task=exercise)
