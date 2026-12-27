# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests for `scripts/workspace-hack/generate.py`: the helpers that read cargo's package ids and
write manifest entries, the rules that decide which features it aligns, the rounds a generation
runs until nothing differs, and how it writes the working tree: a failed generation and a check
leave it as it was, and a generation keeps an edit made while it runs."""

import functools
import importlib.util
import json
import os
import stat
import subprocess
import sys
from pathlib import Path

import pytest
from test_utils import symlink_or_skip

SCRIPT = Path(__file__).resolve().parents[1] / "workspace-hack" / "generate.py"
_spec = importlib.util.spec_from_file_location("workspace_hack_generate", SCRIPT)
generate = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = generate
_spec.loader.exec_module(generate)

REGISTRY = "registry+https://github.com/rust-lang/crates.io-index"


@pytest.mark.smoke
def test_package_ids_name_their_package_version_and_member(monkeypatch):
    root = Path("/work/My Projects/lore")
    monkeypatch.setattr(generate, "ROOT", root)
    monkeypatch.setattr(generate, "member_dirs", lambda: {"lore-storage": root / "lore-storage"})
    assert generate.pkg_ref(f"{REGISTRY}#tokio@1.54.1") == ("tokio", "1.54.1", None)
    member = "path+file:///work/My%20Projects/lore/lore-storage#0.16.2-nightly"
    assert generate.pkg_ref(member) == ("lore-storage", "0.16.2-nightly", "lore-storage")
    other = "path+file:///work/My%20Projects/lore/vendor/quinn#quinn@0.11.9"
    assert generate.pkg_ref(other) == ("quinn", "0.11.9", None)


@pytest.mark.smoke
def test_requirements_take_the_compatible_range_of_the_locked_version():
    assert generate.requirement("1.54.1") == "1"
    assert generate.requirement("0.2.19") == "0.2"
    assert generate.requirement("0.0.3") == "0.0.3"
    assert generate.requirement("1.2.3+build.5") == "1"
    assert generate.requirement("1.0.0-rc.1") == "1.0.0-rc.1"


@pytest.mark.smoke
def test_entry_keys_tell_versions_of_one_package_apart():
    versions = {"syn": {"2.0.119", "1.0.109"}, "regex-automata": {"0.4.18", "0.1.10"},
                "tokio": {"1.54.1"}}
    assert generate.entry_key("tokio", "1.54.1", versions) == "tokio"
    assert generate.entry_key("syn", "2.0.119", versions) == "syn-2"
    assert generate.entry_key("regex-automata", "0.4.18", versions) == "regex-automata-0-4"


@pytest.mark.smoke
def test_entries_name_default_features_packages_and_workspace_members(monkeypatch):
    root = Path("/work/lore")
    monkeypatch.setattr(generate, "ROOT", root)
    assert generate.toml_entry("tokio", "tokio", "1.54.1", None, {"default", "rt"}, set(), None) \
        == 'tokio = { version = "1", features = ["rt"] }'
    assert generate.toml_entry("syn-2", "syn", "2.0.119", None, {"full"}, set(), None) \
        == 'syn-2 = { package = "syn", version = "2", default-features = false, features = ["full"] }'
    assert generate.toml_entry("lore-base", "lore-base", "0.16.2", "lore-base", {"test-util"},
                               {"lore-base"}, root / "lore-io") \
        == 'lore-base = { workspace = true, features = ["test-util"] }'
    assert generate.toml_entry("lore-aws", "lore-aws", "0.16.2", "lore-aws", {"test-util"},
                               set(), root / "lore-server") \
        == 'lore-aws = { path = "../lore-aws", features = ["test-util"] }'


@pytest.mark.smoke
def test_existing_keys_take_the_name_each_crate_declares(monkeypatch):
    """A generated entry takes the key under which the crate already declares the package: the
    rename whose extern name is the one cargo resolved, else the package name."""
    crate = "path+file:///w/crate#0.1.0"
    foo, bar, qux = (f"{REGISTRY}#{name}@1.0.0" for name in ("foo", "bar", "qux"))
    registry = [{"id": p, "name": p.split("#")[1].split("@")[0], "source": REGISTRY,
                 "dependencies": []} for p in (foo, bar, qux)]
    declared = [{"name": "foo", "rename": "my-foo"}, {"name": "bar", "rename": None},
                {"name": "qux", "rename": "old-qux"}, {"name": "qux", "rename": None}]
    meta = {
        "packages": [{"id": crate, "name": "crate", "source": None,
                      "dependencies": declared}] + registry,
        "resolve": {"nodes": [{"id": crate, "deps": [{"pkg": foo, "name": "my_foo"},
                                                     {"pkg": bar, "name": "bar"},
                                                     {"pkg": qux, "name": "qux"}]}]
                    + [{"id": p, "deps": []} for p in (foo, bar, qux)]},
    }
    monkeypatch.setattr(generate, "cargo_metadata", lambda *args: meta)
    assert generate.existing_keys() == {"crate": {foo: "my-foo", bar: "bar", qux: "qux"}}


@pytest.mark.smoke
def test_the_smoke_binaries_packages_get_no_tests_section(monkeypatch):
    """The packages of the smoke binaries keep no dev-dependencies, so that their examples build
    without `test-util`; their test packages get the section."""
    names = ["lore-client", "lore-client-tests", "lore-server", "lore-server-tests", "lore-storage",
             generate.HACK]
    monkeypatch.setattr(generate, "member_dirs", lambda: {n: Path("/w") / n for n in names})
    assert generate.members() == ["lore-client-tests", "lore-server-tests", "lore-storage"]


@pytest.mark.smoke
def test_sections_are_appended_replaced_and_stripped():
    manifest = '[package]\nname = "x"\n'
    added = generate.replace_section(manifest, "[dev-dependencies]\na = 1\n")
    assert added == (manifest + "\n" + generate.BEGIN + "\n[dev-dependencies]\na = 1\n"
                     + generate.END + "\n")
    replaced = generate.replace_section(added, "[dev-dependencies]\nb = 2\n")
    assert "b = 2" in replaced and "a = 1" not in replaced
    assert generate.strip(replaced) == manifest
    assert generate.strip(manifest) == manifest


@pytest.mark.smoke
def test_kept_off_features_fail_where_turned_on_or_not_on(monkeypatch):
    monkeypatch.setattr(generate, "TESTS_KEPT_OFF", {"crate-a": {"dep": {"test-util"}}})

    def differences(kept_off, kept_on):
        return generate.Differences(kept_off=kept_off, kept_on=kept_on)

    assert generate.kept_off_failures(differences({("crate-a", "dep"): {"test-util"}}, [])) == []
    assert len(generate.kept_off_failures(differences({}, []))) == 1
    turned_on = differences({("crate-a", "dep"): {"test-util"}}, ["crate-a turns on test-util"])
    assert generate.kept_off_failures(turned_on) == ["crate-a turns on test-util"]


@pytest.mark.smoke
def test_a_normal_build_with_a_test_hook_feature_is_named():
    member = "path+file:///w/lore-base#0.16.2-nightly"
    units = [
        {"pkg_id": f"{REGISTRY}#tokio@1.54.1", "features": ["rt", "test-util"]},
        {"pkg_id": member, "features": ["default"]},
        {"pkg_id": member, "features": ["test-util"]},
    ]
    assert generate.test_hooks_in("bins", units) == [
        "bins: lore-base@0.16.2-nightly ['test-util']",
        "bins: tokio@1.54.1 ['test-util']",
    ]
    assert generate.test_hooks_in("workspace", units[1:2]) == []


@pytest.mark.smoke
def test_a_crate_the_smoke_alias_builds_otherwise_than_the_test_build_is_named():
    member = "path+file:///w/lore-base#0.16.2-nightly"
    client = "path+file:///w/lore-client#0.16.2-nightly"

    def unit(pkg_id, name, kind, features, profile="test"):
        return {
            "pkg_id": pkg_id,
            "target": {"name": name, "kind": [kind]},
            "mode": "build",
            "features": features,
            "profile": {"name": profile, "opt_level": "3"},
        }

    server = "path+file:///w/lore-server#0.16.2-nightly"
    capi = "path+file:///w/lore-capi#0.16.2-nightly"
    tests = [unit(member, "lore_base", "lib", ["test-util"])]
    targets = [
        unit(client, "lore", "bin", ["test-util"], profile="dev"),
        unit(server, "loreserver", "bin", ["test-util"], profile="dev"),
        unit(capi, "lore", "cdylib", ["default"], profile="dev"),
    ]
    same = [unit(member, "lore_base", "lib", ["test-util"], profile="dev"), *targets]
    assert generate.smoke_differences(same, tests) == []
    without = [unit(member, "lore_base", "lib", [], profile="dev"), *targets]
    assert generate.smoke_differences(without, tests) == [
        "lore-base@0.16.2-nightly lore_base build []"
    ]
    assert generate.smoke_differences(same[:-1], tests) == ["no cdylib lore"]


@pytest.mark.smoke
def test_a_normal_dependency_that_turns_on_a_test_feature_on_any_target_is_named(
    monkeypatch, scratch_dir
):
    root = scratch_dir("workspace-hack-manifests", create=True)
    manifests = {
        "Cargo.toml": """
[workspace.dependencies]
tokio = { version = "1", features = ["test-util"] }
member-b = { path = "member-b" }
""",
        "member-a/Cargo.toml": """
[package]
name = "member-a"

[target.'cfg(windows)'.dependencies]
tokio = { workspace = true }

[build-dependencies]
member-b = { workspace = true, features = ["bench"] }

[dev-dependencies]
member-b = { workspace = true, features = ["test-util"] }
""",
        "member-b/Cargo.toml": """
[package]
name = "member-b"

[features]
default = ["fast"]
fast = []
bench = ["test-util"]
test-util = ["otel?/testing"]

[dependencies]
otel = { package = "opentelemetry", version = "0.31", optional = true }
""",
        "member-c/Cargo.toml": """
[package]
name = "member-c"

[features]
default = ["member-b/bench"]

[dependencies]
member-b = { workspace = true }
""",
    }
    for rel, text in manifests.items():
        (root / rel).parent.mkdir(parents=True, exist_ok=True)
        (root / rel).write_text(text)
    monkeypatch.setattr(generate, "ROOT", root)
    monkeypatch.setattr(generate, "member_dirs", lambda: {
        name: root / name for name in ("member-a", "member-b", "member-c")})
    assert generate.manifest_test_features() == [
        "member-a: [build-dependencies] member-b: member-b/bench -> member-b/test-util",
        ("member-a: [build-dependencies] member-b: member-b/bench -> member-b/test-util"
         " -> opentelemetry/testing"),
        "member-a: [target.'cfg(windows)'.dependencies] tokio: tokio/test-util",
        "member-c: member-c/default -> member-b/bench -> member-b/test-util",
        ("member-c: member-c/default -> member-b/bench -> member-b/test-util"
         " -> opentelemetry/testing"),
    ]


@pytest.mark.smoke
def test_the_workspace_manifests_turn_on_no_test_feature_outside_the_dev_dependencies():
    assert generate.manifest_test_features() == []


def _member_dirs(path_of_root):
    """A stand-in for `member_dirs`, cached as it is, that places a crate and the hack crate
    under the path `path_of_root` gives for the workspace root."""
    return functools.cache(lambda: {name: path_of_root(generate.ROOT) / name
                                    for name in ("crate", generate.HACK)})


def _workspace(monkeypatch, scratch_dir) -> list[Path]:
    """A scratch workspace of the root manifest, a crate's manifest, the lock file and the hack
    crate's manifest, each with a known text and time, that the generator's file handling reads
    in place of the repository's. Each text is a TOML comment, so the manifest check reads the
    manifests as declaring nothing."""
    root = scratch_dir("workspace-hack-root", create=True)
    files = [root / "Cargo.toml", root / "crate" / "Cargo.toml", root / "Cargo.lock",
             root / generate.HACK / "Cargo.toml"]
    for p in files:
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(f"# original {p.name}\n")
        os.utime(p, ns=(1_000_000_000, 1_000_000_000))
    monkeypatch.setattr(generate, "ROOT", root)
    monkeypatch.setattr(generate, "member_dirs", _member_dirs(lambda r: r))
    return files


def _generating(rewrite: dict[str, str]):
    """A stand-in for `generate` that rewrites the files of the copy it runs in, by path
    relative to the workspace root, and returns no difference."""
    def fake(target_dir, crates):
        for rel, text in rewrite.items():
            (generate.ROOT / rel).write_text(text)
        return generate.Differences()
    return fake


def _failing_generation(rewrite: dict[str, str]):
    """A stand-in for `generate` that rewrites the files of the copy it runs in, as `_generating`
    does, and then fails."""
    generating = _generating(rewrite)

    def fake(target_dir, crates):
        generating(target_dir, crates)
        raise SystemExit("cargo failed")
    return fake


def _unchanged(files: list[Path], *changed: Path) -> None:
    for p in files:
        if p not in changed:
            assert p.read_text() == f"# original {p.name}\n"
            assert p.stat().st_mtime_ns == 1_000_000_000


@pytest.mark.smoke
def test_a_failed_generation_leaves_the_working_tree_as_it_was(monkeypatch, scratch_dir):
    files = _workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "generate", _failing_generation(
        {"Cargo.toml": "", "crate/Cargo.toml": "", "Cargo.lock": "",
         f"{generate.HACK}/Cargo.toml": ""}))
    with pytest.raises(SystemExit):
        generate.write_sections(scratch_dir("workspace-hack-scratch", create=True))
    _unchanged(files)


@pytest.mark.smoke
def test_the_check_names_a_stale_manifest_and_writes_nothing(monkeypatch, scratch_dir):
    files = _workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "generate", _generating(
        {"crate/Cargo.toml": "# regenerated\n", "Cargo.lock": "relocked\n"}))
    _, stale = generate.stale_sections(scratch_dir("workspace-hack-scratch", create=True))
    assert stale == ["crate/Cargo.toml"]
    with pytest.raises(SystemExit):
        generate.check_sections(scratch_dir("workspace-hack-scratch-2", create=True))
    _unchanged(files)


@pytest.mark.smoke
def test_writing_rewrites_only_the_files_whose_text_changed(monkeypatch, scratch_dir):
    files = _workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "generate", _generating(
        {"crate/Cargo.toml": "# regenerated\n",
         f"{generate.HACK}/Cargo.toml": "# original Cargo.toml\n"}))
    generate.write_sections(scratch_dir("workspace-hack-scratch", create=True))
    assert files[1].read_text() == "# regenerated\n"
    _unchanged(files, files[1])


@pytest.mark.smoke
def test_writing_through_a_scratch_directory_behind_a_symbolic_link(monkeypatch, scratch_dir):
    """A generation in a scratch directory reached through a symbolic link rewrites the changed
    file. The stand-in for `member_dirs` reports the copy's members by their resolved paths, as
    cargo does."""
    files = _workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "member_dirs", _member_dirs(Path.resolve))
    monkeypatch.setattr(generate, "generate", _generating({"crate/Cargo.toml": "# regenerated\n"}))
    scratch = scratch_dir("workspace-hack-scratch", create=True)
    (scratch / "real").mkdir()
    symlink_or_skip(scratch / "link", "real")
    generate.write_sections(scratch / "link")
    assert files[1].read_text() == "# regenerated\n"
    _unchanged(files, files[1])


@pytest.mark.smoke
def test_writing_through_a_scratch_directory_inside_the_workspace(monkeypatch, scratch_dir):
    """A generation in a scratch directory inside the workspace leaves the scratch directory out
    of the copy and rewrites the changed file."""
    files = _workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "generate", _generating({"crate/Cargo.toml": "# regenerated\n"}))
    scratch = generate.ROOT / ".tmp" / "workspace-hack-scratch"
    scratch.mkdir(parents=True)
    generate.write_sections(scratch)
    assert not (scratch / "workspace" / ".tmp" / "workspace-hack-scratch").exists()
    assert files[1].read_text() == "# regenerated\n"
    _unchanged(files, files[1])


@pytest.mark.smoke
@pytest.mark.parametrize("edited", ["Cargo.toml", f"{generate.HACK}/Cargo.toml"])
def test_writing_keeps_an_edit_made_in_the_working_tree_while_generating(monkeypatch,
                                                                        scratch_dir, edited):
    """A manifest edited in the working tree while the generator runs keeps the edit: the write
    fails and writes no file. The root manifest is one the generation reads only, the hack
    crate's one it rewrites."""
    files = _workspace(monkeypatch, scratch_dir)
    path = generate.ROOT / edited
    rewrite = _generating({"crate/Cargo.toml": "# regenerated\n"})

    def edit_while_generating(target_dir, crates):
        path.write_text("edited\n")
        return rewrite(target_dir, crates)

    monkeypatch.setattr(generate, "generate", edit_while_generating)
    with pytest.raises(SystemExit):
        generate.write_sections(scratch_dir("workspace-hack-scratch", create=True))
    assert path.read_text() == "edited\n"
    _unchanged(files, path)


def _stale_workspace(monkeypatch, scratch_dir) -> tuple[list[Path], str]:
    """The workspace of `_workspace`, with a generated section in the crate's manifest that
    names a dependency the workspace no longer has, and a stand-in for `member_dirs` that fails,
    as cargo does, while a manifest still holds one. Returns the files and that manifest's
    text."""
    files = _workspace(monkeypatch, scratch_dir)
    stale = (f"# original Cargo.toml\n\n{generate.BEGIN}\n[dev-dependencies]\n"
             f"gone = {{ workspace = true }}\n{generate.END}\n")
    files[1].write_text(stale)

    @functools.cache
    def member_dirs_as_cargo_reads_them():
        if generate.BEGIN in (generate.ROOT / "crate" / "Cargo.toml").read_text():
            raise SystemExit("cargo metadata failed")
        return {name: generate.ROOT / name for name in ("crate", generate.HACK)}

    monkeypatch.setattr(generate, "member_dirs", member_dirs_as_cargo_reads_them)
    return files, stale


@pytest.mark.smoke
def test_generation_starts_from_manifests_without_a_stale_generated_section(monkeypatch,
                                                                          scratch_dir):
    """Cargo rejects a manifest whose generated section names a dependency the workspace no
    longer has, so the copy's manifests lose their sections before cargo first reads them, the
    manifest check's reading included. Through `main()` on x86-64 Linux: the check on the stale
    tree reaches the generation, the writing run rewrites the manifest, and the check then
    passes."""
    files, stale = _stale_workspace(monkeypatch, scratch_dir)
    generations = []

    def generating(target_dir, crates):
        generations.append(crates)
        return _generating({"crate/Cargo.toml": "# regenerated\n"})(target_dir, crates)

    monkeypatch.setattr(generate, "generate", generating)
    monkeypatch.setattr(generate, "host_is_linux_x86_64", lambda: True)
    monkeypatch.setattr(sys, "argv", ["generate.py", "--check"])
    with pytest.raises(SystemExit):
        generate.main()
    assert generations == [["crate"]]
    assert files[1].read_text() == stale
    _unchanged(files, files[1])
    monkeypatch.setattr(sys, "argv", ["generate.py"])
    generate.main()
    assert files[1].read_text() == "# regenerated\n"
    _unchanged(files, files[1])
    monkeypatch.setattr(sys, "argv", ["generate.py", "--check"])
    generate.main()


@pytest.mark.smoke
def test_writing_removes_the_section_of_a_manifest_that_no_longer_gets_one(monkeypatch,
                                                                         scratch_dir):
    """A manifest that holds a generated section but no longer gets one, such as that of a
    package of the smoke binaries, loses the section."""
    files = _workspace(monkeypatch, scratch_dir)
    smoke = generate.ROOT / "lore-server" / "Cargo.toml"
    smoke.parent.mkdir()
    smoke.write_text(f"original Cargo.toml\n\n{generate.BEGIN}\n[dev-dependencies]\n"
                     f"lore-server = {{ workspace = true }}\n{generate.END}\n")
    monkeypatch.setattr(generate, "generate", _generating({}))
    generate.write_sections(scratch_dir("workspace-hack-scratch", create=True))
    assert generate.BEGIN not in smoke.read_text()
    _unchanged(files)


@pytest.mark.smoke
def test_the_check_refuses_a_manifest_linked_out_of_the_workspace(monkeypatch, scratch_dir):
    """A manifest that is a symbolic link out of the workspace would take the writes in the copy
    to the link's target, so the check fails before generating, and the target keeps its text
    and time."""
    files = _workspace(monkeypatch, scratch_dir)
    outside = scratch_dir("workspace-hack-outside", create=True) / "Cargo.toml"
    outside.write_text("# original Cargo.toml\n")
    os.utime(outside, ns=(1_000_000_000, 1_000_000_000))
    files[1].unlink()
    symlink_or_skip(files[1], outside)
    monkeypatch.setattr(generate, "generate", _generating({"crate/Cargo.toml": "# regenerated\n"}))
    with pytest.raises(SystemExit):
        generate.check_sections(scratch_dir("workspace-hack-scratch", create=True))
    _unchanged([*files, outside])


@pytest.mark.smoke
def test_writing_leaves_another_run_s_temporary_file_alone(monkeypatch, scratch_dir):
    """Each write goes through a temporary file of its own, so a file another run is writing
    beside the manifest keeps its text, and the manifest receives the whole new text."""
    files = _workspace(monkeypatch, scratch_dir)
    other = files[1].with_name(".Cargo.toml.workspace-hack")
    other.write_text("another run's text\n")
    monkeypatch.setattr(generate, "generate", _generating({"crate/Cargo.toml": "# regenerated\n"}))
    generate.write_sections(scratch_dir("workspace-hack-scratch", create=True))
    assert other.read_text() == "another run's text\n"
    assert files[1].read_text() == "# regenerated\n"
    _unchanged(files, files[1])


@pytest.mark.smoke
def test_replacing_a_file_keeps_its_text_whole_and_its_mode(scratch_dir):
    path = scratch_dir("workspace-hack-mode", create=True) / "Cargo.toml"
    path.write_text("original Cargo.toml\n")
    path.chmod(0o640)
    mode = stat.S_IMODE(path.stat().st_mode)
    generate.replace_text(path, "regenerated\n")
    assert path.read_text() == "regenerated\n"
    assert stat.S_IMODE(path.stat().st_mode) == mode


@pytest.mark.smoke
def test_a_failed_replace_leaves_the_file_and_no_temporary_file(monkeypatch, scratch_dir):
    directory = scratch_dir("workspace-hack-replace", create=True)
    path = directory / "Cargo.toml"
    path.write_text("original Cargo.toml\n")

    def fail(src, dst):
        raise OSError("copymode failed")

    monkeypatch.setattr(generate.shutil, "copymode", fail)
    with pytest.raises(OSError):
        generate.replace_text(path, "regenerated\n")
    assert [p.name for p in directory.iterdir()] == ["Cargo.toml"]
    assert path.read_text() == "original Cargo.toml\n"


def _cargo_answers(monkeypatch, platform: str | None) -> list[dict]:
    """Stands in for cargo with a unit graph of one unit built for `platform`, which cargo leaves
    unset for the host. Returns the units."""
    units = [{"pkg_id": f"{REGISTRY}#tokio@1.54.1", "platform": platform}]
    monkeypatch.setattr(generate.subprocess, "run", lambda args, **kwargs: (
        subprocess.CompletedProcess(args, 0, stdout=json.dumps({"units": units}), stderr="")))
    return units


@pytest.mark.smoke
def test_a_unit_graph_for_the_host_is_taken(monkeypatch, scratch_dir):
    units = _cargo_answers(monkeypatch, None)
    assert generate.unit_graph(["build"], scratch_dir("workspace-hack-target")) == units


@pytest.mark.smoke
def test_a_unit_graph_for_another_target_is_refused(monkeypatch, scratch_dir):
    """A configured build target makes cargo build for another target than the host, whose
    graph the sections are not for."""
    _cargo_answers(monkeypatch, "aarch64-unknown-linux-gnu")
    with pytest.raises(SystemExit):
        generate.unit_graph(["build"], scratch_dir("workspace-hack-target"))


@pytest.mark.smoke
def test_a_failed_cargo_metadata_ends_the_generation_as_a_failure(monkeypatch):
    """A failing `cargo metadata` ends the generation with cargo's error output, rather than
    with an exception from parsing its empty output."""
    monkeypatch.setattr(generate.subprocess, "run", lambda args, **kwargs: (
        subprocess.CompletedProcess(args, 101, stdout="", stderr="error: invalid manifest\n")))
    with pytest.raises(SystemExit):
        generate.cargo_metadata("--no-deps")


TOKIO = f"{REGISTRY}#tokio@1.54.1"


def _tokio_differs(features: list[str]):
    return generate.Differences(host={TOKIO: set(features)}, tests={"crate": {}},
                                versions={"tokio": {"1.54.1"}})


def _rounds(monkeypatch, found) -> list[int]:
    """Stands in for `differences` with `found(n)`, what cargo's unit graphs show in round `n`,
    and for the cargo queries `generate` makes before its rounds. Returns the rounds run."""
    run: list[int] = []

    def differences(target_dir, crates):
        run.append(len(run) + 1)
        return found(len(run))

    monkeypatch.setattr(generate, "differences", differences)
    monkeypatch.setattr(generate, "existing_keys", dict)
    monkeypatch.setattr(generate, "workspace_dep_names", set)
    monkeypatch.setattr(generate, "TESTS_KEPT_OFF", {})
    return run


@pytest.mark.smoke
def test_generation_stops_at_the_first_round_that_finds_nothing_new(monkeypatch, scratch_dir):
    files = _workspace(monkeypatch, scratch_dir)
    run = _rounds(monkeypatch, lambda n: _tokio_differs(["rt"]) if n == 1
                  else generate.Differences(tests={"crate": {}}, versions={"tokio": {"1.54.1"}}))
    d = generate.generate(scratch_dir("workspace-hack-target"), ["crate"])
    assert run == [1, 2]
    assert d.remaining() == []
    assert 'tokio = { version = "1", default-features = false, features = ["rt"] }' \
        in files[3].read_text()
    assert f"{generate.HACK} = {{ workspace = true }}" in files[1].read_text()


@pytest.mark.smoke
def test_generation_fails_where_an_entry_does_not_align_a_package(monkeypatch, scratch_dir):
    _workspace(monkeypatch, scratch_dir)
    run = _rounds(monkeypatch, lambda n: _tokio_differs(["rt"]))
    with pytest.raises(SystemExit):
        generate.generate(scratch_dir("workspace-hack-target"), ["crate"])
    assert run == [1, 2]


@pytest.mark.smoke
def test_generation_fails_once_its_rounds_run_out(monkeypatch, scratch_dir):
    _workspace(monkeypatch, scratch_dir)
    run = _rounds(monkeypatch, lambda n: _tokio_differs([f"feature-{n}"]))
    with pytest.raises(SystemExit):
        generate.generate(scratch_dir("workspace-hack-target"), ["crate"])
    assert run == list(range(1, generate.ROUNDS + 1))


@pytest.mark.smoke
def test_sections_name_the_hack_crate_only_where_the_crate_lacks_it(monkeypatch):
    monkeypatch.setattr(generate, "member_dirs", lambda: {"a": Path("/w/a"), "b": Path("/w/b")})
    hack_section, sections = generate.render({}, {"a": {}, "b": {}}, {}, {}, {}, set(), {"a"})
    assert hack_section == ""
    assert f"{generate.HACK} = {{ workspace = true }}" in sections["a"]
    assert generate.HACK not in sections["b"]


@pytest.mark.smoke
def test_generation_adds_no_hack_crate_entry_where_the_manifest_declares_it(monkeypatch,
                                                                            scratch_dir):
    files = _workspace(monkeypatch, scratch_dir)
    files[1].write_text(f"{generate.HACK} = {{ workspace = true }}\n")
    _rounds(monkeypatch, lambda n: generate.Differences(tests={"crate": {}}))
    generate.generate(scratch_dir("workspace-hack-target"), ["crate"])
    assert files[1].read_text().count(f"{generate.HACK} =") == 1


def _never_called(*args):
    raise AssertionError("called where the run must stop before it")


@pytest.mark.smoke
def test_the_check_reads_the_manifests_without_a_stale_section_on_another_host(monkeypatch,
                                                                               scratch_dir):
    """On another host the check reads the manifests in the copy without generated sections,
    so it passes despite a stale section, which cargo rejects, and writes nothing."""
    files, stale = _stale_workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "host_is_linux_x86_64", lambda: False)
    monkeypatch.setattr(sys, "argv", ["generate.py", "--check"])
    generate.main()
    assert files[1].read_text() == stale
    _unchanged(files, files[1])


@pytest.mark.smoke
def test_the_check_passes_without_checking_on_another_host(monkeypatch, scratch_dir):
    """On another host the check passes without generating the sections."""
    _workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "host_is_linux_x86_64", lambda: False)
    monkeypatch.setattr(generate, "check_sections", _never_called)
    monkeypatch.setattr(sys, "argv", ["generate.py", "--check"])
    generate.main()


@pytest.mark.smoke
@pytest.mark.parametrize("linux_x86_64", [True, False])
@pytest.mark.parametrize("argv", [["generate.py"], ["generate.py", "--check"]])
def test_a_manifest_that_turns_on_a_test_feature_fails_before_generating(
    monkeypatch, scratch_dir, linux_x86_64, argv
):
    """On every host, writing or checking, `main()` runs the manifest check, which finds the
    normal dependency that turns on a test feature, and fails before it generates anything,
    writing nothing."""
    files = _workspace(monkeypatch, scratch_dir)
    declared = '[dependencies]\ntokio = { version = "1", features = ["test-util"] }\n'
    files[1].write_text(declared)
    os.utime(files[1], ns=(1_000_000_000, 1_000_000_000))
    found = []
    check = generate.manifest_test_features

    def checking():
        found.append(check())
        return found[-1]

    monkeypatch.setattr(generate, "manifest_test_features", checking)
    monkeypatch.setattr(generate, "host_is_linux_x86_64", lambda: linux_x86_64)
    monkeypatch.setattr(generate, "generate", _never_called)
    monkeypatch.setattr(sys, "argv", argv)
    with pytest.raises(SystemExit):
        generate.main()
    assert len(found) == 1 and found[0]
    assert files[1].read_text() == declared
    assert files[1].stat().st_mtime_ns == 1_000_000_000
    _unchanged(files, files[1])


@pytest.mark.smoke
@pytest.mark.parametrize("argv", [["generate.py"], ["generate.py", "--check"]])
def test_a_generated_section_that_turns_on_a_test_feature_fails_and_writes_nothing(
    monkeypatch, scratch_dir, argv
):
    """The manifest check also reads the sections the generation wrote in the copy: a
    generated normal dependency of the hack crate that turns on a test feature fails the run,
    writing or checking, and the working tree keeps its text. The working tree already holds
    that section, so neither run would otherwise fail."""
    files = _workspace(monkeypatch, scratch_dir)
    generated = (f"# original Cargo.toml\n\n{generate.BEGIN}\n[dependencies]\n"
                 f'tokio = {{ version = "1", features = ["test-util"] }}\n{generate.END}\n')
    files[3].write_text(generated)
    os.utime(files[3], ns=(1_000_000_000, 1_000_000_000))
    monkeypatch.setattr(generate, "host_is_linux_x86_64", lambda: True)
    monkeypatch.setattr(generate, "generate",
                        _generating({f"{generate.HACK}/Cargo.toml": generated}))
    monkeypatch.setattr(sys, "argv", argv)
    with pytest.raises(SystemExit):
        generate.main()
    assert files[3].read_text() == generated
    assert files[3].stat().st_mtime_ns == 1_000_000_000
    _unchanged(files, files[3])


@pytest.mark.smoke
def test_generation_refuses_another_host(monkeypatch, scratch_dir):
    """On another host the writing run fails without generating the sections."""
    _workspace(monkeypatch, scratch_dir)
    monkeypatch.setattr(generate, "host_is_linux_x86_64", lambda: False)
    monkeypatch.setattr(generate, "write_sections", _never_called)
    monkeypatch.setattr(sys, "argv", ["generate.py"])
    with pytest.raises(SystemExit):
        generate.main()


def _unit(pkg: str, kind: str, features: list[str], deps: tuple[int, ...] = ()) -> dict:
    return {"pkg_id": f"{REGISTRY}#{pkg}", "target": {"kind": [kind]}, "mode": "build",
            "features": features, "dependencies": [{"index": i} for i in deps]}


@pytest.mark.smoke
def test_normal_builds_align_only_the_target_features_the_allowlist_names(monkeypatch):
    monkeypatch.setattr(generate, "member_dirs", lambda: {})
    monkeypatch.setattr(generate, "TARGET_ALLOWED", {"num-traits": {"libm"}})
    bins = [_unit("num-traits@0.2.19", "lib", ["std"]), _unit("tokio@1.54.1", "lib", ["rt"])]
    workspace = [_unit("num-traits@0.2.19", "lib", ["libm", "std"]),
                 _unit("tokio@1.54.1", "lib", ["rt", "test-util"])]
    d = generate.Differences()
    generate.target_differences(bins, workspace, d)
    assert d.target == {f"{REGISTRY}#num-traits@0.2.19": {"libm", "std"}}
    assert d.refused == {f"{REGISTRY}#tokio@1.54.1": {"test-util"}}


@pytest.mark.smoke
def test_procedural_macro_features_align_only_where_the_allowlist_names_them(monkeypatch):
    monkeypatch.setattr(generate, "member_dirs", lambda: {})
    monkeypatch.setattr(generate, "PROC_MACRO_ALLOWED", {"displaydoc": {"std"}})

    def graph(features: list[str]) -> list[dict]:
        return [_unit("displaydoc@0.2.7", "proc-macro", features, (1,)),
                _unit("syn@2.0.119", "lib", features),
                _unit("serde_derive@1.0.229", "proc-macro", features)]

    d = generate.Differences()
    generate.host_differences([graph([]), graph(["std"])], d)
    assert d.host == {f"{REGISTRY}#displaydoc@0.2.7": {"std"}, f"{REGISTRY}#syn@2.0.119": {"std"}}
    assert d.host_refused == {f"{REGISTRY}#serde_derive@1.0.229": {"std"}}


@pytest.mark.smoke
def test_test_builds_align_with_the_workspace_less_the_features_kept_off(monkeypatch):
    monkeypatch.setattr(generate, "member_dirs", lambda: {})
    monkeypatch.setattr(generate, "TESTS_KEPT_OFF", {"crate-a": {"aws": {"test-util"}}})
    workspace_tests = [_unit("aws@1.0.0", "lib", ["s3", "test-util"]),
                       _unit("tokio@1.54.1", "lib", ["rt", "test-util"])]
    own = {"crate-a": [_unit("aws@1.0.0", "lib", ["s3"]), _unit("tokio@1.54.1", "lib", ["rt"])],
           "crate-b": [_unit("aws@1.0.0", "lib", ["s3", "test-util"])]}
    d = generate.Differences()
    generate.test_differences(own, workspace_tests, d)
    assert d.tests == {"crate-a": {f"{REGISTRY}#tokio@1.54.1": {"rt", "test-util"}}, "crate-b": {}}
    assert d.kept_off == {("crate-a", "aws"): {"test-util"}}
    assert d.kept_on == []
