"""Stage the pinned Linux x64 workerd executable in an offline One distribution.

Run with a distribution prefix and the binary from @cloudflare/workerd-linux-64
1.20261227.1. No package scripts, runtime download or system installation.
"""
import argparse
import hashlib
import os
from pathlib import Path
import tempfile


def stage(prefix, source):
    pin = Path(__file__).resolve().parents[1] / "crates/server/src/app_dev/worker/workerd-linux-x64.sha256"
    expected = pin.read_text(encoding="ascii").strip()
    if not (prefix / "bin/ever-one").is_file():
        raise SystemExit("stage bin/ever-one in the distribution first")
    if not source.is_file() or source.stat().st_size != 154_049_080:
        raise SystemExit("expected the pinned workerd binary")
    folder = prefix.resolve()
    for part in ("libexec", "ever-one"):
        folder = folder / part
        if folder.is_symlink():
            raise SystemExit("refusing a linked destination")
        folder.mkdir(mode=0o755, exist_ok=True)
    dest = folder / "workerd"
    with tempfile.TemporaryDirectory(dir=folder) as temp:
        candidate = Path(temp) / "workerd"
        digest = hashlib.sha256()
        with source.open("rb") as src, candidate.open("xb") as out:
            while chunk := src.read(1024 * 1024):
                digest.update(chunk)
                out.write(chunk)
        if digest.hexdigest() != expected:
            raise SystemExit("workerd digest mismatch")
        if dest.exists() or dest.is_symlink():
            raise SystemExit("refusing to overwrite an existing runtime")
        candidate.chmod(0o555)
        os.link(candidate, dest, follow_symlinks=False)
    print(f"Verified Linux worker runtime {expected}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("prefix", type=Path)
    parser.add_argument("workerd", type=Path)
    args = parser.parse_args()
    stage(args.prefix, args.workerd)
