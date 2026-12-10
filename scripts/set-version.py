#!/usr/bin/env python3
"""Set one version across every published package, or check they agree.

    python3 scripts/set-version.py 0.2.0     # bump everything
    python3 scripts/set-version.py --check v0.2.0   # CI: tag must match
"""
import json
import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CARGO = ["firelocal-core/Cargo.toml", "firelocal-cli/Cargo.toml", "bindings/js/Cargo.toml",
         "bindings/python/Cargo.toml"]
PACKAGE_JSON = ["bindings/js/package.json", *sorted(
    str(p.relative_to(ROOT)) for p in (ROOT / "bindings/js/npm").glob("*/package.json"))]
PYPROJECT = "bindings/python/pyproject.toml"
PY_INIT = "bindings/python/firelocal/__init__.py"


def versions():
    found = {}
    for f in CARGO:
        m = re.search(r'^version = "([^"]+)"', (ROOT / f).read_text(), re.M)
        found[f] = m.group(1)
    for f in PACKAGE_JSON:
        found[f] = json.loads((ROOT / f).read_text())["version"]
    found[PYPROJECT] = re.search(r'^version = "([^"]+)"', (ROOT / PYPROJECT).read_text(), re.M).group(1)
    found[PY_INIT] = re.search(r'^__version__ = "([^"]+)"', (ROOT / PY_INIT).read_text(), re.M).group(1)
    return found


def set_version(v):
    for f in CARGO:
        p = ROOT / f
        text = re.sub(r'^version = "[^"]+"', f'version = "{v}"', p.read_text(), count=1, flags=re.M)
        # Keep the CLI's dependency on the core crate in lockstep.
        text = re.sub(r'(firelocal-core = \{ path = "[^"]+", version = )"[^"]+"', rf'\1"{v}"', text)
        p.write_text(text)
    for f in PACKAGE_JSON:
        p = ROOT / f
        data = json.loads(p.read_text())
        data["version"] = v
        p.write_text(json.dumps(data, indent=2) + "\n")
    for f, pat in [(PYPROJECT, r'^version = "[^"]+"'), (PY_INIT, r'^__version__ = "[^"]+"')]:
        p = ROOT / f
        key = "version" if f == PYPROJECT else "__version__"
        p.write_text(re.sub(pat, f'{key} = "{v}"', p.read_text(), count=1, flags=re.M))


def main():
    args = sys.argv[1:]
    if len(args) == 2 and args[0] == "--check":
        want = args[1].removeprefix("refs/tags/").removeprefix("v")
        bad = {f: v for f, v in versions().items() if v != want}
        if bad:
            for f, v in bad.items():
                print(f"::error file={f}::version {v} != tag {want}")
            sys.exit(1)
        print(f"all packages at {want}")
    elif len(args) == 1 and re.fullmatch(r"\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?", args[0]):
        set_version(args[0])
        print(f"set version {args[0]}; run `cargo update -w` to refresh Cargo.lock")
    else:
        print(__doc__)
        sys.exit(2)


if __name__ == "__main__":
    main()
