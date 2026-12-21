#!/usr/bin/env python

import os
import subprocess

if os.name == "nt":
    # On Windows and if present, remove git for Windows' bin directory from the PATH, as this contains
    # link.exe, which overrides MSVC's link.exe
    split = os.environ["PATH"].split(os.pathsep)
    removed = [path for path in split if not path.lower().endswith(r"git\usr\bin")]
    os.environ["PATH"] = os.pathsep.join(removed)

# `-D warnings` denies rustc's and clippy's warnings in the workspace's members. `build.warnings`
# denies every lint warning, cargo's own lints such as `unused_dependencies` among them, of every
# package built from a path: the members and the crates under `vendor/`.
result = subprocess.run(
    [
        "cargo",
        "clippy",
        "--all-targets",
        "--config",
        'build.warnings="deny"',
        "--",
        "-D",
        "warnings",
        "--no-deps",
    ]
)

exit(result.returncode)
