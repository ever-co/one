"""Stop and resume the S6 fake host on both sides of every read and write.

Run with a local ever-one and the ever_one_app_release unit-test executable
printed by cargo test -p ever-one-app-release --lib --no-run. No live target,
network, One credentials or repository checkout are used.
"""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

ORDER = "built checked planned approved created migrated uploaded verified live".split()


def exercise(binary, harness, target, root):
    env = {k: os.environ[k] for k in ("PATH", "SystemRoot", "LD_LIBRARY_PATH") if k in os.environ}
    env.update(HOME=str(root), USERPROFILE=str(root), ONE_TEST_STAGE_TARGET=target)

    def cli(*args):
        subprocess.run([binary, "app", *args], cwd=root, env=env, stdin=subprocess.DEVNULL,
                       check=True, stdout=subprocess.DEVNULL, timeout=30)

    cli("new", "notes", "--no-git")
    cli("keygen", "--out", "publisher.der")
    cli("pack", "--dir", "notes", "--repository", "https://github.com/acme/notes",
        "--tag", "v1.0.0", "--key", "publisher.der", "--commit", "a" * 40, "--out", "release.json")

    def run(folder, stop=0):
        proc = subprocess.run([harness, "--ignored", "--exact", "stages::tests::restart::driver"],
                              cwd=folder, env={**env, "ONE_TEST_STAGE_STOP": str(stop)},
                              stdin=subprocess.DEVNULL, capture_output=True, timeout=20)
        assert proc.returncode == (86 if stop else 0), (target, stop, proc.returncode, proc.stdout[-450:])
        state = {p.name: p.read_bytes() for p in folder.iterdir()}
        assert set(state) == set(ORDER[:len(state)])
        return state

    clean = root / "baseline"
    clean.mkdir()
    expected = run(clean)
    assert len(expected) == len(ORDER)
    boundaries = int((root / "boundaries").read_text())
    # Each turn reads the completed prefix, reads the next stage, writes
    # once and reads it back. Each call has a before and an after boundary.
    assert boundaries == 2 * sum(n + 3 for n in range(len(ORDER)))
    for stop in range(1, boundaries + 1):
        case = root / str(stop)
        case.mkdir()
        partial = run(case, stop)
        assert all(expected[k] == v for k, v in partial.items())
        # Only the last write can change the version serving traffic.
        assert ("live" in partial) == (stop >= boundaries - 2)
        assert run(case) == expected, (target, stop)
    assert run(clean) == expected
    print(target, boundaries, "forced exits and fresh-process recoveries matched the uninterrupted run.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("harness", type=Path)
    args = parser.parse_args()
    for profile in ("node", "cluster", "edge"):
        with tempfile.TemporaryDirectory(prefix="one-stages-") as directory:
            exercise(args.binary.resolve(), args.harness.resolve(), profile, Path(directory))
