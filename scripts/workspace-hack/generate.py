#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Keep every cargo command of the workspace on one feature set per dependency.

    python3 scripts/workspace-hack/generate.py            # rewrite the generated sections
    python3 scripts/workspace-hack/generate.py --check    # fail if a section is not what the
                                                          # generator writes

Cargo resolves features per command, over the packages the command selects. So `cargo build -p
lore-client -p lore-server` (the binaries alone), `cargo build` (the workspace), `cargo test` (the
unit suite) and `cargo test -p <crate>` (one crate's tests) each build some dependencies with
other features than the others, and every crate above such a dependency then has another
identity: the next command compiles it again instead of reusing it. This script writes generated
sections that make the features the same wherever that changes no shipped code:

1. host: `lore-workspace-hack/Cargo.toml`, build-dependencies. Every dependency compiled for
   the host (build scripts, procedural macros and what they use) whose features differ between
   the commands, with the union of its features. A host library's features change what a build
   script or procedural macro can call at compile time, not the code it emits. A procedural
   macro's own features can change the code it emits, so the script aligns them only where
   `PROC_MACRO_ALLOWED` lists the extra features with the reason the emitted code behaves the
   same. A workspace crate built for the host is left alone. lore-client and lore-server depend
   on the crate, and every other crate's generated tests section names it, so every command
   that builds either, and every test build, has the whole host set.
2. target: `lore-workspace-hack/Cargo.toml`, dependencies. A dependency of the binaries alone
   whose features differ from `cargo build`, only where `TARGET_ALLOWED` lists the
   extra features with the reason they change no code. Every other target feature of a normal
   build is left alone: it decides shipped code. The script lists them.
3. tests: in each workspace crate's `Cargo.toml`, dev-dependencies. Every dependency of the
   crate's own test build whose features differ from the workspace's `cargo test`,
   with that build's features (the workspace crates' `test-util` among them), and the hack
   crate where the crate doesn't depend on it already. Dev-dependencies reach no normal build.
   The packages of the smoke binaries (`SMOKE_PACKAGES`) get no section: they keep no
   dev-dependencies, so that an example of theirs builds without `test-util`, and their tests
   are packages of their own, which get one. `cargo test -p <crate>` then builds every dependency
   as `cargo test` does, and the two share them. The exception is a feature `TESTS_KEPT_OFF`
   keeps off the crate's test build: the generator leaves it off, fails where the crate's test
   build turns it on anyway or where an entry keeps off a feature that is not on, and lists each
   entry that applies.

Every section is for x86-64 Linux only (`CFG`): the unit graph is the host's, and another
platform needs its own run and section. On another host the script refuses to generate, and
`--check` checks the manifests alone (below), not the sections.

On every host, before anything else, the script copies the workspace with its manifests
stripped of the generated sections, as the generation below starts from them, reads the
members' manifests in that copy and fails where a normal or build dependency, for any target,
turns on a test feature (`TEST_FEATURES`), directly or through the features of a member it
names, or where a member's `default` feature does: the unit graphs below are read for x86-64
Linux alone, and a dependency for another target would reach a build that ships there unseen.
Reading the copy keeps a stale generated entry, which cargo rejects, from stopping the
generation that removes it. On x86-64 Linux the check runs again on the sections the generation
wrote in the copy, before anything is written back.

It asks cargo for each command's unit graph (`--unit-graph`, unstable: cargo is told it is
nightly for these calls only with `__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS`; nothing is
compiled), starts from the manifests without the generated sections, and adds entries until no
command differs. It fails where a difference remains that an entry cannot remove, and where the
binaries' build alone (`cargo build -p lore-client -p lore-server --bin lore --bin loreserver`)
or the workspace's `cargo build` turns on a test hook feature (`TEST_HOOKS`), which only test
builds may turn on: the builds that ship build the same packages with the same features. It also
fails where `cargo smoke-binaries` (`SMOKE_ALIAS` in `.cargo/config.toml`) builds a crate
otherwise than the unit tests' build, or misses the binaries or `liblore`. It generates in
a copy of the workspace in a temporary directory, and only once that succeeds writes back the
manifests and the lock file whose text the generation changed, each through a temporary file
renamed over it, so a generation that fails or is stopped while it generates leaves the working
tree as it was. Where one of those files, or the workspace's root manifest, changed in the
working tree while it generated, it fails and writes nothing. `--check` generates the same way,
fails where a manifest differs, and writes nothing.
"""

from __future__ import annotations

import argparse
import contextlib
import functools
import json
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import tomllib
from collections import defaultdict
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path
from urllib.parse import unquote

ROOT = Path(__file__).resolve().parents[2]
HACK = "lore-workspace-hack"
CFG = 'cfg(all(target_os = "linux", target_arch = "x86_64"))'
BEGIN = "# BEGIN generated by scripts/workspace-hack/generate.py: do not edit by hand"
END = "# END generated by scripts/workspace-hack/generate.py"

# Target features of normal builds decide shipped code, so the script aligns them only where a
# feature is known to change none of it. Each entry names why.
TARGET_ALLOWED = {
    # lore-chaos-client's rand_distr turns on num-traits' `libm`, which the smoke and shipped
    # binaries lack. Every use of libm in num-traits 0.2 is under
    # `cfg(all(not(feature = "std"), feature = "libm"))`, and `std` is on in every build here,
    # so the feature only adds the unused `libm` crate to the link: no code changes.
    "num-traits": {"libm"},
}

# Features of procedural macros the host layer aligns, by package, because the code the macro
# emits behaves the same with them. Each entry names why.
PROC_MACRO_ALLOWED = {
    # displaydoc's `std` wraps each `{field}` of a derived `Display` in `__displaydoc_display()`,
    # which returns the field itself for every type that implements `Display`, and calls
    # `display()` on a `Path` or `PathBuf`, which does not implement it: a derive that compiles
    # without the feature formats the same with it. Its `default` turns on `std` and nothing else.
    "displaydoc": {"default", "std"},
}

# Features the tests layer leaves off a crate's test build, by crate and package, because that
# crate's tests need them off. Each entry names why. The crate's test build then compiles the
# package, and every crate above it, separately from the workspace's test build.
TESTS_KEPT_OFF: dict[str, dict[str, set[str]]] = {}

ROUNDS = 8

# The packages of the smoke binaries. Their tests are packages of their own and they keep no
# dev-dependencies, so that building an example of theirs, such as lore-server's `uds-bench`,
# builds them without `test-util` (testing.md, "A crate that holds a smoke binary keeps its tests
# in a package of their own"). The tests layer writes no section into their manifests.
SMOKE_PACKAGES = ("lore-client", "lore-server")
# The features that give a package its test hooks: the workspace crates' and tokio's. A test
# build turns them on through dev-dependencies; a normal build, and so a build that ships, never.
TEST_HOOKS = {"test-util"}
# The features no normal or build dependency in a member's manifest may name: the test hooks, and
# `testing`, the test feature of opentelemetry and opentelemetry_sdk, which the test hooks turn on.
TEST_FEATURES = TEST_HOOKS | {"testing"}
# The tables of a manifest, or of one of its `[target.<cfg>]` tables, whose dependencies reach a
# normal build.
NORMAL_DEPENDENCY_TABLES = ("dependencies", "build-dependencies", "build_dependencies")
# The cargo alias in `.cargo/config.toml` that builds the smoke binaries and `liblore` with the
# unit tests' features, and the target kinds of what it builds that the unit tests' build doesn't.
SMOKE_ALIAS = "smoke-binaries"
SMOKE_ONLY_KINDS = {"bin", "cdylib", "staticlib"}
# What the smoke suite runs and loads, each a target name and kind the alias must build.
SMOKE_TARGETS = {("lore", "bin"), ("loreserver", "bin"), ("lore", "cdylib")}

NORMAL = {
    "bins": ["build", *(arg for p in SMOKE_PACKAGES for arg in ("-p", p)),
             "--bin", "lore", "--bin", "loreserver"],
    "workspace": ["build"],
    "tests": ["test", "--no-run"],
}


@dataclass
class Differences:
    """What still differs between the commands, by unit graph package id.

    `host`: the union of a host package's features, where the commands differ. `tests`: per
    crate, the features of the workspace's test build for each package the crate's test build
    builds otherwise. `target`: the features of `cargo build` for each package the
    binaries' build alone builds otherwise, where `TARGET_ALLOWED` allows the difference; `refused`: the
    features that differ elsewhere. `host_refused`: the features that differ on a host package
    the script leaves alone: a procedural macro's features `PROC_MACRO_ALLOWED` doesn't allow, or
    a workspace crate's. `versions`: the versions of each package name in any of the
    commands. `kept_off`: the `TESTS_KEPT_OFF` features that apply, by crate and package name.
    `kept_on`: a line for each kept-off feature a crate's test build turns on. `test_hooks`: a
    line for each package that a normal build, the binaries' alone (`bins`) or the workspace's,
    builds with a `TEST_HOOKS` feature. `smoke`: a line for each crate build of the `SMOKE_ALIAS` command that
    the workspace's test build doesn't make the same."""

    host: dict[str, set[str]] = field(default_factory=dict)
    tests: dict[str, dict[str, set[str]]] = field(default_factory=dict)
    target: dict[str, set[str]] = field(default_factory=dict)
    refused: dict[str, set[str]] = field(default_factory=dict)
    host_refused: dict[str, set[str]] = field(default_factory=dict)
    versions: dict[str, set[str]] = field(default_factory=dict)
    kept_off: dict[tuple[str, str], set[str]] = field(default_factory=dict)
    kept_on: list[str] = field(default_factory=list)
    test_hooks: list[str] = field(default_factory=list)
    smoke: list[str] = field(default_factory=list)

    def remaining(self) -> list[str]:
        """A line for each package whose features still differ."""
        return ([f"host {pkg_label(p)}" for p in self.host]
                + [f"target {pkg_label(p)}" for p in self.target]
                + [f"{c}: {pkg_label(p)}" for c, d in self.tests.items() for p in d])


def cargo_metadata(*args: str) -> dict:
    """The output of `cargo metadata` with `args` for the workspace at `ROOT`. Fails with cargo's
    error output where cargo fails."""
    out = subprocess.run(["cargo", "metadata", "--format-version", "1", *args], cwd=ROOT,
                         capture_output=True, text=True)
    if out.returncode != 0:
        raise SystemExit(f"cargo metadata {' '.join(args)} failed:\n{out.stderr}")
    return json.loads(out.stdout)


@functools.cache
def member_dirs() -> dict[str, Path]:
    """The directory of each workspace member, by package name, as cargo reports it: a member's
    directory need not be `ROOT / <name>`."""
    meta = cargo_metadata("--no-deps")
    return {p["name"]: Path(p["manifest_path"]).parent for p in meta["packages"]}


def members() -> list[str]:
    """The workspace crates the tests layer writes a section for: every member but the hack
    crate and `SMOKE_PACKAGES`."""
    return sorted(n for n in member_dirs() if n != HACK and n not in SMOKE_PACKAGES)


def manifests(crates: list[str]) -> list[Path]:
    """The manifests that hold generated sections: the hack crate's and each crate's."""
    return [ROOT / HACK / "Cargo.toml"] + [member_dirs()[c] / "Cargo.toml" for c in crates]


def existing_keys() -> dict[str, dict[str, str]]:
    """For each workspace crate, the manifest key under which it already depends on a package,
    by package id: a generated entry for that package must use the same key. The key is the
    declaration's rename where its extern name is the one cargo resolved, else the package
    name."""
    meta = cargo_metadata()
    by_id = {p["id"]: p for p in meta["packages"]}
    out: dict[str, dict[str, str]] = {}
    for node in meta["resolve"]["nodes"]:
        pkg = by_id[node["id"]]
        if pkg["source"] is not None:
            continue
        keys = {}
        for d in node["deps"]:
            decls = [x for x in pkg["dependencies"] if x["name"] == by_id[d["pkg"]]["name"]]
            renamed = (x["rename"] for x in decls
                       if x.get("rename") and x["rename"].replace("-", "_") == d["name"])
            plain = (x["name"] for x in decls if x.get("rename") is None)
            key = next(renamed, None) or next(plain, None)
            if key is not None:
                keys[d["pkg"]] = key
        out[pkg["name"]] = keys
    return out


def unit_graph(args: list[str], target_dir: Path) -> list[dict]:
    """The units of a cargo command. Fails where cargo builds them for a target other than the
    host, as a `build.target` or `CARGO_BUILD_TARGET` makes it: the sections are for cargo's
    default target."""
    env = dict(os.environ)
    env["__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS"] = "nightly"
    env["CARGO_TARGET_DIR"] = str(target_dir)
    out = subprocess.run(["cargo", *args, "-Z", "unstable-options", "--unit-graph"], cwd=ROOT,
                         env=env, capture_output=True, text=True)
    if out.returncode != 0:
        raise SystemExit(f"cargo {' '.join(args)} --unit-graph failed:\n{out.stderr}")
    units = json.loads(out.stdout)["units"]
    targets = sorted({u["platform"] for u in units if u.get("platform") is not None})
    if targets:
        raise SystemExit(f"cargo {' '.join(args)} builds for {', '.join(targets)}: the sections "
                         "are for cargo's default target, so unset build.target and "
                         "CARGO_BUILD_TARGET")
    return units


def unit_graphs(commands: dict[str, list[str]], target_dir: Path) -> dict[str, list[dict]]:
    """The unit graph of each command, asked of cargo at once, each in a target directory of its
    own so that no query waits for another's lock. `cargo metadata` runs first, alone, so that it
    is the one command that rewrites `Cargo.lock` for the manifests as they are, and the queries
    only read it."""
    cargo_metadata()
    with ThreadPoolExecutor(max_workers=min(len(commands), os.cpu_count() or 1)) as pool:
        futures = {k: pool.submit(unit_graph, args, target_dir / k)
                   for k, args in commands.items()}
        return {k: f.result() for k, f in futures.items()}


def host_units(units: list[dict]) -> set[int]:
    host: set[int] = set()
    stack = [i for i, u in enumerate(units)
             if ("custom-build" in u["target"]["kind"] and u["mode"] == "build")
             or "proc-macro" in u["target"]["kind"]]
    while stack:
        i = stack.pop()
        if i not in host:
            host.add(i)
            stack.extend(d["index"] for d in units[i]["dependencies"])
    return host


def lib_features(units: list[dict]) -> tuple[dict[str, set], dict[str, set]]:
    """Features of each package's library unit, on the host and on the target side.

    The target side is every unit reachable from a unit off the host side without passing a
    build script or a procedural macro. A unit both sides share (same features, no
    build-override difference) counts for both."""
    host = host_units(units)
    target_side: set[int] = set()
    stack = [i for i in range(len(units)) if i not in host]
    while stack:
        i = stack.pop()
        if i in target_side:
            continue
        target_side.add(i)
        u = units[i]
        if "proc-macro" in u["target"]["kind"] or "custom-build" in u["target"]["kind"]:
            continue
        stack.extend(d["index"] for d in u["dependencies"])
    h: dict[str, set] = defaultdict(set)
    t: dict[str, set] = defaultdict(set)
    for i, u in enumerate(units):
        kinds = set(u["target"]["kind"])
        if u["mode"] != "build" or not kinds & {"lib", "rlib", "proc-macro"}:
            continue
        feats = frozenset(u["features"])
        if i in host:
            h[u["pkg_id"]].add(feats)
        if i in target_side and "proc-macro" not in kinds:
            t[u["pkg_id"]].add(feats)
    return h, t


def pkg_ref(pkg_id: str) -> tuple[str, str, str | None]:
    """(name, version, workspace member directory relative to `ROOT`, or None) of a unit graph
    package id."""
    src, _, frag = pkg_id.partition("#")
    if "@" in frag:
        name, ver = frag.split("@", 1)
    else:
        name, ver = src.rstrip("/").rsplit("/", 1)[-1], frag
    member = None
    if src.startswith("path+file://"):
        p = Path(unquote(src[len("path+file://"):]))
        if p in member_dirs().values():
            member = p.relative_to(ROOT).as_posix()
    return name, ver, member


def pkg_label(pkg_id: str) -> str:
    name, ver, _ = pkg_ref(pkg_id)
    return f"{name}@{ver}"


def entry_key(name: str, ver: str, versions: dict[str, set[str]]) -> str:
    """The manifest key of a generated entry: the package name, with the version's compatible
    range added where `versions` holds several versions of the package."""
    if len(versions[name]) <= 1:
        return name
    major = ver.split(".")[0] if not ver.startswith("0.") else "0." + ver.split(".")[1]
    return f"{name}-{major.replace('.', '-')}"


def requirement(ver: str) -> str:
    """The version requirement of a generated entry: the semver-compatible range of the locked
    version (`1.54.1` gives `1`, `0.2.19` gives `0.2`), so that a compatible update of the lock
    file leaves the sections as they are. A pre-release keeps its whole version, which a range
    does not match."""
    ver = ver.split("+", 1)[0]
    if "-" in ver:
        return ver
    major, minor, patch = ver.split(".")
    if major != "0":
        return major
    if minor != "0":
        return f"0.{minor}"
    return f"0.0.{patch}"


def toml_entry(key: str, name: str, ver: str, member: str | None, feats: set[str],
               workspace_deps: set[str], from_dir: Path | None) -> str:
    """The manifest line of a dependency; a workspace member's path is relative to `from_dir`,
    the directory of the manifest that holds the line (None where `member` is None)."""
    pkg = f'package = "{name}", ' if key != name else ""
    if member is not None:
        fl = ", ".join(f'"{f}"' for f in sorted(feats))
        if name in workspace_deps and key == name:
            return f"{key} = {{ workspace = true, features = [{fl}] }}"
        path = Path(os.path.relpath(ROOT / member, from_dir)).as_posix()
        return f'{key} = {{ {pkg}path = "{path}", features = [{fl}] }}'
    dflt = "" if "default" in feats else "default-features = false, "
    fl = ", ".join(f'"{f}"' for f in sorted(feats - {"default"}))
    return f'{key} = {{ {pkg}version = "{requirement(ver)}", {dflt}features = [{fl}] }}'


def workspace_dep_names() -> set[str]:
    text = (ROOT / "Cargo.toml").read_text()
    sec = text.split("[workspace.dependencies]", 1)[1].split("\n[", 1)[0]
    return {m.group(1) for m in re.finditer(r"^([A-Za-z0-9_-]+)\s*=", sec, re.M)}


def replace_section(text: str, section: str) -> str:
    """`text` with its generated block holding `section`, appended after a blank line where it
    has none. An empty `section` removes the block, and the blank line before it, so that the
    text ends in one newline."""
    pat = re.compile(re.escape(BEGIN) + r".*?" + re.escape(END) + r"\n?", re.S)
    block = f"{BEGIN}\n{section}{END}\n" if section else ""
    if pat.search(text):
        replaced = pat.sub(lambda _: block, text)
        return replaced if block else replaced.rstrip("\n") + "\n"
    if not block:
        return text
    return text.rstrip("\n") + "\n\n" + block


def strip(text: str) -> str:
    return replace_section(text, "")


def host_differences(graphs: list[list[dict]], d: Differences) -> None:
    """Fill `d.host` and `d.host_refused`: the host packages the graphs build with more than one
    feature set, with the union of their features, split by whether the script aligns them."""
    host_sets: dict[str, set] = defaultdict(set)
    proc_macros: set[str] = set()
    for g in graphs:
        h, _ = lib_features(g)
        for pid, fs in h.items():
            host_sets[pid] |= fs
        proc_macros.update(u["pkg_id"] for u in g if "proc-macro" in u["target"]["kind"])
    for pid, fs in host_sets.items():
        name, _, member = pkg_ref(pid)
        if name == HACK or len(fs) <= 1:
            continue
        union = set().union(*fs)
        extra = union - set.intersection(*map(set, fs))
        if member is not None or (pid in proc_macros
                                  and not extra <= PROC_MACRO_ALLOWED.get(name, set())):
            d.host_refused[pid] = extra
        else:
            d.host[pid] = union


def test_differences(per_crate: dict[str, list[dict]], tests: list[dict], d: Differences) -> None:
    """Fill `d.tests`, `d.kept_off` and `d.kept_on`: per crate, the packages of its test build
    whose features differ from the workspace's test build, less the features `TESTS_KEPT_OFF`
    keeps off it."""
    _, tests_target = lib_features(tests)
    for c, g in per_crate.items():
        _, t = lib_features(g)
        diff = {}
        for pid, fs in t.items():
            name, _, _ = pkg_ref(pid)
            want = tests_target.get(pid)
            if name == HACK or not want:
                continue
            have_f, want_f = set().union(*fs), set().union(*want)
            kept_off = TESTS_KEPT_OFF.get(c, {}).get(name, set())
            if have_f & kept_off:
                d.kept_on.append(f"{c}'s test build turns on {name}'s {sorted(have_f & kept_off)}, "
                                 "which TESTS_KEPT_OFF keeps off it")
            if want_f & kept_off:
                d.kept_off[(c, name)] = want_f & kept_off
            want_f -= kept_off
            if have_f != want_f:
                diff[pid] = want_f
        d.tests[c] = diff


def target_differences(bins: list[dict], workspace: list[dict], d: Differences) -> None:
    """Fill `d.target` and `d.refused`: the packages the binaries' build alone builds with other
    features than `cargo build`, split by whether `TARGET_ALLOWED` allows the difference."""
    _, bins_t = lib_features(bins)
    _, ws_t = lib_features(workspace)
    for pid, fs in bins_t.items():
        want = ws_t.get(pid)
        if not want:
            continue
        have_f, want_f = set().union(*fs), set().union(*want)
        if have_f == want_f:
            continue
        if want_f - have_f <= TARGET_ALLOWED.get(pkg_ref(pid)[0], set()) and have_f <= want_f:
            d.target[pid] = want_f
        else:
            d.refused[pid] = want_f ^ have_f


def differences(target_dir: Path, crates: list[str]) -> Differences:
    commands = dict(NORMAL)
    commands.update({f"crate:{c}": ["test", "--no-run", "-p", c] for c in crates})
    commands[SMOKE_ALIAS] = smoke_alias()
    graphs = unit_graphs(commands, target_dir)
    smoke = graphs.pop(SMOKE_ALIAS)
    per_crate = {c: graphs[f"crate:{c}"] for c in crates}
    versions = defaultdict(set)
    for g in graphs.values():
        for u in g:
            n, v, _ = pkg_ref(u["pkg_id"])
            versions[n].add(v)
    d = Differences(versions=versions)
    host_differences(list(graphs.values()), d)
    test_differences(per_crate, graphs["tests"], d)
    target_differences(graphs["bins"], graphs["workspace"], d)
    d.test_hooks = [line for command in NORMAL if command != "tests"
                    for line in test_hooks_in(command, graphs[command])]
    d.smoke = smoke_differences(smoke, graphs["tests"])
    return d


def test_hooks_in(command: str, units: list[dict]) -> list[str]:
    """A line for each package that the units of the normal build `command` build with a
    `TEST_HOOKS` feature, which no build that ships may turn on."""
    return sorted({f"{command}: {pkg_label(u['pkg_id'])} {sorted(hooks)}"
                   for u in units if (hooks := TEST_HOOKS & set(u["features"]))})


def smoke_alias() -> list[str]:
    """The cargo arguments of `SMOKE_ALIAS` in the workspace's `.cargo/config.toml`."""
    with (ROOT / ".cargo" / "config.toml").open("rb") as f:
        return tomllib.load(f)["alias"][SMOKE_ALIAS]


def unit_key(u: dict) -> tuple:
    """What decides a unit's build, and so its `-C metadata`, apart from its dependencies:
    its package, target, mode, features and profile settings, without the profile's name."""
    profile = {k: v for k, v in u["profile"].items() if k != "name"}
    return (u["pkg_id"], u["target"]["name"], tuple(u["target"]["kind"]), u["mode"],
            tuple(u["features"]), json.dumps(profile, sort_keys=True))


def smoke_differences(smoke: list[dict], tests: list[dict]) -> list[str]:
    """A line for each crate build of the smoke alias's units `smoke` that the unit tests'
    build's units `tests` don't hold, leaving out the binaries and `liblore` it adds
    (`SMOKE_ONLY_KINDS`), and for each of `SMOKE_TARGETS` it doesn't build."""
    built = {unit_key(u) for u in tests}
    targets = {(u["target"]["name"], kind) for u in smoke for kind in u["target"]["kind"]}
    return sorted({f"{pkg_label(u['pkg_id'])} {u['target']['name']} {u['mode']} "
                   f"{sorted(u['features'])}"
                   for u in smoke
                   if not SMOKE_ONLY_KINDS & set(u["target"]["kind"])
                   and unit_key(u) not in built}
                  | {f"no {kind} {name}" for name, kind in SMOKE_TARGETS - targets})


def kept_off_failures(d: Differences) -> list[str]:
    """A line for each kept-off feature a crate's test build turns on, and for each feature an
    entry keeps off that is not to keep off: its crate's test build lacks the package, or the
    workspace's test build doesn't turn the feature on."""
    stale = [f"TESTS_KEPT_OFF keeps nothing off: {c}: {name} {sorted(left)}"
             for c, kept in sorted(TESTS_KEPT_OFF.items()) for name, f in sorted(kept.items())
             if (left := f - d.kept_off.get((c, name), set()))]
    return d.kept_on + stale


def render(host: dict[str, set], crates: dict[str, dict[str, set]], target: dict[str, set],
           versions: dict[str, set[str]], keys: dict[str, dict[str, str]], wsdeps: set[str],
           with_hack: set[str]) -> tuple[str, dict[str, str]]:
    """The hack crate's section and each crate's section, which names the hack crate where the
    crate is in `with_hack`."""
    def registry_lines(entries: dict[str, set]) -> list[str]:
        lines = []
        for pid, feats in sorted(entries.items()):
            name, ver, _ = pkg_ref(pid)
            lines.append(toml_entry(entry_key(name, ver, versions), name, ver, None, feats,
                                    wsdeps, None))
        return lines

    host_lines = registry_lines(host)
    hack_section = (f"[target.'{CFG}'.build-dependencies]\n" + "\n".join(host_lines) + "\n"
                    if host_lines else "")
    target_lines = registry_lines(target)
    if target_lines:
        hack_section += (f"\n[target.'{CFG}'.dependencies]\n" + "\n".join(target_lines)
                         + "\n")
    crate_sections = {}
    for c, entries in crates.items():
        lines = []
        for pid, feats in sorted(entries.items()):
            name, ver, member = pkg_ref(pid)
            key = keys.get(c, {}).get(pid) or entry_key(name, ver, versions)
            lines.append(toml_entry(key, name, ver, member, feats, wsdeps, member_dirs()[c]))
        if c in with_hack:
            lines.append(f"{HACK} = {{ workspace = true }}")
        crate_sections[c] = f"[target.'{CFG}'.dev-dependencies]\n" + "\n".join(lines) + "\n"
    return hack_section, crate_sections


def apply(hack_section: str, crate_sections: dict[str, str]) -> None:
    sections = {ROOT / HACK / "Cargo.toml": hack_section}
    sections.update({member_dirs()[c] / "Cargo.toml": s for c, s in crate_sections.items()})
    for p, section in sections.items():
        old = p.read_text()
        new = replace_section(old, section)
        if new != old:
            p.write_text(new)


def generate(target_dir: Path, crates: list[str]) -> Differences:
    """Write the generated sections into manifests that hold none: add what still differs until
    nothing does. Entries stay once added: an aligned package no longer shows a difference.
    Returns the differences of the manifests as written, in which only the features left alone
    remain."""
    keys = existing_keys()
    wsdeps = workspace_dep_names()
    with_hack = {c for c in crates if not re.search(rf"^{HACK}\s*=",
                                                    (member_dirs()[c] / "Cargo.toml").read_text(),
                                                    re.M)}
    host_all: dict[str, set] = {}
    target_all: dict[str, set] = {}
    crate_all: dict[str, dict[str, set]] = {c: {} for c in crates}
    for r in range(ROUNDS):
        d = differences(target_dir, crates)
        failures = kept_off_failures(d)
        if failures:
            raise SystemExit("\n".join(failures) + "\nA crate's test build must not turn on a "
                             "feature TESTS_KEPT_OFF keeps off it: remove the dependency or "
                             "feature that turns it on, and remove each entry that keeps off a "
                             "feature that is not on.")
        if d.test_hooks:
            raise SystemExit("\n".join(d.test_hooks) + "\nA normal build turns on a feature "
                             "that only test builds may turn on: find the dependency or feature "
                             "that turns it on outside the dev-dependencies.")
        grew = False
        for found, acc in [(d.target, target_all), (d.host, host_all)] + [
                (d.tests[c], crate_all[c]) for c in crates]:
            for pid, f in found.items():
                if not f <= acc.get(pid, set()):
                    acc[pid] = acc.get(pid, set()) | f
                    grew = True
        apply(*render(host_all, crate_all, target_all, d.versions, keys, wsdeps, with_hack))
        print(f"round {r + 1}: {len(host_all)} host packages, {len(target_all)} target packages, "
              f"{sum(len(e) for e in crate_all.values())} crate entries")
        if not grew:
            if d.remaining():
                raise SystemExit("features still differ between commands where an entry "
                                 "cannot align them:\n" + "\n".join(d.remaining()))
            if d.smoke:
                raise SystemExit("\n".join(d.smoke) + f"\nThe `{SMOKE_ALIAS}` alias builds "
                                 "these crates otherwise than the unit tests' build, or misses "
                                 "a target the smoke suite runs: add the package's feature to "
                                 "its `--features`, the dependency's feature to a member's "
                                 "`test-util`, or the target to its selection.")
            return d
    raise SystemExit(f"still growing after {ROUNDS} rounds")


def report(d: Differences) -> None:
    for p, f in d.refused.items():
        print(f"left alone (decides shipped code): {pkg_label(p)} {sorted(f)}")
    for p, f in d.host_refused.items():
        print(f"left alone (may change the code it emits, or a workspace crate): {pkg_label(p)} "
              f"{sorted(f)}")
    for (c, name), f in sorted(d.kept_off.items()):
        print(f"kept off (the crate's tests need it off): {c}: {name} {sorted(f)}")
    print("every command builds each dependency with one feature set"
          + (", apart from those listed above"
             if d.refused or d.host_refused or d.kept_off else ""))


IGNORED = shutil.ignore_patterns("target", ".git", ".lore", ".venv", "__pycache__")


def left_out_of_copy(scratch: Path) -> Callable[[str, list[str]], set[str]]:
    """What the copy of the workspace leaves out: `IGNORED`, and `scratch` where the temporary
    directory lies inside the workspace, so that the copy doesn't copy itself. `scratch` has its
    symbolic links resolved, as the workspace root has."""
    def ignore(src: str, names: list[str]) -> set[str]:
        left_out = set(IGNORED(src, names))
        if Path(src) == scratch.parent:
            left_out.add(scratch.name)
        return left_out
    return ignore


def copy_without_sections(source: Path, originals: dict[Path, str]) -> Callable[[str, str], None]:
    """A copy function for the copy of the workspace: copies a manifest that holds a generated
    section without it, and keeps its text in `originals` by path relative to `source`, so that
    cargo reads no generated entry that names a dependency the workspace no longer has. Copies
    every other file as it is."""
    def copy(src: str, dst: str) -> None:
        if os.path.basename(src) == "Cargo.toml":
            text = Path(src).read_text()
            if BEGIN in text:
                originals[Path(os.path.relpath(src, source))] = text
                Path(dst).write_text(strip(text))
                return
        shutil.copy2(src, dst)
    return copy


def generated_files(crates: list[str], held: list[Path]) -> list[Path]:
    """The files a generation rewrites, relative to the workspace root: the manifests that get a
    section, those in `held`, which held one, so that a manifest that no longer gets one loses
    it, and the lock file cargo updates as it reads them."""
    return list(dict.fromkeys([*(p.relative_to(ROOT) for p in manifests(crates)), *held,
                               Path("Cargo.lock")]))


@contextlib.contextmanager
def copy_of_workspace(scratch: Path) -> Iterator[dict[Path, str]]:
    """Copy the workspace to `scratch / "workspace"`, each manifest without its generated
    section (`copy_without_sections`), and point `ROOT` and `member_dirs` at the copy until the
    block ends. Yields the text of each manifest that held a section, by path relative to the
    workspace root. The copy's path has its symbolic links resolved, as the paths cargo reports
    for its members have."""
    global ROOT
    source = ROOT
    scratch = scratch.resolve()
    ROOT = scratch / "workspace"
    member_dirs.cache_clear()
    try:
        originals: dict[Path, str] = {}
        shutil.copytree(source, ROOT, ignore=left_out_of_copy(scratch), symlinks=True,
                        copy_function=copy_without_sections(source, originals))
        yield originals
    finally:
        ROOT = source
        member_dirs.cache_clear()


def regenerate(scratch: Path) -> tuple[Differences, dict[Path, str], dict[Path, str]]:
    """Generate the sections in a copy of the workspace under `scratch` (`copy_of_workspace`),
    whose manifests hold none when cargo first reads them. Returns the differences left, the
    text of each file a generation rewrites and of the root manifest as copied from the working
    tree, and the new text of each file whose text the generation changed, by path relative to
    the workspace root. Nothing in the working tree is written: fails where
    `refuse_manifest_test_features` fails, before generating and again on the sections the
    generation wrote, and before generating where a file it rewrites is a symbolic link out of
    the copy."""
    with copy_of_workspace(scratch) as originals:
        refuse_manifest_test_features()
        crates = members()
        files = generated_files(crates, list(originals))
        linked_out = sorted(rel.as_posix() for rel in files
                            if not (ROOT / rel).resolve().is_relative_to(ROOT))
        if linked_out:
            raise SystemExit("files a generation rewrites link out of the workspace:\n"
                             + "\n".join(linked_out))
        before = {rel: originals[rel] if rel in originals else (ROOT / rel).read_text()
                  for rel in [Path("Cargo.toml"), *files]}
        d = generate(scratch / "target", crates)
        refuse_manifest_test_features()
        after = {rel: (ROOT / rel).read_text() for rel in files}
        return d, before, {rel: text for rel, text in after.items() if text != before[rel]}


def replace_text(path: Path, text: str) -> None:
    """Replace `path` with a file holding `text`, keeping its mode: the text is written whole to
    a temporary file of its own beside it, which is closed and then renamed over it. A failure,
    or a stop, before the rename removes the temporary file and leaves `path` as it was."""
    fd, tmp = tempfile.mkstemp(prefix=f".{path.name}.workspace-hack-", dir=path.parent)
    try:
        with os.fdopen(fd, "w") as f:
            f.write(text)
        shutil.copymode(path, tmp)
        os.replace(tmp, path)
    except BaseException:
        Path(tmp).unlink(missing_ok=True)
        raise


def write_sections(scratch: Path) -> None:
    """Rewrite the generated sections: write back each file whose text the generation changed,
    each through `replace_text`, and leave the others, with their modification times, as they
    are. Fails, and writes nothing, where a file a generation rewrites, or the root manifest,
    changed in the working tree while it generated."""
    d, before, changed = regenerate(scratch)
    edited = sorted(rel.as_posix() for rel, text in before.items()
                    if (ROOT / rel).read_text() != text)
    if edited:
        raise SystemExit("changed in the working tree while generating; run "
                         "scripts/workspace-hack/generate.py again:\n" + "\n".join(edited))
    for rel, text in changed.items():
        replace_text(ROOT / rel, text)
    report(d)


def stale_sections(scratch: Path) -> tuple[Differences, list[str]]:
    """The differences left after generating, and the manifests whose generated sections differ
    from what the script writes, relative to the workspace root. Writes nothing."""
    d, _, changed = regenerate(scratch)
    return d, sorted(rel.as_posix() for rel in changed if rel.name == "Cargo.toml")


def check_sections(scratch: Path) -> None:
    """Fail where a generated section differs from what the script writes. Writes nothing."""
    d, stale = stale_sections(scratch)
    report(d)
    if stale:
        raise SystemExit("stale generated sections; run scripts/workspace-hack/generate.py:\n"
                         + "\n".join(stale))


def manifest(path: Path) -> dict:
    """The manifest at `path`, parsed."""
    with path.open("rb") as f:
        return tomllib.load(f)


def normal_dependencies(data: dict) -> list[tuple[str, str, dict]]:
    """Each normal or build dependency the manifest `data` declares, for any target: the table
    that holds it, its key and its entry as a table."""
    tables = [(name, data.get(name, {})) for name in NORMAL_DEPENDENCY_TABLES]
    tables += [(f"target.'{cfg}'.{name}", platform_tables.get(name, {}))
               for cfg, platform_tables in data.get("target", {}).items()
               for name in NORMAL_DEPENDENCY_TABLES]
    return [(table, key, entry if isinstance(entry, dict) else {"version": entry})
            for table, deps in tables for key, entry in deps.items()]


def inherited_entry(key: str, entry: dict, workspace_deps: dict) -> dict:
    """The `[workspace.dependencies]` entry the dependency `key` with `entry` inherits, as a
    table, or an empty one where it inherits none."""
    inherited = workspace_deps.get(key, {}) if entry.get("workspace") else {}
    return inherited if isinstance(inherited, dict) else {"version": inherited}


def dependency_package(key: str, entry: dict, workspace_deps: dict) -> str:
    """The name of the package the dependency `key` with `entry` names."""
    return (entry.get("package") or inherited_entry(key, entry, workspace_deps).get("package")
            or key)


def dependency_features(key: str, entry: dict, workspace_deps: dict) -> set[str]:
    """The features the dependency `key` with `entry` turns on: those it names, those of the
    entry it inherits, and `default` unless either sets `default-features = false`."""
    inherited = inherited_entry(key, entry, workspace_deps)
    features = set(entry.get("features", [])) | set(inherited.get("features", []))
    defaults = all(e.get("default-features", e.get("default_features", True))
                   for e in (entry, inherited))
    return features | ({"default"} if defaults else set())


def test_features_turned_on(package: str, requested: set[str], manifests_of: dict[str, dict],
                            workspace_deps: dict) -> list[str]:
    """The test features (`TEST_FEATURES`) that `requested`, features of `package`, turn on,
    each as the chain of features that reaches it: those it names, and those the features it
    names turn on, in `package` and in the members it depends on, whose manifests
    `manifests_of` holds by package name. A package that isn't a member is read by its
    features' names alone."""
    found = []
    seen = set()
    pending = [(package, feature, f"{package}/{feature}") for feature in requested]
    while pending:
        package, feature, chain = pending.pop()
        if (package, feature) in seen:
            continue
        seen.add((package, feature))
        if feature in TEST_FEATURES:
            found.append(chain)
        data = manifests_of.get(package)
        if data is None:
            continue
        dependencies = {key: entry for _, key, entry in normal_dependencies(data)}
        for value in data.get("features", {}).get(feature, []):
            if value.startswith("dep:"):
                continue
            if "/" not in value:
                pending.append((package, value, f"{chain} -> {package}/{value}"))
                continue
            key, dep_feature = value.split("/", 1)
            key = key.removesuffix("?")
            dep = (dependency_package(key, dependencies[key], workspace_deps)
                   if key in dependencies else key)
            pending.append((dep, dep_feature, f"{chain} -> {dep}/{dep_feature}"))
    return found


def manifest_test_features() -> list[str]:
    """A line for each normal or build dependency in a member's manifest, for any target, that
    turns on a test feature (`TEST_FEATURES`), directly or through a member's features, and for
    each member whose `default` feature does, among the members `cargo metadata` reports at
    `ROOT`. Reads the manifests alone, so it holds on every host."""
    manifests_of = {name: manifest(d / "Cargo.toml") for name, d in member_dirs().items()}
    workspace_deps = manifest(ROOT / "Cargo.toml").get("workspace", {}).get("dependencies", {})
    lines = []
    for name, data in manifests_of.items():
        lines += [f"{name}: {chain}" for chain in test_features_turned_on(
            name, {"default"}, manifests_of, workspace_deps)]
        for table, key, entry in normal_dependencies(data):
            dep = dependency_package(key, entry, workspace_deps)
            features = dependency_features(key, entry, workspace_deps)
            lines += [f"{name}: [{table}] {key}: {chain}" for chain in test_features_turned_on(
                dep, features, manifests_of, workspace_deps)]
    return sorted(set(lines))


def refuse_manifest_test_features() -> None:
    """Fail where `manifest_test_features` finds a dependency or a member's `default` that turns
    on a test feature."""
    found = manifest_test_features()
    if found:
        raise SystemExit("\n".join(found) + "\nA normal or build dependency turns on a test "
                         "feature, which only dev-dependencies may: move the feature to the "
                         "dev-dependencies.")


def host_is_linux_x86_64() -> bool:
    return platform.system() == "Linux" and platform.machine() == "x86_64"


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--check", action="store_true",
                    help="fail if a generated section is not what the generator writes, and "
                         "write nothing")
    a = ap.parse_args()
    signal.signal(signal.SIGTERM, lambda signum, frame: sys.exit(128 + signum))
    with tempfile.TemporaryDirectory(prefix="workspace-hack-") as scratch:
        if host_is_linux_x86_64():
            run = check_sections if a.check else write_sections
            run(Path(scratch))
            return
        with copy_of_workspace(Path(scratch)):
            refuse_manifest_test_features()
    if a.check:
        print("the generated sections are for x86-64 Linux: not checked on this host")
        return
    raise SystemExit("the generated sections are for x86-64 Linux: generate them there")


if __name__ == "__main__":
    sys.exit(main())
