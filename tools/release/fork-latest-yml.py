#!/usr/bin/env python3
"""Fork: write latest.yml and latest.yml.sig for a fork release.

The fork's updater (crates/hydra-update) reads
https://github.com/blaidq-a/hydralauncher-fork/releases/latest/download/latest.yml
and its `.sig`: the base64 Ed25519 signature of latest.yml's exact bytes,
checked against FORK_PUBLIC_KEY in crates/hydra-update/src/lib.rs.

Usage:
  python tools/release/fork-latest-yml.py <portable.zip> <version> [--key <pem>] [--out <dir>]

The private key defaults to %USERPROFILE%\\.hydra-fork-keys\\update-ed25519.pem
and never leaves this machine. Signing uses the `openssl` CLI.
Upload the zip, latest.yml and latest.yml.sig to the GitHub release.
"""

import argparse
import base64
import datetime
import hashlib
import os
import subprocess
import sys
import tempfile
from pathlib import Path


def sha512_base64(path: Path) -> str:
    digest = hashlib.sha512()
    with path.open("rb") as file:
        for block in iter(lambda: file.read(1 << 20), b""):
            digest.update(block)
    return base64.b64encode(digest.digest()).decode()


def sign(data: Path, key: Path) -> str:
    with tempfile.TemporaryDirectory() as tmp:
        signature = Path(tmp) / "sig.bin"
        subprocess.run(
            ["openssl", "pkeyutl", "-sign", "-rawin", "-inkey", str(key),
             "-in", str(data), "-out", str(signature)],
            check=True,
        )
        return base64.b64encode(signature.read_bytes()).decode()


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("zip", type=Path)
    parser.add_argument("version")
    parser.add_argument(
        "--key",
        type=Path,
        default=Path(os.environ.get("USERPROFILE", Path.home())) / ".hydra-fork-keys" / "update-ed25519.pem",
    )
    parser.add_argument("--out", type=Path, default=None)
    args = parser.parse_args()

    if not args.zip.is_file():
        sys.exit(f"missing zip: {args.zip}")
    if not args.key.is_file():
        sys.exit(f"missing signing key: {args.key}")
    out = args.out or args.zip.parent
    out.mkdir(parents=True, exist_ok=True)

    name = args.zip.name
    sha512 = sha512_base64(args.zip)
    size = args.zip.stat().st_size
    released = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%S.000Z")
    text = (
        f"version: {args.version}\n"
        f"files:\n"
        f"  - url: {name}\n"
        f"    sha512: {sha512}\n"
        f"    size: {size}\n"
        f"path: {name}\n"
        f"sha512: {sha512}\n"
        f"releaseDate: '{released}'\n"
    )
    latest = out / "latest.yml"
    latest.write_bytes(text.encode())
    (out / "latest.yml.sig").write_bytes((sign(latest, args.key) + "\n").encode())
    print(f"wrote {latest} and {latest}.sig for {name} ({size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
