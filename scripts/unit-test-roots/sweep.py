#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Measures what a crate's unit tests cost to build at each binary count, to choose the count.

    sweep.py <crate dir> <table.json>... [--jobs 44,12] [--edit <file in tests/unit/>]

Every build is `python3 scripts/lore-crate-flags/cargo.py test --no-run -p <crate>`, through the
compiler wrapper that developers and CI's change-request validation build with. Its options change
how much generic code each binary compiles again, so its times don't compare with those of a plain
`cargo test --no-run`. The crate's directory is in the root of this script's repository, where that
command builds.

It first builds the crate's tests, untimed, so that a timed build finds everything but the unit test
binaries built. For each table, a table of `generate.py` with the binary count to measure, it writes
the crate's roots from the table and, for each job count of `--jobs`, removes the artifacts of the
crate's unit test binaries (`unit` and `unit_*`: their fingerprints, executables and incremental
directories), a plain build's among them, and times the build, which then compiles those binaries
and nothing else. With `--edit`, it then appends a comment line to that file and times the rebuild
at the same job count, which compiles the binary that holds it, and takes the line out again. Last,
it writes the roots from the crate's own table again and builds them.

Each measurement is the wall time, the CPU time of the build's processes (user and system), and on
Linux the peak of the sum of their resident set sizes, sampled every quarter of a second. It runs on
Unix. Compare the counts at the job counts developers and CI build with: each binary compiles again
the generic code its tests reach, so more binaries finish sooner only where they reach different
code.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import resource
import shutil
import subprocess
import sys
import threading
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
CRATE_FLAGS = ROOT / "scripts" / "lore-crate-flags" / "cargo.py"


def descendants(root: int) -> list[int]:
    """`root` and every process below it, from /proc."""
    children: dict[int, list[int]] = {}
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        try:
            stat = Path(f"/proc/{name}/stat").read_text(encoding="utf-8")
        except OSError:
            continue
        parent = int(stat[stat.rindex(")") + 2 :].split()[1])
        children.setdefault(parent, []).append(int(name))
    found, todo = [], [root]
    while todo:
        pid = todo.pop()
        found.append(pid)
        todo += children.get(pid, [])
    return found


def resident_kib(pid: int) -> int:
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="utf-8").splitlines():
            if line.startswith("VmRSS:"):
                return int(line.split()[1])
    except OSError:
        pass
    return 0


def timed(command: list[str], env: dict[str, str]) -> dict[str, float]:
    """Runs `command` and answers its wall time, the CPU time of its processes and, on Linux, the
    peak of their summed resident set sizes. Fails when the command fails."""
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    process = subprocess.Popen(command, env=env, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    peak = [0]
    done = threading.Event()

    def sample() -> None:
        while not done.is_set():
            peak[0] = max(peak[0], sum(resident_kib(pid) for pid in descendants(process.pid)))
            done.wait(0.25)

    sampler = threading.Thread(target=sample, daemon=True)
    if os.path.isdir("/proc"):
        sampler.start()
    _, errors = process.communicate()
    done.set()
    if sampler.is_alive():
        sampler.join()
    wall = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    if process.returncode != 0:
        sys.exit(f"{' '.join(command)} failed:\n{errors.decode(errors='replace')}")
    return {
        "wall_s": round(wall, 1),
        "cpu_s": round(after.ru_utime - before.ru_utime + after.ru_stime - before.ru_stime, 1),
        "peak_gib": round(peak[0] / 1024 / 1024, 2),
    }


def build_dir() -> Path:
    """The directory cargo, run in the repository's root as the compiler wrapper's script runs it,
    builds intermediate artifacts in: the `build_directory` that `cargo metadata` reports, else its
    `target_directory`."""
    metadata = json.loads(subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps"],
        cwd=ROOT, check=True, capture_output=True, text=True,
    ).stdout)
    return Path(metadata.get("build_directory") or metadata["target_directory"])


def unit_test_binary(fingerprint: Path) -> str | None:
    """The name of the unit test binary (`unit` or `unit_*`) whose fingerprint is in the directory
    `fingerprint`, if it holds one."""
    for file in fingerprint.iterdir():
        match = re.fullmatch(r"test-integration-test-(unit(?:_\w+)?)", file.name)
        if match:
            return match.group(1)
    return None


def remove_unit_test_binaries(profile_dir: Path, package: str) -> list[str]:
    """Removes the fingerprints, executables and incremental directories of `package`'s unit test
    binaries, so that the next build compiles them from nothing, and answers their names. It reads
    both of cargo's layouts of a build directory: `build/<package>/<hash>/` for each unit, and
    `.fingerprint/` beside `deps/`. Every incremental directory of a crate named `unit` goes too:
    another package's `unit` binary keeps its fingerprint, so it isn't compiled again."""
    removed = []
    for unit in (profile_dir / "build" / package).glob("*"):
        if (unit / "fingerprint").is_dir() and (name := unit_test_binary(unit / "fingerprint")):
            shutil.rmtree(unit)
            removed.append(name)
    for fingerprint in (profile_dir / ".fingerprint").glob(f"{package}-*"):
        stem, hash_ = fingerprint.name.rsplit("-", 1)
        if stem != package or not (name := unit_test_binary(fingerprint)):
            continue
        shutil.rmtree(fingerprint)
        for executable in (profile_dir / "deps").glob(f"{name}-{hash_}*"):
            executable.unlink()
        removed.append(name)
    for incremental in (profile_dir / "incremental").glob("unit*-*"):
        if incremental.name.rsplit("-", 1)[0] in set(removed) | {"unit"}:
            shutil.rmtree(incremental, ignore_errors=True)
    return sorted(set(removed))


def write_roots(crate: Path, table: Path | None) -> None:
    command = [sys.executable, str(HERE / "generate.py"), str(crate)]
    if table is not None:
        command += ["--table", str(table)]
    subprocess.run(command, check=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("crate", type=Path, help="the crate's directory, such as lore-revision")
    parser.add_argument("tables", type=Path, nargs="+", help="tables of generate.py, one per binary count")
    parser.add_argument("--jobs", default="44,12", help="the build job counts to measure the cold build and the rebuild at")
    parser.add_argument("--edit", type=Path, help="a file in the crate's tests/unit/ to time the rebuild after an edit of")
    args = parser.parse_args()
    crate = args.crate.resolve()
    if crate.parent != ROOT:
        parser.error(f"{crate} is not a crate's directory in {ROOT}, where the builds run")
    build = [sys.executable, str(CRATE_FLAGS), "test", "--no-run", "-p", crate.name]
    profile_dir = build_dir() / "debug"
    edit = args.edit.resolve() if args.edit else None
    results = []
    subprocess.run(build, check=True)
    try:
        for table in args.tables:
            binaries = len(json.loads(table.read_text(encoding="utf-8"))["binaries"])
            write_roots(crate, table)
            for jobs in [int(jobs) for jobs in args.jobs.split(",")]:
                removed = remove_unit_test_binaries(profile_dir, crate.name)
                if not removed:
                    sys.exit(f"no unit test binary of {crate.name} found in {profile_dir} to remove")
                env = dict(os.environ, CARGO_BUILD_JOBS=str(jobs))
                cold = timed(build, env)
                results.append({"binaries": binaries, "jobs": jobs, "step": "cold", "removed": removed, **cold})
                print(json.dumps(results[-1]), flush=True)
                if edit is not None:
                    original = edit.read_bytes()
                    try:
                        with edit.open("a", encoding="utf-8", newline="\n") as file:
                            file.write("// An edit that sweep.py takes out again.\n")
                        rebuild = timed(build, env)
                    finally:
                        edit.write_bytes(original)
                    results.append({"binaries": binaries, "jobs": jobs, "step": "edit", "file": str(edit), **rebuild})
                    print(json.dumps(results[-1]), flush=True)
    finally:
        write_roots(crate, None)
        subprocess.run(build, check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    print(f"\nBuilt through {CRATE_FLAGS.relative_to(ROOT)}:")
    print(f"{'binaries':>8} {'step':>6} {'jobs':>4} {'wall s':>8} {'CPU s':>8} {'peak GiB':>8}")
    for result in results:
        print(f"{result['binaries']:>8} {result['step']:>6} {result.get('jobs', ''):>4} "
              f"{result['wall_s']:>8} {result['cpu_s']:>8} {result['peak_gib']:>8}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
