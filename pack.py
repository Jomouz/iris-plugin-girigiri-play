#!/usr/bin/env python3
"""Build and pack the GiriGiri Iris plugin into dist/<id>-v<version>.irisplugin.

    python3 pack.py            # cargo build (wasm32 release, offline if possible), then pack
    python3 pack.py --no-build # pack an already built release wasm
"""
from __future__ import annotations

import argparse
import hashlib
import json
import shutil
import subprocess
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent
WASM = ROOT / "target" / "wasm32-unknown-unknown" / "release" / "iris_plugin_girigiri.wasm"
WASM_MAGIC = b"\x00asm\x01\x00\x00\x00"
ZIP_EPOCH = (1980, 1, 1, 0, 0, 0)


def fail(msg: str) -> None:
    print(f"error: {msg}", file=sys.stderr)
    sys.exit(1)


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--no-build", action="store_true")
    ap.add_argument("--release-tag", help="fail unless this tag is v<version> and the id was renamed")
    args = ap.parse_args()

    manifest = json.loads((ROOT / "plugin.json").read_text(encoding="utf-8"))
    pid, version = manifest["id"], manifest["version"]
    if pid.lower().startswith("iris."):
        fail("`iris.*` ids are reserved for official plugins")
    if pid.startswith("yourname."):
        fail(f"rename the template id `{pid}` in plugin.json before releasing")
    if args.release_tag is not None and args.release_tag != f"v{version}":
        fail(f"tag {args.release_tag} does not match plugin.json version {version}")
    if args.no_build is False:
        cmd = ["cargo", "build", "--release", "--target", "wasm32-unknown-unknown"]
        subprocess.run(cmd, cwd=ROOT, check=True)
    wasm = WASM.read_bytes()
    if not wasm.startswith(WASM_MAGIC):
        fail("built module is not Wasm v1")

    parts = {
        "plugin.json": (
            json.dumps(manifest, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n"
        ).encode("utf-8"),
        "plugin.wasm": wasm,
    }
    out = ROOT / "dist"
    out.mkdir(exist_ok=True)
    name = f"{pid}-v{version}.irisplugin"
    archive = out / name
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as zf:
        for entry, data in sorted(parts.items()):
            info = zipfile.ZipInfo(entry, ZIP_EPOCH)
            info.create_system = 3
            info.external_attr = 0o100644 << 16
            zf.writestr(info, data)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (out / "SHA256SUMS").write_bytes(f"{digest}  {name}\n".encode())
    dev = out / "dev"
    shutil.rmtree(dev, ignore_errors=True)
    for entry, data in parts.items():
        target = dev / entry
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(data)
    print(f"{archive.relative_to(ROOT)}  sha256 {digest}")


if __name__ == "__main__":
    main()
