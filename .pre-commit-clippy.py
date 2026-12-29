#!/usr/bin/env python

import os
import subprocess
import sys

import dev

if os.name == "nt":
    # On Windows and if present, remove git for Windows' bin directory from the PATH, as this contains
    # link.exe, which overrides MSVC's link.exe
    split = os.environ["PATH"].split(os.pathsep)
    removed = [path for path in split if not path.lower().endswith(r"git\usr\bin")]
    os.environ["PATH"] = os.pathsep.join(removed)

# The workspace's lint, the one `python3 dev.py check` runs (`dev.LINT`), through the compiler
# wrapper's script, with the Python that runs this hook.
result = subprocess.run([sys.executable, *dev.LINT], cwd=dev.ROOT)

exit(result.returncode)
