"""Rebuild One's pinned web starter from a reviewed modules checkout and its tested build."""
from compression import zstd
from hashlib import sha256
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile

PIN = "27825f606a1deb9befce056e19f4f44af971b39a"
SOURCE = [
    ".gitignore",
    ".nvmrc",
    ".works/works.yml",
    "AGENTS.md",
    "README.md",
    "build.mjs",
    "index.html",
    "migrations/0001_notes.sql",
    "openapi.yml",
    "package.json",
    "pnpm-lock.yaml",
    "pnpm-workspace.yaml",
    "src/ever-app.css",
    "src/notes.ts",
    "src/page.tsx",
    "src/worker.ts",
    "tests/gateway.mjs",
    "tests/notes.test.ts",
    "tsconfig.json"
]
BUILT = [
    "dist/index.js",
    "public/app.js",
    "public/index.css",
    "public/index.html",
    "public/licenses.md",
    "public/worker-licenses.md",
    "vendor/app-sdk-0.1.2.tgz",
    "vendor/app-token-0.1.0.tgz"
]
VENDOR = {
    "vendor/app-sdk-0.1.2.tgz": "5b202862b6e32da0fc7212a4f83127fe98ed2af392624343ed2a26a4c95aeaf9",
    "vendor/app-token-0.1.0.tgz": "86c938137106ae947e6773cfd592900af171781f79f034be51524e01facce3da"
}


def package(modules, folder):
    def git(*args):
        return subprocess.check_output(["git", "-C", modules, *args])

    if git("rev-parse", "HEAD").decode().strip() != PIN:
        raise ValueError("use the pinned modules checkout")
    payload = io.BytesIO()
    records = {}
    with tarfile.open(fileobj=payload, mode="w", format=tarfile.USTAR_FORMAT) as archive:
        for name in sorted(SOURCE + BUILT):
            path = folder / name
            if (not path.is_file() or path.is_symlink() or
                    path.resolve() != folder.resolve() / name or path.stat().st_size > 256 * 1024):
                raise ValueError(f"unsafe or oversized starter file {name}")
            data = path.read_bytes()
            if name in SOURCE and data != git("show", f"{PIN}:starters/web/{name}"):
                raise ValueError(f"uncommitted source {name}")
            digest = sha256(data).hexdigest()
            if name in VENDOR and digest != VENDOR[name]:
                raise ValueError(f"incorrect dependency {name}")
            if name not in VENDOR:
                text = data.decode("utf8")
                if "PRIVATE KEY-----" in text or "github_pat_" in text:
                    raise ValueError(f"review sensitive material in {name}")
            item = tarfile.TarInfo(name)
            item.size = len(data)
            item.mode = 0o644
            archive.addfile(item, io.BytesIO(data))
            records[name] = digest
    compressed = zstd.compress(payload.getvalue(), level=19)
    if len(compressed) > 280_000:
        raise ValueError("web starter exceeds its embedded size budget")
    manifest = {"modules": PIN, "sha256": sha256(compressed).hexdigest(), "files": records}
    return compressed, json.dumps(manifest, indent=2, sort_keys=True) + "\n"


if __name__ == "__main__":
    if len(sys.argv) != 4:
        raise SystemExit("usage: package-app-web.py MODULES_REPO BUILT_APP NEW_DIRECTORY")
    data, manifest = package(Path(sys.argv[1]), Path(sys.argv[2]))
    out = Path(sys.argv[3])
    out.mkdir(parents=True)
    (out / "web.tar.zst").write_bytes(data)
    (out / "web.json").write_text(manifest, encoding="utf-8", newline="\n")
    print(f"packed {len(data)} bytes")
