#!/usr/bin/env python3
# Copyright lowRISC and contributors.
# Licensed under the Apache License, Version 2.0, see LICENSE for details.
# SPDX-License-Identifier: Apache-2.0

"""Give files the lowRISC copyright header.

`nix fmt` runs this on every file it formats, so a file without the header
gets one, and the formatting check in `nix flake check` fails on a file that
lacks it. The header goes at the top of the file, after any `#!` line, in the
file's own comment style. Files REUSE.toml annotates (vendored and generated
files) and the licence texts are left alone.

A file that already has some other copyright or licence notice at its top is
reported rather than changed: it needs a person to decide which notice is
right, or to annotate it in REUSE.toml.

Usage: headers.py [--check] [FILE...]
  FILE     files to give the header, relative to the repository root, which
           must be the current directory; all the files git tracks if none
  --check  report files without the header instead of changing them
"""

import fnmatch
import os
import subprocess
import sys
import tomllib

# REUSE-IgnoreStart
HEADER = [
    "Copyright lowRISC and contributors.",
    "Licensed under the Apache License, Version 2.0, see LICENSE for details.",
    "SPDX-License-Identifier: Apache-2.0",
]
# Signs that a file's top carries a notice of its own.
NOTICE_WORDS = ("Copyright", "SPDX-", "License")
# REUSE-IgnoreEnd

# How the header is written in each kind of file. treefmt.nix lists the same
# files for the formatter.
LINE_COMMENT = {
    ".rs": "//",
    ".js": "//",
    ".wit": "//",
    ".toml": "#",
    ".yml": "#",
    ".yaml": "#",
    ".nix": "#",
    ".py": "#",
    ".sh": "#",
    ".sv": "//",
    ".hjson": "//",
    ".tcl": "#",
}
LINE_COMMENT_NAMES = {".envrc": "#", ".gitignore": "#"}
HTML_COMMENT = {".md", ".svg", ".html"}

ALWAYS_EXEMPT = ["LICENSE", "LICENSES/*"]


def header_for(path):
    name = os.path.basename(path)
    ext = os.path.splitext(name)[1]
    prefix = LINE_COMMENT_NAMES.get(name) or LINE_COMMENT.get(ext)
    if prefix:
        return [f"{prefix} {line}" for line in HEADER]
    if ext in HTML_COMMENT:
        return ["<!--", *HEADER, "-->"]
    return None


def exemptions():
    with open("REUSE.toml", "rb") as f:
        reuse = tomllib.load(f)
    patterns = list(ALWAYS_EXEMPT)
    for annotation in reuse.get("annotations", []):
        paths = annotation["path"]
        patterns += [paths] if isinstance(paths, str) else paths
    return patterns


def tracked_files():
    out = subprocess.run(
        ["git", "ls-files", "-z"], capture_output=True, text=True, check=True
    ).stdout
    return [f for f in out.split("\0") if f and os.path.isfile(f)]


def main(args):
    check = "--check" in args
    files = [a for a in args if a != "--check"] or tracked_files()
    exempt = exemptions()
    problems = []
    for path in files:
        rel = os.path.normpath(os.path.relpath(path))
        if any(fnmatch.fnmatchcase(rel, p) for p in exempt):
            continue
        header = header_for(rel)
        if header is None:
            problems.append(f"{rel}: no comment style known for this kind of file")
            continue
        with open(path, encoding="utf-8") as f:
            text = f.read()
        lines = text.splitlines()
        shebang = lines[:1] if lines and lines[0].startswith("#!") else []
        body = lines[len(shebang) :]
        if body[: len(header)] == header:
            continue
        top = "\n".join(body[:10])
        if check or any(word in top for word in NOTICE_WORDS):
            problems.append(f"{rel}: does not start with the lowRISC header")
            continue
        rest = text.split("\n", 1)[1] if shebang else text
        new = "".join(line + "\n" for line in shebang + header) + "\n" + rest
        with open(path, "w", encoding="utf-8") as f:
            f.write(new)
    if problems:
        print("\n".join(problems), file=sys.stderr)
        print(
            "\nEvery file must start with:\n\n"
            + "\n".join(f"// {line}" for line in HEADER)
            + "\n\nin its own comment style; `nix fmt` adds it where a file has"
            " no notice of its own. Vendored and generated files are annotated"
            " in REUSE.toml instead.",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
