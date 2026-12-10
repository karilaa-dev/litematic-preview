#!/usr/bin/env python3
"""Fail unless a release tag names the workspace version.

usage: check-release-tag.py TAG [Cargo.toml]
"""
import sys
import tomllib


def main(argv: list[str]) -> int:
    if len(argv) not in (2, 3):
        print(__doc__.strip(), file=sys.stderr)
        return 2
    tag = argv[1]
    manifest = argv[2] if len(argv) == 3 else "Cargo.toml"
    with open(manifest, "rb") as f:
        version = tomllib.load(f)["workspace"]["package"]["version"]
    if tag != f"v{version}":
        print(f"Tag {tag} must match Cargo.toml version v{version}", file=sys.stderr)
        return 1
    print(f"Tag {tag} matches Cargo.toml")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
