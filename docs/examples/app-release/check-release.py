"""Rehearse a signed static or worker release in an isolated CI job."""
import argparse
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("repository", help="Canonical public GitHub URL for the planned release")
    parser.add_argument("commit", help="Full SHA of the checked-out source")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-f0-9]{40}", args.commit):
        parser.error("Expected the full source commit")
    binary = shutil.which("ever-one")
    if not binary or not os.path.isabs(binary):
        parser.error("Install a trusted ever-one on the runner PATH")
    with tempfile.TemporaryDirectory(prefix="one-check-") as directory:
        root = Path(directory)
        if Path.cwd().resolve() in root.resolve().parents:
            parser.error("Use a runner temp directory outside the checkout")
        env = {"HOME": directory, "PATH": os.environ["PATH"]}
        head = subprocess.check_output(
            ["git", "-c", "core.fsmonitor=false", "rev-parse", "--verify", "HEAD"],
            text=True, env=env, timeout=15,
        ).strip()
        if head != args.commit:
            parser.error("The checkout does not match the requested source commit")

        def cli(*command, machine=True):
            result = subprocess.run(
                [binary, *command, *(["--json"] if machine else [])],
                check=False, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                timeout=90, text=True,
            )
            if result.returncode:
                if command[:2] == ("app", "check") and result.stdout:
                    for issue in json.loads(result.stdout).get("issues", []):
                        print("Check failed", issue["code"], "at line", issue.get("line", "-"))
                raise SystemExit("One failed during " + " ".join(command[:2]))
            if machine:
                return json.loads(result.stdout)
            return None

        cli("app", "check", "--local")
        cli("dev", "test")
        private = root / "trial.der"
        cli("app", "keygen", "--out", private, machine=False)
        public = private.with_suffix(".pem")
        digest = None
        for copy in ("first", "second"):
            output = root / (copy + ".json")
            records = root / (copy + "-records.json")
            packed = cli("app", "pack", "--repository", args.repository, "--key", private,
                         "--tag", "v0.0.0", "--commit", head, "--out", output,
                         "--records-out", records)
            if digest is not None and digest != packed["package"]:
                raise RuntimeError("The same inputs produced different package digests")
            digest = packed["package"]
            pins = [args.repository, "--publisher-key", public, "--release-file", output,
                    "--digest", digest]
            verified = cli("app", "verify", *pins, "--records-file", records)
            packing = verified["records"]
            if (packing["digest"] != packed["recordsDigest"]
                    or packing["provenance"]["attachment"] != packed["attachment"]
                    or packing["provenance"]["commit"] != head):
                raise RuntimeError("The signed packing records do not match this checkout")
            if verified["attachment"] != packed["attachment"] or verified["commit"] != head:
                raise RuntimeError("The release attachment changed")
            plan = cli("install", *pins, "--dry-run")
            if plan["package"] != digest or plan["status"] != "verified":
                raise RuntimeError("The installer did not confirm the package")
        print("Verified both builds and offline install for", digest)


if __name__ == "__main__":
    main()
