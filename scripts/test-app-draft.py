"""Offline App drafting against the checked-in framework and build fixtures."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    args = parser.parse_args()
    # A user may already have registered a stable One with the router.
    # Isolate both the product manifest and the profile under test.
    with tempfile.TemporaryDirectory() as home:
        env = dict(HOME=home, USERPROFILE=home, XDG_CONFIG_HOME=home, APPDATA=home,
                   PATH=str(args.binary.resolve().parent) + os.pathsep + os.environ["PATH"])
        if "SystemRoot" in os.environ:
            env["SystemRoot"] = os.environ["SystemRoot"]
        exercise(args, env)


def exercise(args, env):
    command = [str(args.router.resolve()), "one"] if args.router else [str(args.binary.resolve())]
    crates = Path(__file__).resolve().parents[1] / "crates"
    builds = crates / "build-detect/fixtures"
    repos = crates / "plugins/deploy-flow/fixtures"

    def run(*options, ok=True):
        proc = subprocess.run(command + ["app", *options], text=True, capture_output=True,
                              stdin=subprocess.DEVNULL, timeout=30, env=env)
        assert proc.returncode == (0 if ok else 2), (options, proc.returncode, proc.stderr)
        return proc.stdout

    def inspect(folder, ok=True):
        raw = run("draft", "--dir", str(folder), "--name", "sample", "--json", ok=ok)
        result = json.loads(raw)
        assert not (folder / ".works/works.yml").exists()
        assert "PRIVATE_VALUE" not in raw
        if ok:
            assert result["status"] == "draft"
            assert "access: public" not in result["document"]
            assert result["digest"].startswith("sha256:")
            for field in result["fields"].values():
                if field["source"] == "found":
                    assert (folder / field["file"]).is_file() and field["line"] > 0
                else:
                    assert field["source"] == "guessed" and field["reason"]
        else:
            assert result["status"] == "refused"
        return result

    checked = 0
    families = {"node-express-": "express", "node-version-": "express", "node-nest": "nestjs",
                "node-next-": "nextjs", "py-django-": "django", "py-fastapi-": "fastapi",
                "py-flask-": "flask"}
    for folder in sorted((builds / "repos").iterdir()):
        family = next((name for prefix, name in families.items() if folder.name.startswith(prefix)), None)
        if not family:
            continue
        lines = (builds / "dockerfiles" / (folder.name + ".Dockerfile")).read_text().splitlines()
        port = next(int(line[7:]) for line in lines if line.startswith("EXPOSE "))
        start = next(json.loads(line[4:])[-1] for line in lines if line.startswith("CMD "))
        data = inspect(folder)
        assert data["form"] == "container"
        assert (data["framework"], data["start"], data["port"]) == (family, start, port), folder.name
        checked += 1
    for name in ("django-app", "dockerfile-app", "env-sentinel", "express-api", "fastapi-app",
                 "html-site", "nextjs-app", "private-app", "vite-spa"):
        folder = repos / "repos" / name
        expected = json.loads((repos / "expected" / (name + ".json")).read_text())
        data = inspect(folder)
        assert data["framework"] == expected.get("framework"), name
        assert data["port"] == expected["port"], name
        assert data["start"] == expected["plan"].get("start"), name
        assert data["form"] == ("static" if expected["kind"] == "static" else "container")
        checked += 1
    assert checked >= 30
    print(f"Verified framework, start and port on {checked} checked-in repository fixtures.")
    for name in ("compose-stack", "pnpm-monorepo", "unknown-layout"):
        inspect(repos / "repos" / name, ok=False)
    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        (root / "package.json").write_text(json.dumps({
            "dependencies": {"@ever-zero/core": "*", "@ever-zero/kit-html": "*"},
            "scripts": {"start": "echo PRIVATE_VALUE", "postinstall": "touch unexpected"},
        }))
        inspect(root, ok=False)
        (root / "public").mkdir()
        (root / "public/index.html").write_text("<p>Rendered</p>")
        data = inspect(root)
        assert data["framework"] == "ever-zero" and data["form"] == "static"
        options = ["init", "--dir", str(root), "--name", "sample", "--from-draft"]
        run(*options, "sha256:" + "0" * 64, ok=False)
        assert not (root / ".works").exists()
        run(*options, data["digest"])
        run(*options, data["digest"], ok=False)
        path = root / ".works/works.yml"
        assert path.read_text() == data["document"] and not (root / "unexpected").exists()
        assert json.loads(run("check", str(path), "--json"))["valid"]
    print("Stack, monorepo, unknown folder, Zero output and exclusive digest-bound acceptance passed.")

    with tempfile.TemporaryDirectory() as temporary:
        root = Path(temporary)
        settings = root / "wrangler.jsonc"
        settings.write_text("""{
  // "main": "worker/old.js", PRIVATE_VALUE
  "main": "dist/entry.mjs",
  /* abandoned directory
     "directory": "PRIVATE_VALUE" */
  "compatibility_date": "2026-01-01",
  "assets": {"directory": "public",},
  "account_id": "PRIVATE_VALUE",
  "vars": {"ENDPOINT": "https://example.invalid/PRIVATE_VALUE/*example*/"},
  "d1_databases": [{"database_id": "PRIVATE_VALUE"},],
}""")
        (root / "dist").mkdir()
        (root / "dist/entry.mjs").write_text("export default {fetch(){return new Response('ready')}};")
        (root / "public").mkdir()
        (root / "public/index.html").write_text("<p>Test</p>")
        good = settings.read_text()
        data = inspect(root)
        assert data["form"] == "worker" and data["providerNeeds"] == ["sql", "settings"]
        assert "entry: 'dist/entry.mjs'" in data["document"] and "dir: 'public'" in data["document"]
        for key, line in (("entry", 3), ("compatibilityDate", 6), ("assets.dir", 7)):
            field = data["fields"]["runtime.worker." + key]
            assert field == {"source":"found", "file":"wrangler.jsonc", "line":line}
        for invalid in [good + " /* unclosed", good.replace('"main": "dist', r'"ma\u0069n":"dist/b.js","main":"dist'),
                        good.replace("dist/entry.mjs", "../entry.mjs"), good.replace("},]", "},,]")]:
            settings.write_text(invalid)
            inspect(root, ok=False)
        settings.write_text(good.replace("dist/entry.mjs", "dist/changed.mjs"))
        options = ["init", "--dir", str(root), "--name", "sample", "--from-draft"]
        run(*options, data["digest"], ok=False)
        assert not (root / ".works").exists()
        settings.write_text(good)
        run(*options, data["digest"])
        path = root / ".works/works.yml"
        assert path.read_text() == data["document"] and settings.read_text() == good
        assert json.loads(run("check", str(path), "--json"))["valid"]
    print("JSONC worker hints, line numbers, redaction, invalid inputs and reviewed acceptance passed.")


if __name__ == "__main__":
    main()
