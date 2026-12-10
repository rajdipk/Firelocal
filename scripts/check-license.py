#!/usr/bin/env python3
"""Fail if any package drifts from the project license: MIT OR Apache-2.0.

Checks that every manifest declares the same SPDX expression and that the
license-text copies shipped inside each package match the files at the repo
root. Run from anywhere: python3 scripts/check-license.py
"""

from __future__ import annotations

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SPDX = "MIT OR Apache-2.0"
TEXTS = ["LICENSE-MIT", "LICENSE-APACHE"]

# Directories that must ship their own copy of both license texts.
COPIES = [
    "firelocal-core",
    "firelocal-cli",
    "firelocal-wasm",
    "bindings/js",
    "bindings/python",
]


def declared(path: Path) -> str | None:
    text = path.read_text(encoding="utf-8")
    if path.suffix == ".json":
        return json.loads(text).get("license")
    if path.suffix == ".csproj":
        m = re.search(r"<PackageLicenseExpression>(.*?)</PackageLicenseExpression>", text)
    else:  # Cargo.toml / pyproject.toml
        m = re.search(r'^license\s*=\s*"([^"]*)"', text, re.M)
    return m.group(1) if m else None


def main() -> int:
    errors = []

    for name in TEXTS:
        if not (ROOT / name).is_file():
            errors.append(f"missing {name} at the repo root")
    if (ROOT / "LICENSE").exists():
        errors.append("a root LICENSE file exists; use LICENSE-MIT and LICENSE-APACHE")

    manifests = [
        *ROOT.glob("firelocal-*/Cargo.toml"),
        ROOT / "bindings/js/Cargo.toml",
        ROOT / "bindings/python/Cargo.toml",
        ROOT / "bindings/python/pyproject.toml",
        ROOT / "bindings/js/package.json",
        *ROOT.glob("bindings/js/npm/*/package.json"),
        ROOT / "firelocal-wasm/package.json",
        ROOT / "bindings/dotnet/FireLocal/FireLocal.csproj",
    ]
    for path in manifests:
        got = declared(path)
        if got != SPDX:
            errors.append(f"{path.relative_to(ROOT)}: license is {got!r}, expected {SPDX!r}")

    for d in COPIES:
        for name in TEXTS:
            copy = ROOT / d / name
            if not copy.is_file():
                errors.append(f"{d}/{name} is missing")
            elif copy.read_bytes() != (ROOT / name).read_bytes():
                errors.append(f"{d}/{name} differs from the root copy")

    # npm only auto-includes a file named exactly LICENSE, so these must be listed.
    for path in [ROOT / "bindings/js/package.json", *ROOT.glob("bindings/js/npm/*/package.json")]:
        files = json.loads(path.read_text(encoding="utf-8")).get("files", [])
        for name in TEXTS:
            if name not in files:
                errors.append(f"{path.relative_to(ROOT)}: \"files\" does not list {name}")

    dart = (ROOT / "bindings/dart/LICENSE").read_text(encoding="utf-8")
    for name in TEXTS:
        if (ROOT / name).read_text(encoding="utf-8") not in dart:
            errors.append(f"bindings/dart/LICENSE does not contain the text of {name}")

    for e in errors:
        print(f"license check: {e}", file=sys.stderr)
    if not errors:
        print(f"license check: all packages are {SPDX}")
    return 1 if errors else 0


if __name__ == "__main__":
    sys.exit(main())
