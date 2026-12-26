"""Collects the license texts of the crates linked into theater-core and audio-worker.

Usage: rust_licenses.py           writes licenses/rust-crates.txt
       rust_licenses.py --check   fails if that file does not match Cargo.lock
Reads the sources Cargo has already fetched. Nothing is downloaded.
"""
import hashlib
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "licenses/rust-crates.txt"
TARGET = "x86_64-unknown-linux-gnu"
FILES = re.compile(r"(licen[sc]e|copying|copyright|notice|unlicense)", re.I)
RULE = "=" * 78
# Crates that ship no license text. What is known about them is stated instead.
MISSING = {
    "unicode-casefold": (
        "The package and its repository (https://github.com/lfairy/unicode-casefold)\n"
        "contain no license text and no copyright line. Cargo.toml declares\n"
        '    license = "MIT/Apache-2.0"\n'
        '    authors = ["Chris Wong <lambda.fairy@gmail.com>"]\n'
        "It is used here under the Apache License, Version 2.0, whose text appears in\n"
        "this file. Its tables are generated from the Unicode Character Database 9.0.0;\n"
        "the Unicode license is in unicode.txt beside this file."
    ),
}


def cargo(*args):
    return subprocess.run(
        ["cargo", *args, "--locked", "--offline"], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout


def linked():
    """Name and version of every third-party crate that ends up in the two programs."""
    tree = cargo("tree", "-p", "theater-core", "-p", "audio-worker", "-e", "normal,no-proc-macro",
                 "--target", TARGET, "--prefix", "none", "-f", "{p}")
    found = set()
    for line in tree.splitlines():
        part = line.replace(" (*)", "").split()
        if len(part) == 2:  # crates of this workspace also show their path
            found.add((part[0], part[1].removeprefix("v")))
    return sorted(found)


def main():
    meta = json.loads(cargo("metadata", "--format-version", "1", "--filter-platform", TARGET))
    packages = {(p["name"], p["version"]): p for p in meta["packages"]}
    crates = linked()
    texts = {}
    table = []
    for key in crates:
        p = packages[key]
        name = " ".join(key)
        table.append(f"{name:<34}{p['license']}\n{'':<34}{p['repository'] or ''}")
        folder = Path(p["manifest_path"]).parent
        files = sorted(f for f in folder.rglob("*") if f.is_file() and FILES.match(f.name)
                       and f.suffix not in (".rs", ".py", ".sh"))
        if not files:
            if key[0] not in MISSING:
                sys.exit(f"{name}: no license text; look into it and add it to MISSING")
            texts[name] = (MISSING[key[0]], [name])
            continue
        for f in files:
            text = f.read_text(encoding="utf-8").replace("\r\n", "\n").strip("\n")
            digest = hashlib.sha256(" ".join(text.split()).encode()).hexdigest()
            texts.setdefault(digest, (text, []))[1].append(f"{name} ({f.relative_to(folder)})")
    out = [
        "Licenses of the Rust crates linked into theater-core and audio-worker",
        f"\n{len(crates)} crates. Written by scripts/rust_licenses.py from the packages on crates.io.",
        "Where a crate offers a choice of licenses, all the texts it ships are reproduced.",
        "The Rust standard library is covered by rust-std.html.\n",
        *table,
    ]
    for text, users in texts.values():
        out += ["", RULE, *users, RULE, "", text]
    result = "\n".join(out) + "\n"
    if "--check" in sys.argv[1:]:
        if OUT.read_text(encoding="utf-8") != result:
            sys.exit(f"{OUT} is out of date; run scripts/rust_licenses.py")
    else:
        OUT.write_text(result, encoding="utf-8")
    print(f"{len(crates)} crates, {len(texts)} texts")


main()
