"""Confirm the packaged local worker cannot be selected by a checkout or changed on reload."""
import argparse
import http.client
import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlsplit


def exercise(home, binary, runtime):
    prefix = home / "distribution"
    cli = prefix / "bin/ever-one"
    cli.parent.mkdir(parents=True)
    shutil.copyfile(binary, cli)
    cli.chmod(0o700)
    env = {"HOME": str(home), "PATH": os.environ["PATH"]}
    app = home / "notes"
    subprocess.run([cli, "app", "new", "notes", "--template", "worker", "--no-git"],
                   env=env, cwd=home, capture_output=True, check=True, timeout=15)

    def rejected(fragment):
        result = subprocess.run([cli, "dev", "--json"], cwd=app, env=env, text=True,
                                capture_output=True, timeout=12)
        assert result.returncode == 2 and not result.stdout
        assert fragment in result.stderr, result.stderr[:180]

    # Even an executable in the App's directory is never a runtime candidate.
    (app / "workerd").symlink_to(runtime)
    rejected("install the One worker runtime")
    bad = home / "wrong-runtime"
    with bad.open("xb") as file:
        file.truncate(runtime.stat().st_size)
    bad.chmod(0o500)
    stage = [sys.executable, Path(__file__).with_name("stage-app-worker.py").resolve(), prefix]
    dest = prefix / "libexec/ever-one/workerd"
    assert subprocess.run([*stage, bad], capture_output=True).returncode != 0
    assert not dest.exists()
    linked = home / "linked-prefix"
    (linked / "bin").mkdir(parents=True)
    (linked / "bin/ever-one").symlink_to(cli)
    (linked / "libexec").symlink_to(home)
    assert subprocess.run([*stage[:2], linked, runtime], capture_output=True).returncode != 0
    assert not (home / "ever-one").exists()
    os.link(bad, dest)
    rejected("failed verification")
    dest.rename(home / "rejected")
    dest.symlink_to(runtime)
    rejected("protected installation")
    dest.rename(home / "alias")
    subprocess.run([*stage, runtime], capture_output=True, check=True)
    assert subprocess.run([*stage, runtime], capture_output=True).returncode != 0

    proc = subprocess.Popen([cli, "dev", "--json"], cwd=app, env=env, text=True,
                            stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True)
    try:
        line = proc.stdout.readline()
        if not line:
            raise RuntimeError(proc.stderr.read()[:180])
        address = urlsplit(json.loads(line)["url"])

        def status():
            conn = http.client.HTTPConnection("127.0.0.1", address.port, timeout=4)
            try:
                conn.request("GET", "/", headers={"Host": address.netloc})
                return conn.getresponse().status
            finally:
                conn.close()

        assert status() == 200
        dest.rename(home / "original")
        os.link(bad, dest)
        entry = app / "dist/index.js"
        entry.write_text(entry.read_text() + "\n// reload\n")
        deadline = time.monotonic() + 8
        while status() == 200 and time.monotonic() < deadline:
            time.sleep(.15)
        assert status() >= 500
        assert proc.poll() is None
    finally:
        if proc.poll() is None:
            os.killpg(proc.pid, signal.SIGINT)
        proc.communicate(timeout=10)
    assert proc.returncode == 0
    print("Packaging, untrusted files, digest, links, overwrite and replacement during reload passed.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("runtime", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="one-package-", dir=Path.home()) as folder:
        exercise(Path(folder), args.binary.resolve(), args.runtime.resolve())
