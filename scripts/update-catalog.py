#!/usr/bin/env python3
"""Update and sign honeyamp-vk-music/catalog using an Ed25519 private key stored outside the repo."""

import argparse
import hashlib
import json
import shutil
import time
from pathlib import Path
from cryptography.hazmat.primitives import serialization

SOURCE_ID = "dejid9.catalog"
PLUGIN_ID = "dejid9.vk-music"
PLUGIN_NAME = "VK Music"
RAW_BASE = "https://raw.githubusercontent.com/dejid9/honeyamp-vk-music/feat/wasm/catalog/packages"


def main() -> None:
    parser = argparse.ArgumentParser(description="Sign a honeyamp plugin catalog revision.")
    parser.add_argument("--version", required=True, help="Plugin semver (e.g. 0.6.0)")
    parser.add_argument("--revision", type=int, required=True, help="Strictly increasing revision number")
    parser.add_argument("--hamp", type=Path, required=True, help="Path to dejid9.vk-music-<version>.hamp")
    parser.add_argument(
        "--key",
        type=Path,
        default=Path.home() / ".config" / "honeyamp-vk-music" / "catalog-ed25519.pem",
        help="Path to Ed25519 PKCS#8 PEM private key (keep outside the repo!)",
    )
    parser.add_argument("--days", type=int, default=30, help="Validity window in days (default: 30)")
    args = parser.parse_args()

    repo_root = Path(__file__).resolve().parent.parent
    cat_dir = repo_root / "catalog"
    pkg_dir = cat_dir / "packages"
    pkg_dir.mkdir(parents=True, exist_ok=True)

    filename = f"{PLUGIN_ID}-{args.version}.hamp"
    dst = pkg_dir / filename
    if args.hamp.resolve() != dst.resolve():
        shutil.copy2(args.hamp, dst)

    raw_hamp = dst.read_bytes()
    sha_bytes = hashlib.sha256(raw_hamp).digest()
    sha_arr = list(sha_bytes)
    expires = int(time.time()) + args.days * 86400

    priv = serialization.load_pem_private_key(args.key.read_bytes(), password=None)
    pub = priv.public_key()
    pub_hex = pub.public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw).hex()

    index = {
        "schema": 1,
        "source": SOURCE_ID,
        "revision": args.revision,
        "expires": expires,
        "releases": [
            {
                "id": PLUGIN_ID,
                "version": args.version,
                "url": f"{RAW_BASE}/{filename}",
                "size": len(raw_hamp),
                "sha256": sha_arr,
            }
        ],
        "revoked": [],
    }
    names = {
        "names": [
            {
                "id": PLUGIN_ID,
                "name": PLUGIN_NAME,
                "sha256": sha_arr,
            }
        ],
        "schema": 1,
        "source": SOURCE_ID,
    }

    index_bytes = (json.dumps(index, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    names_bytes = (json.dumps(names, indent=2, ensure_ascii=False) + "\n").encode("utf-8")
    index_sig = priv.sign(index_bytes)
    names_sig = priv.sign(names_bytes)

    (cat_dir / "plugins.json").write_bytes(index_bytes)
    (cat_dir / "plugins.json.sig").write_bytes(index_sig)
    (cat_dir / "plugins.json.names").write_bytes(names_bytes)
    (cat_dir / "plugins.json.names.sig").write_bytes(names_sig)

    pub.verify(index_sig, index_bytes)
    pub.verify(names_sig, names_bytes)

    print(f"Signed revision {args.revision} for {PLUGIN_ID} {args.version}")
    print(f"URL: https://raw.githubusercontent.com/dejid9/honeyamp-vk-music/feat/wasm/catalog/plugins.json")
    print(f"Public key (64 hex): {pub_hex}")
    print(f"SHA-256: {sha_bytes.hex().upper()}")
    print(f"Expires: {expires}")


if __name__ == "__main__":
    main()
