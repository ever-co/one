"""Create, test and sign the bundled web starter. No dependency installation or network required."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile


def exercise(home, binary, router, worker):
    command = [router, "one"] if router else [binary]
    env = dict(PATH=str(binary.parent) + os.pathsep + os.environ["PATH"], HOME=str(home),
               GIT_AUTHOR_NAME="Starter test", GIT_COMMITTER_NAME="Starter test",
               GIT_AUTHOR_EMAIL="starter@example.invalid", GIT_COMMITTER_EMAIL="starter@example.invalid")
    if worker:
        env["ONE_APP_WORKERD"] = str(worker)

    def cli(*args, cwd=home, expected=0):
        proc = subprocess.run(command + list(args), env=env, cwd=cwd, stdin=subprocess.DEVNULL,
                              capture_output=True, timeout=60, text=True)
        assert proc.returncode == expected, (args[:2], proc.returncode, proc.stderr[:240], proc.stdout[:180])
        return proc.stdout

    slug = "garden-log"
    folder = home / slug
    cli("app", "new", slug, "--template", "web", "--public", expected=2)
    assert not folder.exists()
    cli("app", "new", slug, "--template", "web")
    cli("app", "new", slug, "--template", "web", expected=2)
    cli("app", "new", "ignored", "--here", "--template", "web", cwd=folder, expected=2)
    files = subprocess.check_output(["git", "ls-files"], env=env, cwd=folder, text=True).splitlines()
    assert len(files) == 27 and not (folder / "node_modules").exists()
    assert json.loads((folder / "package.json").read_text())["name"] == slug
    for path in ["public/index.html", "index.html"]:
        assert "<title>Garden Log</title>" in (folder / path).read_text()
    assert "name: 'garden-log'" in (folder / ".works/works.yml").read_text()
    cli("app", "guide", "check", cwd=folder)
    author = json.loads(cli("app", "check", "--rights", "--json", cwd=folder))["review"]
    assert author["source"] == "documents" and author["target"] == "local"
    assert "package" not in author and "publisher" not in author
    check = json.loads(cli("app", "check", "--local", "--rights", "--json", cwd=folder))
    assert check["review"] == author
    assert "No rights were granted" in cli("app", "check", "--rights", cwd=folder)
    assert check["valid"] and check["needs"][0]["engine"] == "sqlite"
    assert json.loads(cli("dev", "test", "--json", cwd=folder))["status"] == "passed"
    for role in ["Visitor", "Ana", "Ben"]:
        cli("dev", "test", "--as", role, "--", "node", "tests/gateway.mjs", role, cwd=folder)
    assert subprocess.check_output(["git", "status", "--porcelain"], env=env, cwd=folder) == b""

    commit = subprocess.check_output(["git", "rev-parse", "HEAD"], env=env, cwd=folder, text=True).strip()
    cli("app", "keygen", "--out", "publisher.der")
    repo = "https://github.com/acme/garden-log"
    packages = []
    for name in ["first.json", "again.json"]:
        report = json.loads(cli("app", "pack", "--dir", slug, "--repository", repo, "--tag", "v1.0.0",
                                "--key", "publisher.der", "--commit", commit, "--out", name, "--json"))
        packages.append(report["package"])
    signed = [repo, "--publisher-key", "publisher.pem", "--release-file", "first.json", "--json"]
    report = json.loads(cli("app", "verify", *signed))
    assert report["package"] == packages[0] == packages[1]
    assert report["tools"][0]["name"] == "garden-log__listNotes" and report["tools"][0]["effect"] == "read"
    assert report["migrations"][0]["path"] == "db/0001_notes.sql"
    refused = json.loads(cli("install", *signed, "--dry-run", expected=2))
    assert refused["status"] == "refused" and refused["code"] == 2
    # A direct install must provide the same signed explanation before it
    # remembers a publisher, creates a store, selects a release or starts code.
    assert refused["requires"] == ["service bindings", "database migrations", "tool authorization"]
    assert "No local permissions were granted" in refused["next"]
    for flags in [[], ["--no-run"], ["--remember-publisher"]]:
        assert json.loads(cli("install", *signed, *flags, expected=2)) == refused
    assert "review" not in json.loads(cli("install", *signed, "--digest", "sha256:" + "0"*64, expected=2))
    review = refused["review"]
    for key in ["name", "target", "environment", "rightsHash", "rights", "expandedRights", "roles", "needs", "schedules"]:
        assert author[key] == review[key]
    assert review["tools"] == report["tools"] and review["migrations"] == report["migrations"]
    assert review["needs"] == [{"name": "db", "type": "sql"}]
    assert review["previous"] is None and review["package"] == packages[0]
    assert "CREATE TABLE" not in str(review) and not (home / ".ever" / "apps").exists()
    text = cli("install", *signed[:-1], "--dry-run", expected=2)
    assert "db/0001_notes.sql" in text and "garden-log__listNotes" in text
    # Compare a future data-backed release with an existing static installation.
    base = home / "initial"
    base.mkdir()
    cli("app", "new", slug, "--here", "--no-git", cwd=base)
    prior = json.loads(cli("app", "pack", "--dir", "initial", "--repository", repo, "--tag", "v0.9.0",
                           "--key", "publisher.der", "--commit", "d"*40, "--out", "base.json", "--json"))
    cli("install", repo, "--publisher-key", "publisher.pem", "--release-file", "base.json",
        "--remember-publisher", "--no-run")
    saved = cli("app", "list", "--json")
    update = ["app", "update", slug, "--release-file", "first.json", "--json"]
    waiting = json.loads(cli(*update, expected=2))["review"]
    earlier = base / ".works/works.yml"
    previous = ["--previous-document", str(earlier)]
    diff = json.loads(cli("app", "check", "--rights", "--json", *previous, cwd=folder))["review"]
    for key in ["previousRightsHash", "rightsHash", "rights", "expandedRights"]:
        assert diff[key] == waiting[key]
    # The document-only mode reads no build output, settings files or workspace state.
    cli("app", "check", *previous, cwd=folder, expected=2)
    wider = home / "wider.yml"
    wider.write_text(earlier.read_text() + "  access: {default: public}\n  env: [{name: NOTE, value: dummy-label}]\n")
    public = cli("app", "check", str(wider), "--rights", "--json", *previous)
    assert "dummy-label" not in public
    assert json.loads(public)["review"]["expandedRights"]
    assert "dummy-label" not in cli("app", "check", str(wider), "--rights", *previous)
    assert waiting["previous"]["package"] == prior["package"] and waiting["previous"]["form"] == "static"
    assert waiting["form"] == "worker" and waiting["tools"] == report["tools"]
    assert waiting == json.loads(cli("install", *signed, "--dry-run", expected=2))["review"]
    assert waiting == json.loads(cli("install", *signed, expected=2))["review"]
    assert "database migrations" in cli("install", *signed[:-1], expected=2)
    # A compatible static release could otherwise silently replace the app
    # via the repository URL even though the update command forbids renames.
    cli("app", "new", "renamed", "--no-git")
    renamed = json.loads(cli("app", "pack", "--dir", "renamed", "--repository", repo, "--tag", "v2.0.0",
                             "--key", "publisher.der", "--commit", "e"*40, "--out", "renamed.json", "--json"))
    for flag in ["--dry-run", "--no-run"]:
        result = json.loads(cli("install", repo, "--release-file", "renamed.json",
                                "--digest", renamed["package"], flag, "--json", expected=2))
        assert "review" not in result and "changed the App name" in result["reason"]
    assert waiting == json.loads(cli(*update, "--digest", packages[0], expected=2))["review"]
    assert "review" not in json.loads(cli(*update, "--digest", prior["package"], expected=2))
    assert cli("app", "list", "--json") == saved
    assert len(json.loads(cli("app", "versions", slug, "--json"))["versions"]) == 1
    empty = home / "second"
    empty.mkdir()
    cli("app", "new", "second", "--here", "--template", "web", "--no-git", cwd=empty)
    assert not (empty / ".git").exists()
    cli("app", "check", "--local", cwd=empty)
    cli("app", "check", "--rights", *previous, cwd=empty, expected=2)
    role_spec = empty / ".works/works.yml"
    role_spec.write_text(role_spec.read_text() + """  access:
    roles:
      - name: editor
        description: Edit a document
""")
    role_repo = "https://github.com/acme/second"
    cli("app", "pack", "--dir", "second", "--repository", role_repo, "--tag", "v1.0.0",
        "--key", "publisher.der", "--commit", "a"*40, "--out", "roles.json")
    needs = json.loads(cli("install", role_repo, "--publisher-key", "publisher.pem", "--release-file",
                           "roles.json", "--no-run", "--json", expected=2))
    assert needs["review"]["roles"] == ["editor"] and "role assignment" in needs["requires"]
    invalid = home / "invalid.yml"
    invalid.write_text("invalid document")
    assert "review" not in json.loads(cli("app", "check", str(invalid), "--rights", "--json", expected=1))
    # The named form stays deterministic. Without a name, only an empty
    # --here folder or an explicit terminal answer may supply the slug.
    cli("app", "new", "--no-git", expected=2)
    here = home / "my-project"
    here.mkdir()
    cli("app", "new", "--here", "--no-git", cwd=here)
    assert "name: 'my-project'" in (here / ".works/works.yml").read_text()
    assert (here / "public/index.html").exists()
    cli("app", "new", "--here", "--no-git", cwd=here, expected=2)
    if os.name == "posix":
        from app_terminal import interact
        new = [*command, "app", "new", "--no-git"]
        name = "App name"
        interact(new, home, env, [(name, "")], 2)
        interact(new, home, env, [(name, "bad/name")], 2)
        interact(new, home, env, [(name, "declined"), ("Starter", "unknown")], 2)
        assert not (home / "declined").exists() and not (home / "bad").exists()
        text = interact(new, home, env, [(name, "quick-note"), ("Starter", "")], 0)
        assert "cd ./quick-note" in text and "[web]" in text
        guided = home / "quick-note"
        assert (guided / "migrations/0001_notes.sql").is_file()
        assert "default: public" not in (guided / ".works/works.yml").read_text()
        assert json.loads(cli("dev", "test", "--json", cwd=guided))["status"] == "passed"
        interact([*new, "--public"], home, env, [(name, "site"), ("Starter", "")], 0)
        assert "default: public" in (home / "site/.works/works.yml").read_text()
        interact([*new, "--template", "worker"], home, env, [(name, "handler")], 0)
        assert (home / "handler/dist/index.js").is_file()
    print("Web starter passed guided and named creation, checks, three identities, clean Git, signing and permission refusal.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--router", type=Path)
    parser.add_argument("--workerd", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        exercise(Path(tmp), args.binary.resolve(), args.router and args.router.resolve(),
                 args.workerd and args.workerd.resolve())
