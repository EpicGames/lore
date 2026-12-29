#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Drive the stress suite for node ID changes between revisions: the exhaustive matrices, the
fixed-seed scenarios, and campaigns of random batches on seeds drawn from the campaign's.

Run by hand, on Linux; see README.md beside this file. Every run but `build` and `self-check`, which
runs the harness's self-checks in the foreground, writes to <results>/<mode>-<time>-<pid>/: one log
per process with its command line, and summary.txt with the violation classes, the processes that
failed other than by finding violations, and coverage, across every process.
"""

import argparse
import contextlib
import json
import os
import random
import re
import shlex
import signal
import subprocess
import sys
import time
from collections import Counter, defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent

VIOLATION = re.compile(r"^VIOLATION (\S+): ")
SHORTFALL = re.compile(r"^SHORTFALL ")
COVERAGE = re.compile(r"^COVERAGE (.+) (\d+)$")
RUN = re.compile(r"^RUN (.+) (ok|failed)$")

# How many of the logs that found a violation class the summary names.
NAMED_LOGS = 5

# Seconds a matrix or scenarios process, or a campaign process past its chunk, may run unless
# `--process-timeout` says otherwise: 4 hours, and 12 hours for the matrix's merge part, which took
# over five hours on a shared 44-core machine.
PROCESS_TIMEOUT = 14400
MERGE_PART_TIMEOUT = 43200

# What the harness exits with: 0 clean, 1 violations. Any other code, or 1 with no violation
# printed, is a failure of the process.
CLEAN, VIOLATIONS = 0, 1

# The harness processes started and not reaped yet; whatever reaps one removes it. Each runs in a
# session of its own, which a Ctrl-C at the terminal doesn't reach, so `stop_live` kills their groups.
LIVE = set()

# The signals that stop the runner, unless ignored.
STOPS = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)


def target_dir():
    """The target directory cargo uses here: `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR`,
    `build.target-dir`, else `target`, as `scripts/build-both.py` finds it."""
    out = subprocess.run(["cargo", "metadata", "--format-version", "1", "--no-deps"], cwd=REPO,
                         stdout=subprocess.PIPE, check=True).stdout
    return Path(json.loads(out)["target_directory"])


def harness_path():
    return target_dir() / "debug" / "examples" / "renumber_stress"


def positive(value):
    """An argument above 0."""
    number = int(value)
    if number <= 0:
        raise argparse.ArgumentTypeError(f"{value} is not above 0")
    return number


def default_jobs():
    """An eighth, at least one, of `RUST_TEST_THREADS` where it is a positive number, else of the
    CPUs of this process's affinity."""
    threads = os.environ.get("RUST_TEST_THREADS", "")
    count = int(threads) if threads.isdecimal() else 0
    return max(1, (count or len(os.sched_getaffinity(0))) // 8)


class Run:
    def __init__(self, args, mode):
        self.args = args
        self.root = Path(args.results) / f"{mode}-{time.strftime('%Y%m%d-%H%M%S')}-{os.getpid()}"
        self.root.mkdir(parents=True, exist_ok=True)
        self.processes = 0
        self.violations = Counter()
        self.violation_logs = defaultdict(list)
        self.failures = []
        self.coverage = Counter()
        self.batches = Counter()
        self.shortfalls = 0
        self.seed = None
        print(f"{mode} {self.root}", flush=True)

    def log_path(self, label):
        self.processes += 1
        return self.root / f"{self.processes:05d}-{label}.log"

    def start(self, command, log):
        """Start `command` in a process group of its own, its command line and output to `log`, and
        record it in `LIVE`, holding a stop signal until it is recorded (`stops_held`)."""
        with open(log, "ab") as output:
            output.write((shlex.join(command) + "\n").encode())
            output.flush()
            with stops_held():
                process = subprocess.Popen(command, cwd=REPO, stdout=output, stderr=subprocess.STDOUT,
                                           start_new_session=True)
                LIVE.add(process)
            return process

    def finish(self, process, log, timeout):
        """Wait for `process`, killing its group past `timeout` seconds, and read its log."""
        try:
            code = process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            kill_group(process)
            process.wait()
            code = None
        LIVE.discard(process)
        self.read(log, code)

    def read(self, log, code):
        """Count what `log` reports, reading it a line at a time and naming at most `NAMED_LOGS`
        logs for each violation class, and record the process as failed where `code` says it was
        killed past its time, exited with a code other than 0 and 1, or exited 1 with no violation
        printed."""
        found = False
        with open(log, errors="replace") as lines:
            for line in lines:
                line = line.rstrip("\n")
                if match := VIOLATION.match(line):
                    found = True
                    name = match.group(1)
                    if name not in self.violations:
                        print(f"  {log.name}: {name}", flush=True)
                    self.violations[name] += 1
                    logs = self.violation_logs[name]
                    if len(logs) < NAMED_LOGS and log.name not in logs:
                        logs.append(log.name)
                elif SHORTFALL.match(line):
                    self.shortfalls += 1
                elif match := COVERAGE.match(line):
                    self.coverage[match.group(1)] += int(match.group(2))
                elif match := RUN.match(line):
                    self.batches[match.group(2)] += 1
        if code is None:
            self.failures.append(f"{log.name}: killed past its time")
        elif code not in (CLEAN, VIOLATIONS):
            self.failures.append(f"{log.name}: exited {code}")
        elif code == VIOLATIONS and not found:
            self.failures.append(f"{log.name}: exited {code} with no violation printed")

    def summary(self):
        lines = [f"processes {self.processes}", f"batches ok {self.batches['ok']} failed {self.batches['failed']}"]
        if self.seed is not None:
            lines.append(f"campaign seed {self.seed}")
        lines.append(f"violation classes {len(self.violations)}, "
                     f"each with up to {NAMED_LOGS} of the logs that found it")
        for name, count in self.violations.most_common():
            lines.append(f"  {name} {count}: {' '.join(self.violation_logs[name])}")
        lines.append(f"shortfalls {self.shortfalls}")
        lines.append(f"harness failures {len(self.failures)}")
        lines.extend(f"  {failure}" for failure in self.failures)
        lines.append("coverage")
        lines.extend(f"  {name} {count}" for name, count in sorted(self.coverage.items()))
        text = "\n".join(lines) + "\n"
        (self.root / "summary.txt").write_text(text)
        print(text, end="", flush=True)
        return 1 if self.violations or self.failures else 0


def build(_args):
    """The harness in the `dev` build."""
    command = ["cargo", "build", "-p", "lore-revision", "--example", "renumber_stress"]
    return subprocess.call(command, cwd=REPO)


def harness(args, *arguments):
    """The command line running the harness with `arguments`, passing `--no-renumbering` on."""
    renumbering = ["--no-renumbering"] if args.no_renumbering else []
    return [str(args.harness), *arguments, *renumbering]


def require_harness(args):
    args.harness = harness_path()
    if not args.harness.exists():
        sys.exit(f"{args.harness} is missing: run `{sys.argv[0]} build` first")


def matrix(args, run=None):
    require_harness(args)
    run = run or Run(args, "matrix")
    for part in ("line", "merge"):
        log = run.log_path(f"matrix-{part}")
        timeout = args.process_timeout or (MERGE_PART_TIMEOUT if part == "merge" else PROCESS_TIMEOUT)
        run.finish(run.start(harness(args, "matrix", "--part", part), log), log, timeout)
    return run


def scenarios(args, run=None):
    require_harness(args)
    run = run or Run(args, "scenarios")
    log = run.log_path("scenarios")
    run.finish(run.start(harness(args, "scenarios"), log), log, args.process_timeout or PROCESS_TIMEOUT)
    return run


def campaign(args, run=None):
    """Processes of `renumber_stress campaign`, `--jobs` at a time, each for `--chunk` seconds on a
    seed drawn from the campaign's, until `--minutes` are up."""
    require_harness(args)
    run = run or Run(args, "campaign")
    run.seed = args.seed
    seeds = random.Random(args.seed)
    print(f"campaign seed {args.seed}", flush=True)
    end = time.monotonic() + args.minutes * 60
    running = []
    while time.monotonic() < end or running:
        while time.monotonic() < end and len(running) < args.jobs:
            seed = seeds.getrandbits(63)
            log = run.log_path(f"campaign-{seed}")
            command = harness(args, "campaign", "--seconds", str(args.chunk), "--seed", str(seed))
            running.append((run.start(command, log), log, time.monotonic()))
        time.sleep(1)
        for entry in list(running):
            process, log, started = entry
            overdue = time.monotonic() - started > args.chunk + (args.process_timeout or PROCESS_TIMEOUT)
            if process.poll() is not None or overdue:
                running.remove(entry)
                run.finish(process, log, 0)
    return run


def everything(args):
    run = Run(args, "all")
    matrix(args, run)
    scenarios(args, run)
    campaign(args, run)
    return run


@contextlib.contextmanager
def stops_held():
    """Hold each stop signal not ignored that arrives in the block, and raise the first held once
    the block ends, so a process started there is recorded before the runner stops."""
    held = []
    handlers = {stop: signal.signal(stop, lambda number, _frame: held.append(number))
                for stop in STOPS if signal.getsignal(stop) is not signal.SIG_IGN}
    try:
        yield
    finally:
        for stop, handler in handlers.items():
            signal.signal(stop, handler)
        for number in held[:1]:
            signal.raise_signal(number)


def kill_group(process):
    """Kill the process group of `process`, which may have ended already."""
    try:
        os.killpg(process.pid, signal.SIGKILL)
    except ProcessLookupError:
        pass


def stop_live():
    """Kill the process group of each process in `LIVE`, then reap each process, ignoring a second
    interrupt meanwhile."""
    for stop in STOPS:
        signal.signal(stop, signal.SIG_IGN)
    for process in LIVE:
        kill_group(process)
    for process in LIVE:
        process.wait()
    LIVE.clear()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("mode", choices=["build", "self-check", "matrix", "scenarios", "campaign", "all"])
    parser.add_argument("--minutes", type=positive, default=30, help="the campaign's time")
    parser.add_argument("--jobs", type=positive, default=default_jobs(),
                        help="campaign processes at once")
    parser.add_argument("--chunk", type=positive, default=600, help="seconds each campaign process runs")
    parser.add_argument("--seed", type=int, default=random.SystemRandom().getrandbits(63),
                        help="the seed the campaign draws its processes' seeds from")
    parser.add_argument("--process-timeout", type=positive, default=None,
                        help="seconds a matrix or scenarios process, or a campaign process past its chunk, "
                             f"may run: by default {MERGE_PART_TIMEOUT} for the matrix's merge part, "
                             f"{PROCESS_TIMEOUT} otherwise")
    parser.add_argument("--no-renumbering", action="store_true",
                        help="run only the cases that change no node ID, passed on to the harness")
    parser.add_argument("--results", default=None,
                        help="where the results go, by default renumber-stress/results in the target directory")
    args = parser.parse_args()
    if args.mode in ("build", "self-check") and args.no_renumbering:
        parser.error(f"--no-renumbering applies to the modes that run cases, not to {args.mode}")
    for stop in (signal.SIGTERM, signal.SIGHUP):
        if signal.getsignal(stop) is not signal.SIG_IGN:
            signal.signal(stop, lambda number, _frame: sys.exit(128 + number))
    if args.mode == "build":
        return build(args)
    if args.mode == "self-check":
        require_harness(args)
        return subprocess.call(harness(args, "self-check"), cwd=REPO)
    if args.results is None:
        args.results = str(target_dir() / "renumber-stress" / "results")
    try:
        run = {"matrix": matrix, "scenarios": scenarios, "campaign": campaign, "all": everything}[args.mode](args)
    finally:
        stop_live()
    return run.summary()


if __name__ == "__main__":
    sys.exit(main())
