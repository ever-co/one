#!/usr/bin/env python3
"""Variables for tests/goss.yaml, derived from versions.lock.toml (provisioning spec §4.5).

stage = "image" (the last Packer step) or "boot" (acceptance.sh on a booted machine). Image-only checks
(IT-17: an empty machine-id; IT-18: the sealed mount points) and boot-only checks (IT-15: Playwright
needs the release's network) are skipped on the other stage; IT-04 is skipped for an image whose
runtime binary is pending.
"""

import argparse
import json
import tomllib


def main() -> None:
    p = argparse.ArgumentParser()
    p.add_argument("--stage", choices=["image", "boot"], required=True)
    p.add_argument("--image-version", required=True)
    p.add_argument("--lock", required=True)
    # What 60-ever-binaries installed: present (released, cosign-verified), pending (none) or local (a
    # development build from the checkout, spec 020 decision 1).
    p.add_argument("--runtime-state", choices=["present", "pending", "local"], default=None)
    a = p.parse_args()
    with open(a.lock, "rb") as f:
        lock = tomllib.load(f)
    ia = lock["ever"]["instance_agent"]["version"]
    state = a.runtime_state or ("pending" if ia.startswith("pending-") else "present")
    pending = state == "pending"
    r = lock["runtimes"]
    t = lock["tools"]
    print(
        json.dumps(
            {
                "stage": a.stage,
                "image_version": a.image_version,
                "image_only_skip": a.stage != "image",
                "boot_only_skip": a.stage != "boot",
                "runtime_pending_skip": pending or state == "local",
                "runtime_absent_skip": pending,
                "runtime_state": state,
                "instance_agent": ia,
                "node": lock["toolchains"]["node"]["version"],
                "rust": lock["toolchains"]["rust"]["toolchain"],
                "gh": t["gh"]["version"],
                "kubectl": t["kubectl"]["version"],
                "docker": t["docker"]["version"],
                "playwright": t["playwright"]["version"],
                "claude_code": r["claude_code"]["version"],
                "claude_agent_sdk": r["claude_agent_sdk"]["version"],
                "codex": r["codex"]["version"],
                "openclaw": r["openclaw"]["version"],
                "openhands_digest": r["openhands"]["digest"].removeprefix("sha256:"),
                "tailscale": lock["observability"]["tailscale"]["version"],
            },
            indent=2,
            sort_keys=True,
        )
    )


if __name__ == "__main__":
    main()
