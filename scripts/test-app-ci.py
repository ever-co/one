"""Run the two example jobs offline on fresh checkouts. Requires Python and PyYAML."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import yaml


def exercise(binary):
    samples = Path(__file__).resolve().parents[1] / "docs/examples/app-release"
    actions = yaml.safe_load((samples / "github-actions.yml").read_text())
    gitlab = yaml.safe_load((samples / "gitlab-ci.yml").read_text())
    assert actions["permissions"] == {"contents":"read"} and list(actions["on"]) == ["workflow_dispatch"]
    actions_steps = actions["jobs"]["check"]["steps"]
    assert actions_steps[0]["with"]["persist-credentials"] is False
    assert gitlab["check-app-release"]["rules"][0]["when"] == "manual"
    with tempfile.TemporaryDirectory(prefix="ci-app-") as home:
        env = dict(PATH=str(binary.parent) + os.pathsep + os.environ["PATH"], HOME=home)
        for template in ("static", "worker"):
            subprocess.run([binary, "app", "new", template, "--no-git", "--template", template],
                           cwd=home, env=env, check=True, stdout=subprocess.DEVNULL)
            root = Path(home) / template
            (root / "scripts").mkdir()
            shutil.copy(samples / "check-release.py", root / "scripts/")

            def git(*args):
                return subprocess.check_output(["git", *args], env=env, cwd=root, text=True).strip()

            git("init", "--template=", "-q", "-b", "main")
            git("add", ".")
            git("-c", "user.name=App test", "-c", "user.email=test@example.invalid",
                "commit", "-qm", "Offline App fixture")
            head = git("rev-parse","HEAD")
            slug = "sample/" + template
            env.update(GITHUB_REPOSITORY=slug, GITHUB_SHA=head, CI_COMMIT_SHA=head,
                       APP_GITHUB_URL="https://github.com/" + slug)
            for cmd in [actions_steps[1]["run"], *gitlab["check-app-release"]["script"]]:
                result = subprocess.run(["bash", "-euc", cmd], env=env, cwd=root, text=True,
                                        stdout=subprocess.PIPE, timeout=100, check=True)
                assert result.stdout.startswith("Verified both builds and offline install for sha256:")
                assert not git("status", "--porcelain")
            mismatch = {**env, "GITHUB_SHA":"0"*40}
            wrong = subprocess.run(["bash", "-euc", actions_steps[1]["run"]], env=mismatch, cwd=root,
                                   text=True, capture_output=True, timeout=10)
            assert wrong.returncode == 2 and "does not match" in wrong.stderr
            assert not list(root.rglob("*.der")) and not list(root.rglob("ever-app-release.json"))
            print(template, "passed both release checks and refused the wrong commit")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    exercise(parser.parse_args().binary.resolve())
