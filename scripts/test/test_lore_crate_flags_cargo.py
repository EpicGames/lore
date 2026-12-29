# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests of `scripts/lore-crate-flags/cargo.py`, which runs a cargo command with the workspace's
crates compiled through the wrapper `lore-crate-flags.rs`."""

import functools
import json
import os
import subprocess
import sys
from pathlib import Path

import build_both_stand_in
import conftest
import pytest

SCRIPT = conftest.REPOSITORY_ROOT / "scripts" / "lore-crate-flags" / "cargo.py"
EXE = ".exe" if sys.platform == "win32" else ""


@functools.cache
def _script():
    """`scripts/lore-crate-flags/cargo.py` as a module, which runs nothing on import."""
    return build_both_stand_in.build_both_module().CRATE_FLAGS


@pytest.fixture
def no_configured_wrapper(monkeypatch, scratch_dir):
    """A `CARGO_HOME` of the test's own, whose configuration names no compiler wrapper. A
    configuration file in or above the repository that names one, or a workspace wrapper, skips
    the test."""
    script = _script()
    monkeypatch.setenv("CARGO_HOME", str(scratch_dir("cargo-home", create=True)))
    for key in ("rustc-wrapper", "rustc-workspace-wrapper"):
        if script.configured(key) is not None:
            pytest.skip(
                f"a cargo configuration file in or above the repository sets build.{key}"
            )
    return Path(os.environ["CARGO_HOME"])


@pytest.mark.smoke
def test_the_inner_wrapper_is_the_one_cargo_would_use(
    monkeypatch, no_configured_wrapper
):
    """A name is kept as it is where `PATH` finds no such program, as here. A path from the
    environment is one from the repository's root, where the script runs cargo, wherever the script
    starts."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    assert script.inner_wrapper({}, wrappers, []) is None
    assert script.inner_wrapper({"RUSTC_WRAPPER": ""}, wrappers, []) is None
    assert script.inner_wrapper({"RUSTC_WRAPPER": "sccache"}, wrappers, []) == "sccache"
    assert (
        script.inner_wrapper({"CARGO_BUILD_RUSTC_WRAPPER": "sccache"}, wrappers, [])
        == "sccache"
    )
    assert (
        script.inner_wrapper(
            {"RUSTC_WRAPPER": "", "CARGO_BUILD_RUSTC_WRAPPER": "sccache"}, wrappers, []
        )
        is None
    )
    monkeypatch.chdir(no_configured_wrapper)
    assert script.inner_wrapper(
        {"RUSTC_WRAPPER": "tools/sccache"}, wrappers, []
    ) == str(script.ROOT / "tools/sccache")
    assert script.inner_wrapper(
        {"CARGO_BUILD_RUSTC_WRAPPER": "tools/sccache"}, wrappers, []
    ) == str(script.ROOT / "tools/sccache")
    (no_configured_wrapper / "config.toml").write_text(
        '[build]\nrustc-wrapper = "sccache"\n'
    )
    assert script.inner_wrapper({}, wrappers, []) == "sccache"
    assert script.inner_wrapper({"RUSTC_WRAPPER": ""}, wrappers, []) is None
    assert script.inner_wrapper({"RUSTC_WRAPPER": "other"}, wrappers, []) == "other"
    (no_configured_wrapper / "config.toml").write_text(
        '[build]\nrustc-wrapper = "tools/sccache"\n'
    )
    assert script.inner_wrapper({}, wrappers, []) == str(
        no_configured_wrapper.parent / "tools/sccache"
    )


@pytest.mark.smoke
def test_an_inner_wrapper_named_without_a_path_is_the_one_path_finds(
    no_configured_wrapper, scratch_dir
):
    """The wrapper, named `sccache` where its inner wrapper is sccache, runs its inner wrapper by
    the path the script gives it, so that on Windows it doesn't find itself by the name."""
    script = _script()
    bin_dir = scratch_dir("bin", create=True)
    sccache = bin_dir / f"sccache{EXE}"
    sccache.write_text("")
    sccache.chmod(0o755)
    environment = {"PATH": str(bin_dir), "RUSTC_WRAPPER": "sccache"}
    wrappers = no_configured_wrapper / "wrappers"
    assert Path(script.inner_wrapper(environment, wrappers, [])) == sccache
    (no_configured_wrapper / "config.toml").write_text(
        '[build]\nrustc-wrapper = "sccache"\n'
    )
    assert Path(script.inner_wrapper({"PATH": str(bin_dir)}, wrappers, [])) == sccache


@pytest.mark.smoke
def test_an_inner_wrapper_found_through_a_relative_path_entry_is_found_from_the_root(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """A relative `PATH` entry is a directory from the repository's root, where cargo runs,
    wherever the script starts, and the path found is absolute, since cargo runs the inner wrapper
    in each package's directory, where the entry names another directory."""
    script = _script()
    root = scratch_dir("relative-path-root", create=True)
    elsewhere = scratch_dir("relative-path-elsewhere", create=True)
    for base in (root, elsewhere):
        (base / "tools").mkdir()
        sccache = base / "tools" / f"sccache{EXE}"
        sccache.write_text("")
        sccache.chmod(0o755)
    monkeypatch.setattr(script, "ROOT", root)
    monkeypatch.chdir(elsewhere)
    wrappers = no_configured_wrapper / "wrappers"
    found = script.inner_wrapper(
        {"PATH": "tools", "RUSTC_WRAPPER": "sccache"}, wrappers, []
    )
    assert Path(found).is_absolute()
    assert Path(found) == root / "tools" / f"sccache{EXE}"


@pytest.mark.smoke
def test_a_program_named_without_a_path_is_not_taken_from_the_starting_directory(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """Cargo, running in the repository's root, finds a program named without a path through
    `PATH` alone, so the script doesn't take one from the directory it started in, as Python's
    `shutil.which` does on Windows."""
    script = _script()
    started_in = scratch_dir("started-in", create=True)
    on_path = scratch_dir("on-path", create=True)
    for directory in (started_in, on_path):
        sccache = directory / f"sccache{EXE}"
        sccache.write_text("")
        sccache.chmod(0o755)
    monkeypatch.chdir(started_in)
    wrappers = no_configured_wrapper / "wrappers"
    found = script.inner_wrapper(
        {"PATH": str(on_path), "RUSTC_WRAPPER": "sccache"}, wrappers, []
    )
    assert Path(found) == on_path / f"sccache{EXE}"


STAND_IN_METADATA = """import json, sys
print(json.dumps({"target_directory": sys.argv[0] + ".target"}))
"""
# On Windows the stand-in is a batch file that runs the Python script beside it.
STAND_IN_METADATA_BATCH = '@"{python}" "%~dp0cargo.py" %*\n'


@pytest.mark.smoke
def test_cargo_named_without_a_path_is_found_from_the_root(monkeypatch, scratch_dir):
    """The script starts `cargo` as `PATH` finds it from the repository's root, where it runs
    cargo, wherever the script started: on Windows a program's relative path is found from the
    working directory of the process that starts it."""
    script = _script()
    root = scratch_dir("cargo-root", create=True)
    elsewhere = scratch_dir("cargo-elsewhere", create=True)
    (root / "tools").mkdir()
    (root / "tools" / "cargo.py").write_text(STAND_IN_METADATA)
    if sys.platform == "win32":
        (root / "tools" / "cargo.cmd").write_text(
            STAND_IN_METADATA_BATCH.format(python=sys.executable)
        )
    else:
        cargo = root / "tools" / "cargo"
        cargo.write_text(f"#!{sys.executable}\n{STAND_IN_METADATA}")
        cargo.chmod(0o755)
    monkeypatch.setattr(script, "ROOT", root)
    monkeypatch.setenv("PATH", f"tools{os.pathsep}{os.environ['PATH']}")
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    monkeypatch.chdir(elsewhere)
    assert script.target_dir(["build"]).parent == root / "tools"


@pytest.mark.smoke
def test_a_config_option_names_the_inner_wrapper_as_it_would_for_cargo(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """`build.rustc-wrapper` in a `--config` option comes after `RUSTC_WRAPPER` and before
    `CARGO_BUILD_RUSTC_WRAPPER` and the configuration files, the last option that sets it wins,
    and a path in a file is relative to the directory two levels above the file."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    option = 'build.rustc-wrapper="sccache"'
    assert (
        script.inner_wrapper({}, wrappers, ["build", "--config", option]) == "sccache"
    )
    assert (
        script.inner_wrapper({}, wrappers, [f"--config={option}", "build"]) == "sccache"
    )
    assert (
        script.inner_wrapper({"RUSTC_WRAPPER": "first"}, wrappers, ["--config", option])
        == "first"
    )
    assert (
        script.inner_wrapper(
            {"CARGO_BUILD_RUSTC_WRAPPER": "environment"}, wrappers, ["--config", option]
        )
        == "sccache"
    )
    assert (
        script.inner_wrapper(
            {}, wrappers, ["--config", option, "--config", 'build.rustc-wrapper="last"']
        )
        == "last"
    )
    assert (
        script.inner_wrapper({}, wrappers, ["--config", 'build.rustc-wrapper=""'])
        is None
    )
    assert (
        script.inner_wrapper({}, wrappers, ["test", "--", "--config", option]) is None
    )
    (no_configured_wrapper / "config.toml").write_text(
        '[build]\nrustc-wrapper = "configured"\n'
    )
    assert script.inner_wrapper({}, wrappers, ["--config", option]) == "sccache"
    root = scratch_dir("config-root", create=True)
    (root / "extra").mkdir()
    (root / "extra" / "cache.toml").write_text(
        '[build]\nrustc-wrapper = "tools/sccache"\n'
    )
    monkeypatch.setattr(script, "ROOT", root)
    assert script.inner_wrapper({}, wrappers, ["--config", "extra/cache.toml"]) == str(
        root / "tools/sccache"
    )


@pytest.mark.smoke
def test_config_options_after_the_subcommand_replace_those_before_it(
    monkeypatch, no_configured_wrapper
):
    """Given `--config` both before and after the subcommand, cargo keeps only the values after
    it, also where those set other keys. The value of an option before the subcommand, such as
    `--color never`, is not the subcommand."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    option = 'build.rustc-wrapper="sccache"'
    assert (
        script.inner_wrapper(
            {}, wrappers, ["--config", option, "build", "--config", "build.jobs=2"]
        )
        is None
    )
    assert (
        script.inner_wrapper(
            {},
            wrappers,
            [
                "--color",
                "never",
                "--config",
                option,
                "build",
                "--config",
                "build.jobs=2",
            ],
        )
        is None
    )
    assert (
        script.inner_wrapper(
            {},
            wrappers,
            ["--config", 'build.rustc-wrapper="before"', "-Z", "unstable-options"]
            + ["build", f"--config={option}"],
        )
        == "sccache"
    )
    assert (
        script.inner_wrapper(
            {}, wrappers, ["--config", option, "-C", "elsewhere", "build"]
        )
        == "sccache"
    )


@pytest.mark.smoke
def test_a_config_option_too_long_for_a_file_name_is_read_as_toml(
    monkeypatch, no_configured_wrapper
):
    """Cargo reads a `--config` value that no file can be found by as `KEY=VALUE`, also one
    longer than a file name can be."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    flags = ", ".join(['"-Cdebug-assertions=off"'] * 20)
    option = f"build.rustflags=[{flags}]"
    assert script.inner_wrapper({}, wrappers, ["build", "--config", option]) is None
    assert (
        script.inner_wrapper(
            {},
            wrappers,
            ["build", "--config", option, "--config", 'build.rustc-wrapper="sccache"'],
        )
        == "sccache"
    )


@pytest.mark.smoke
def test_a_wrapper_an_included_file_sets_is_the_one_cargo_would_use(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """A configuration file's own `build.rustc-wrapper` wins over its includes', a later
    include's over an earlier one's, a missing optional include sets nothing, and a path in an
    included file is relative to the directory two levels above it, also for a `--config` file."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    config = no_configured_wrapper / "config.toml"
    (no_configured_wrapper / "first.toml").write_text(
        '[build]\nrustc-wrapper = "first"\n'
    )
    (no_configured_wrapper / "second.toml").write_text(
        '[build]\nrustc-wrapper = "second"\n'
    )
    config.write_text('include = ["first.toml"]\n')
    assert script.inner_wrapper({}, wrappers, []) == "first"
    config.write_text(
        'include = ["first.toml", { path = "second.toml" },'
        ' { path = "missing.toml", optional = true }]\n'
    )
    assert script.inner_wrapper({}, wrappers, []) == "second"
    config.write_text('include = ["first.toml"]\n[build]\nrustc-wrapper = "own"\n')
    assert script.inner_wrapper({}, wrappers, []) == "own"
    (no_configured_wrapper / "more").mkdir()
    (no_configured_wrapper / "more" / "cache.toml").write_text(
        '[build]\nrustc-wrapper = "tools/sccache"\n'
    )
    config.write_text('include = ["more/cache.toml"]\n')
    assert script.inner_wrapper({}, wrappers, []) == str(
        no_configured_wrapper / "tools/sccache"
    )
    config.write_text('include = ["config.toml"]\n')
    assert script.inner_wrapper({}, wrappers, []) is None
    root = scratch_dir("include-root", create=True)
    (root / "extra").mkdir()
    (root / "extra" / "options.toml").write_text('include = ["cache.toml"]\n')
    (root / "extra" / "cache.toml").write_text('[build]\nrustc-wrapper = "sccache"\n')
    monkeypatch.setattr(script, "ROOT", root)
    assert (
        script.inner_wrapper({}, wrappers, ["--config", "extra/options.toml"])
        == "sccache"
    )


STAND_IN_RUSTC = """import sys
from pathlib import Path
arguments = sys.argv[1:]
Path(arguments[arguments.index("-o") + 1]).write_text("")
"""
# On Windows the stand-in compiler is a batch file that runs the Python script beside it.
STAND_IN_RUSTC_BATCH = '@"{python}" "%~dp0rustc.py" %*\n'


@pytest.mark.smoke
def test_a_relative_rustc_compiles_the_wrapper_from_the_root(monkeypatch, scratch_dir):
    """A relative `RUSTC` names a compiler from the repository's root, where cargo runs, also
    for the wrapper's first compile, which the script starts from another working directory. On
    Windows a program's relative path is found from the working directory of the process that
    starts it."""
    script = _script()
    root = scratch_dir("compiler-root", create=True)
    (root / "tools").mkdir()
    if sys.platform == "win32":
        (root / "tools" / "rustc.py").write_text(STAND_IN_RUSTC)
        (root / "tools" / "rustc.cmd").write_text(
            STAND_IN_RUSTC_BATCH.format(python=sys.executable)
        )
        monkeypatch.setenv("RUSTC", "tools/rustc.cmd")
    else:
        rustc = root / "tools" / "rustc"
        rustc.write_text(f"#!{sys.executable}\n{STAND_IN_RUSTC}")
        rustc.chmod(0o755)
        monkeypatch.setenv("RUSTC", "tools/rustc")
    monkeypatch.setattr(script, "ROOT", root)
    monkeypatch.chdir(scratch_dir("elsewhere", create=True))
    wrapper = scratch_dir("wrappers") / "0123" / f"lore-crate-flags{EXE}"
    script.compile_wrapper(wrapper, script.run_in_root, dict(os.environ), [])
    assert wrapper.is_file()


@pytest.mark.smoke
def test_the_compiler_cargo_s_configuration_names_compiles_the_wrapper(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """Without `RUSTC`, the wrapper's first compile runs the compiler `build.rustc` names in a
    configuration file, `CARGO_BUILD_RUSTC` or a `--config` option, as cargo would, where `PATH`
    finds no `rustc`."""
    script = _script()
    compilers = scratch_dir("configured-compiler", create=True)
    if sys.platform == "win32":
        (compilers / "rustc.py").write_text(STAND_IN_RUSTC)
        (compilers / "rustc.cmd").write_text(
            STAND_IN_RUSTC_BATCH.format(python=sys.executable)
        )
        compiler = compilers / "rustc.cmd"
    else:
        compiler = compilers / "rustc"
        compiler.write_text(f"#!{sys.executable}\n{STAND_IN_RUSTC}")
        compiler.chmod(0o755)
    monkeypatch.delenv("RUSTC", raising=False)
    monkeypatch.delenv("CARGO_BUILD_RUSTC", raising=False)
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    named = compiler.as_posix()
    cases = [
        ({}, [], f'[build]\nrustc = "{named}"\n'),
        ({"CARGO_BUILD_RUSTC": named}, [], ""),
        ({}, ["build", "--config", f'build.rustc="{named}"'], ""),
    ]
    for index, (variables, arguments, config) in enumerate(cases):
        (no_configured_wrapper / "config.toml").write_text(config)
        wrapper = scratch_dir("compiled") / str(index) / f"lore-crate-flags{EXE}"
        environment = dict(os.environ) | variables
        script.compile_wrapper(wrapper, script.run_in_root, environment, arguments)
        assert wrapper.is_file()


@pytest.mark.smoke
def test_an_environment_the_script_set_up_keeps_its_inner_wrapper(
    no_configured_wrapper,
):
    """The script run again in an environment it set up finds the wrapper as `RUSTC_WRAPPER`, and
    keeps the inner wrapper rather than making the wrapper its own."""
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    wrapper = str(wrappers / "0123" / f"sccache{EXE}")
    environment = {
        "RUSTC_WRAPPER": wrapper,
        "LORE_CRATE_FLAGS_INNER_WRAPPER": "sccache",
    }
    assert script.inner_wrapper(environment, wrappers, []) == "sccache"
    assert script.inner_wrapper({"RUSTC_WRAPPER": wrapper}, wrappers, []) is None


def _compile_nothing(command: list[str]) -> None:
    """A compiler run that fails the test: the environments below must not compile the wrapper."""
    pytest.fail(f"compiled the wrapper: {command}")


@pytest.mark.smoke
def test_a_workspace_wrapper_the_command_already_has_ends_the_script(
    monkeypatch, no_configured_wrapper
):
    """The script's wrapper runs as the workspace wrapper, so a workspace wrapper the command
    already has, from the environment, a `--config` option or a configuration file, ends the
    script rather than being dropped."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    for environment, arguments in [
        ({"RUSTC_WORKSPACE_WRAPPER": "clippy-driver"}, []),
        ({"CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER": "clippy-driver"}, []),
        ({}, ["build", "--config", 'build.rustc-workspace-wrapper="clippy-driver"']),
    ]:
        with pytest.raises(SystemExit):
            script.wrapped_environment(
                environment, wrappers, arguments, _compile_nothing
            )
    (no_configured_wrapper / "config.toml").write_text(
        '[build]\nrustc-workspace-wrapper = "clippy-driver"\n'
    )
    with pytest.raises(SystemExit):
        script.wrapped_environment({}, wrappers, [], _compile_nothing)


@pytest.mark.smoke
def test_a_workspace_wrapper_the_command_already_has_leaves_clippy_to_run(
    monkeypatch, no_configured_wrapper
):
    """`cargo clippy` names its driver as the workspace wrapper in place of any other, so a
    workspace wrapper a `clippy` command already has doesn't end the script, after options before
    the subcommand as well."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = no_configured_wrapper / "wrappers"
    path = script.wrapper_path(wrappers, None)
    path.parent.mkdir(parents=True)
    path.write_text("")
    for environment, arguments in [
        ({"RUSTC_WORKSPACE_WRAPPER": "other"}, ["clippy", "--all-targets"]),
        ({}, ["--config", 'build.rustc-workspace-wrapper="other"', "clippy"]),
        ({"RUSTC_WORKSPACE_WRAPPER": "other"}, ["+nightly", "-C", "lore", "clippy"]),
    ]:
        wrapped = script.wrapped_environment(
            environment, wrappers, arguments, _compile_nothing
        )
        assert wrapped["RUSTC_WRAPPER"] == str(path)
    with pytest.raises(SystemExit):
        script.wrapped_environment(
            {"RUSTC_WORKSPACE_WRAPPER": "other"},
            wrappers,
            ["check", "-p", "clippy"],
            _compile_nothing,
        )


@pytest.mark.smoke
def test_an_environment_the_script_set_up_keeps_its_workspace_wrapper(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """The script run again in an environment it set up finds its own wrapper as
    `RUSTC_WORKSPACE_WRAPPER`, and an empty one turns the workspace wrapper off, as for cargo."""
    monkeypatch.setenv("PATH", str(no_configured_wrapper))
    script = _script()
    wrappers = scratch_dir("wrappers")
    path = script.wrapper_path(wrappers, None)
    path.parent.mkdir(parents=True)
    path.write_text("")
    for workspace in (str(path), ""):
        environment = script.wrapped_environment(
            {"RUSTC_WORKSPACE_WRAPPER": workspace}, wrappers, [], _compile_nothing
        )
        assert environment["RUSTC_WORKSPACE_WRAPPER"] == str(path)


@pytest.mark.smoke
def test_the_wrapper_s_path_follows_its_source_and_its_inner_wrapper(
    monkeypatch, scratch_dir
):
    script = _script()
    source = scratch_dir("source", create=True) / "lore-crate-flags.rs"
    source.write_text("fn main() {}\n")
    monkeypatch.setattr(script, "SOURCE", source)
    wrappers = Path("wrappers")
    plain = script.wrapper_path(wrappers, None)
    assert plain.name == f"lore-crate-flags{EXE}"
    assert plain.parent.parent == wrappers
    assert script.wrapper_path(wrappers, "other") == plain
    cached = script.wrapper_path(wrappers, str(Path("bin") / f"sccache{EXE}"))
    assert cached == plain.with_name(f"sccache{EXE}")
    source.write_text("fn main() { println!(); }\n")
    assert script.wrapper_path(wrappers, None).parent != plain.parent


@pytest.mark.smoke
def test_the_environment_compiles_lore_s_crates_through_the_wrapper(
    no_configured_wrapper, scratch_dir
):
    """The wrapper is compiled once for its source, named both as `RUSTC_WRAPPER` and as
    `RUSTC_WORKSPACE_WRAPPER`, and hands the compiles on to the inner wrapper."""
    script = _script()
    wrappers = scratch_dir("wrappers")
    environment = script.wrapped_environment(
        {
            "PATH": str(no_configured_wrapper),
            "RUSTC_WRAPPER": "sccache",
            "LORE_CRATE_FLAGS_INNER_WRAPPER": "stale",
        },
        wrappers,
        [],
        script.run_in_root,
    )
    wrapper = Path(environment["RUSTC_WRAPPER"])
    assert environment["RUSTC_WORKSPACE_WRAPPER"] == str(wrapper)
    assert wrapper == script.wrapper_path(wrappers, "sccache")
    assert wrapper.is_file()
    assert environment["LORE_CRATE_FLAGS_ROOT"] == str(conftest.REPOSITORY_ROOT)
    assert environment["LORE_CRATE_FLAGS_INNER_WRAPPER"] == "sccache"
    compiled = wrapper.stat().st_mtime_ns
    again = script.wrapped_environment(environment, wrappers, [], script.run_in_root)
    assert again == environment
    assert wrapper.stat().st_mtime_ns == compiled
    plain = script.wrapped_environment({}, wrappers, [], script.run_in_root)
    assert plain["RUSTC_WRAPPER"] == str(script.wrapper_path(wrappers, None))
    assert "LORE_CRATE_FLAGS_INNER_WRAPPER" not in plain
    assert sorted(path.name for path in wrapper.parent.iterdir()) == sorted(
        [wrapper.name, Path(plain["RUSTC_WRAPPER"]).name]
    )


@pytest.mark.smoke
def test_the_compiled_wrapper_gives_a_lore_compile_its_options(
    no_configured_wrapper, scratch_dir
):
    """The wrapper the script compiles runs: given a workspace member's compile, it hands the
    compile on with its options, as its own tests check in detail, and it refuses to run under
    itself, as an inner wrapper that names it would run it."""
    script = _script()
    environment = script.wrapped_environment(
        {}, scratch_dir("wrappers"), [], script.run_in_root
    )
    wrapper = environment["RUSTC_WRAPPER"]
    echo = [
        sys.executable,
        "-c",
        "import os, sys; print(os.environ['RUSTC_BOOTSTRAP'], *sys.argv[1:])",
    ]
    compile_environment = dict(
        os.environ,
        LORE_CRATE_FLAGS_ROOT=str(conftest.REPOSITORY_ROOT),
        LORE_CRATE_FLAGS_INNER_WRAPPER=echo[0],
        CARGO_MANIFEST_DIR=str(conftest.REPOSITORY_ROOT / "lore-io"),
    )
    out = subprocess.run(
        [
            wrapper,
            wrapper,
            echo[1],
            echo[2],
            "--crate-name",
            "lore_io",
            "--crate-type",
            "lib",
            "-C",
            "metadata=0123",
        ],
        env=compile_environment,
        stdout=subprocess.PIPE,
        text=True,
        check=True,
    ).stdout.split()
    assert out[0] == "lore_io"
    assert "-Zshare-generics=y" in out
    assert "-Clink-dead-code" in out
    again = subprocess.run(
        [wrapper, echo[1], echo[2], "-vV"],
        env=dict(compile_environment, LORE_CRATE_FLAGS_RUNNING="1"),
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        check=False,
    )
    assert again.returncode != 0


STAND_IN_CARGO = """#!{python}
import json, os, sys
from pathlib import Path
command = sys.argv[1:]
if command[0].startswith("+"):
    command = command[1:]
if command[0] == "metadata":
    Path({record!r} + ".metadata").write_text(json.dumps(sys.argv[1:]))
    target = os.environ.get("CARGO_TARGET_DIR") or {target!r}
    print(json.dumps({{"target_directory": target}}))
    sys.exit(0)
names = (
    "RUSTC_WRAPPER",
    "RUSTC_WORKSPACE_WRAPPER",
    "LORE_CRATE_FLAGS_ROOT",
    "LORE_CRATE_FLAGS_INNER_WRAPPER",
)
Path({record!r}).write_text(json.dumps({{
    "arguments": sys.argv[1:],
    "directory": os.getcwd(),
    "environment": {{name: os.environ.get(name) for name in names}},
}}))
sys.exit(7)
"""


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="the stand-in cargo is a script that only Unix runs by its name",
)
def test_the_script_runs_the_cargo_command_in_the_root_through_the_wrapper(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """The script runs `cargo` with its arguments in the repository's root, with the wrapper
    compiled into the target directory `cargo metadata` reports, and exits with cargo's status."""
    directory = scratch_dir("stand-in-cargo", create=True)
    target = directory / "target"
    record = directory / "record"
    cargo = directory / "cargo"
    cargo.write_text(
        STAND_IN_CARGO.format(
            python=sys.executable, target=str(target), record=str(record)
        )
    )
    cargo.chmod(0o755)
    monkeypatch.setenv("PATH", f"{directory}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.delenv("RUSTC_WRAPPER", raising=False)
    monkeypatch.delenv("CARGO_BUILD_RUSTC_WRAPPER", raising=False)
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    status = subprocess.run(
        [sys.executable, str(SCRIPT), "build", "-p", "lore-io"], check=False, cwd=directory
    ).returncode
    assert status == 7
    ran = json.loads(record.read_text())
    assert ran["arguments"] == ["build", "-p", "lore-io"]
    assert Path(ran["directory"]) == conftest.REPOSITORY_ROOT
    wrapper = Path(ran["environment"]["RUSTC_WRAPPER"])
    assert ran["environment"]["RUSTC_WORKSPACE_WRAPPER"] == str(wrapper)
    assert wrapper.is_file()
    assert wrapper.is_relative_to(target / "lore-crate-flags")
    assert ran["environment"]["LORE_CRATE_FLAGS_INNER_WRAPPER"] is None
    sccache = directory / "sccache"
    sccache.write_text("")
    sccache.chmod(0o755)
    option = ["--config", 'build.rustc-wrapper="sccache"']
    status = subprocess.run(
        [sys.executable, str(SCRIPT), *option, "build"], check=False, cwd=directory
    ).returncode
    assert status == 7
    ran = json.loads(record.read_text())
    assert ran["arguments"] == [*option, "build"]
    assert ran["environment"]["LORE_CRATE_FLAGS_INNER_WRAPPER"] == str(sccache)
    assert Path(ran["environment"]["RUSTC_WRAPPER"]).name == "sccache"


RECORDING_COMPILER = """#!{python}
import json, sys
from pathlib import Path
Path({record!r}).write_text(json.dumps(sys.argv[1:]))
arguments = sys.argv[1:]
Path(arguments[arguments.index("-o") + 1]).write_text("")
"""


def _stand_ins(directory: Path, names: dict[str, str]) -> None:
    """Executable scripts named by `names`, with their text, in `directory`."""
    for name, text in names.items():
        (directory / name).write_text(text)
        (directory / name).chmod(0o755)


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="the stand-in cargo, rustc and rustup are scripts that only Unix runs by their names",
)
@pytest.mark.parametrize("rustc_variable", [None, "rustc"])
def test_the_toolchain_and_target_directory_of_the_command_set_up_the_wrapper(
    monkeypatch, no_configured_wrapper, scratch_dir, rustc_variable
):
    """A `+toolchain` the command selects reaches the `cargo metadata` that finds the target
    directory, and the wrapper's compiler runs through `rustup run <toolchain>`, also where
    `RUSTC` names it, as cargo runs it; an explicit `--target-dir` is where the wrapper is
    compiled, as for cargo."""
    directory = scratch_dir("stand-in-toolchain", create=True)
    record = directory / "record"
    compiled = directory / "rustup-record"
    _stand_ins(
        directory,
        {
            "cargo": STAND_IN_CARGO.format(
                python=sys.executable,
                target=str(directory / "target"),
                record=str(record),
            ),
            "rustup": RECORDING_COMPILER.format(
                python=sys.executable, record=str(compiled)
            ),
            "rustc": RECORDING_COMPILER.format(
                python=sys.executable, record=str(directory / "unused")
            ),
        },
    )
    monkeypatch.setenv("PATH", f"{directory}{os.pathsep}{os.environ['PATH']}")
    if rustc_variable is None:
        monkeypatch.delenv("RUSTC", raising=False)
    else:
        monkeypatch.setenv("RUSTC", rustc_variable)
    monkeypatch.delenv("RUSTC_WRAPPER", raising=False)
    monkeypatch.delenv("CARGO_BUILD_RUSTC_WRAPPER", raising=False)
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    chosen = directory / "chosen-target"
    command = ["+stable", "build", "-p", "lore-io", "--target-dir", str(chosen)]
    status = subprocess.run(
        [sys.executable, str(SCRIPT), *command], check=False, cwd=directory
    ).returncode
    assert status == 7
    assert json.loads(Path(f"{record}.metadata").read_text())[0] == "+stable"
    ran_compiler = json.loads(compiled.read_text())
    assert ran_compiler[:2] == ["run", "stable"]
    assert Path(ran_compiler[2]) == directory / "rustc"
    ran = json.loads(record.read_text())
    assert ran["arguments"] == command
    assert Path(ran["environment"]["RUSTC_WRAPPER"]).is_relative_to(
        chosen / "lore-crate-flags"
    )


@pytest.mark.smoke
@pytest.mark.skipif(
    sys.platform == "win32",
    reason="the stand-in cargo is a script that only Unix runs by its name",
)
def test_the_manifest_path_of_the_command_reaches_the_target_directory_probe(
    monkeypatch, no_configured_wrapper, scratch_dir
):
    """A `--manifest-path` of the command reaches the `cargo metadata` that finds the target
    directory, which is that workspace's."""
    directory = scratch_dir("stand-in-manifest", create=True)
    record = directory / "record"
    _stand_ins(
        directory,
        {
            "cargo": STAND_IN_CARGO.format(
                python=sys.executable,
                target=str(directory / "target"),
                record=str(record),
            )
        },
    )
    monkeypatch.setenv("PATH", f"{directory}{os.pathsep}{os.environ['PATH']}")
    monkeypatch.delenv("RUSTC_WRAPPER", raising=False)
    monkeypatch.delenv("CARGO_BUILD_RUSTC_WRAPPER", raising=False)
    monkeypatch.delenv("CARGO_TARGET_DIR", raising=False)
    manifest = str(directory / "other" / "Cargo.toml")
    status = subprocess.run(
        [sys.executable, str(SCRIPT), "build", "--manifest-path", manifest],
        check=False,
        cwd=directory,
    ).returncode
    assert status == 7
    probe = json.loads(Path(f"{record}.metadata").read_text())
    assert probe[probe.index("--manifest-path") + 1] == manifest
