#!/usr/bin/env python3
"""Fail if a release binary still embeds a build-machine path.

Usage: check-release-paths.py BINARY PREFIX [PREFIX...]

Rust strips symbols but keeps panic locations and C-library __FILE__ strings.
Release builds remap those prefixes; this check is the backstop.
"""

import sys
from pathlib import Path


def main() -> int:
    if len(sys.argv) < 3:
        print(__doc__, file=sys.stderr)
        return 2
    binary = Path(sys.argv[1])
    data = binary.read_bytes()
    lowered = data.lower()
    failed = False
    for prefix in sys.argv[2:]:
        variants = {prefix, prefix.replace("\\", "/"), prefix.replace("/", "\\")}
        for variant in variants:
            index = data.find(variant.encode())
            if index < 0:
                index = lowered.find(variant.lower().encode())
            if index >= 0:
                failed = True
                start = max(0, index - 80)
                context = data[start : index + 200].decode("utf-8", "replace")
                print(f"found build path {variant!r} at offset {index}:\n{context}\n")
                break
    if failed:
        return 1
    print(f"{binary}: no build-machine paths found")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
