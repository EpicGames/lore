# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests of `scripts/type-sizes.py`'s builds, run with cargo on a scratch workspace: what a build
compiles, and that it finds what a build of every crate finds."""

import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "type-sizes.py"

pytestmark = [
    pytest.mark.smoke,
    pytest.mark.skipif(
        sys.platform == "win32", reason="type-sizes.py runs on Linux and macOS"
    ),
    pytest.mark.skipif(shutil.which("cargo") is None, reason="needs cargo"),
]

# A crate with a future that holds an array of `HELD` bytes across an await.
LIBRARY = """
const HELD: usize = if cfg!(debug_assertions) { 64 } else { 16 };

async fn held() {
    let array = [0u8; HELD];
    let borrowed = &array;
    std::future::pending::<()>().await;
    std::hint::black_box(borrowed);
}

pub fn size() -> usize {
    std::mem::size_of_val(&held())
}
"""
# A build script that writes an expression `LIBRARY` can include.
BUILD_SCRIPT = """
fn main() {
    let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    std::fs::write(out.join("held"), "64").unwrap();
}
"""
MAIN = """
fn main() {
    println!("{}", lore_below::size());
}
"""
# A rustc that logs the name of each crate it compiles.
LOGGING_RUSTC = """#!/bin/sh
previous=
for argument in "$@"; do
    [ "$previous" = --crate-name ] && [ "$argument" != ___ ] && echo "$argument" >> "{log}"
    previous=$argument
done
exec rustc "$@"
"""
# A rustc that replaces the source of `lore-below` once, after compiling it.
CHANGING_RUSTC = """#!/bin/sh
rustc "$@" || exit
case "$*" in
*"--crate-name lore_below "*)
    if [ -e "{following}" ]; then
        {replace} "{following}" "{source}"
        rm -f "{following}"
    fi
    ;;
esac
"""


class Workspace:
    """A workspace with the script and three crates: `lore-below`, `lore-client`, whose binary
    `lore` depends on it, and `lore-beside`, which nothing depends on."""

    def __init__(self, root: Path):
        self.root = root
        self.out = root / "target" / "type-sizes"
        self.source = root / "lore-below" / "src" / "lib.rs"
        self.log = root / "compiled"
        (root / "scripts").mkdir()
        shutil.copy(SCRIPT, root / "scripts")
        members = ["lore-below", "lore-beside", "lore-client"]
        (root / "Cargo.toml").write_text(
            f'[workspace]\nresolver = "2"\nmembers = {json.dumps(members)}\n'
        )
        self._crate("lore-below", "lib.rs", LIBRARY)
        self._crate("lore-beside", "lib.rs", LIBRARY.replace("held", "beside"))
        self._crate(
            "lore-client",
            "main.rs",
            MAIN,
            '[[bin]]\nname = "lore"\npath = "src/main.rs"\n'
            '[dependencies]\nlore-below = { path = "../lore-below" }\n',
        )
        self.rustc = root / "rustc"
        self.rustc.write_text(LOGGING_RUSTC.replace("{log}", str(self.log)))
        self.rustc.chmod(0o755)

    def _crate(self, name: str, source: str, text: str, manifest: str = "") -> None:
        (self.root / name / "src").mkdir(parents=True)
        (self.root / name / "Cargo.toml").write_text(
            f'[package]\nname = "{name}"\nversion = "0.1.0"\nedition = "2024"\n{manifest}'
        )
        (self.root / name / "src" / source).write_text(text)

    def run(self, *args: str, **variables: str) -> int:
        """Runs the script with `args`, cargo offline and without the build settings of the
        environment the tests run in, and returns its exit status."""
        inherited = {
            name: value
            for name, value in os.environ.items()
            if not name.startswith(("CARGO_BUILD_", "CARGO_PROFILE_", "RUSTC_"))
            and name not in ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")
        }
        self.log.write_text("")
        return subprocess.run(
            [sys.executable, str(self.root / "scripts" / SCRIPT.name), *args],
            env=inherited
            | {"CARGO_NET_OFFLINE": "true", "RUSTC": str(self.rustc)}
            | variables,
            check=False,
        ).returncode

    def model(self, command: str, label: str, *args: str, **variables: str) -> dict:
        """What the script's `command` writes for `label`."""
        assert self.run(command, label, *args, **variables) == 0
        return json.loads((self.out / f"{label}.json").read_text())

    def compiled(self) -> set[str]:
        """The crates the last run compiled."""
        return set(self.log.read_text().split())


def held(model: dict) -> int:
    """The size of the future of `lore-below` in `model`."""
    return model["futures"]["{async fn body of held()}"]["size"]


@pytest.fixture
def workspace(scratch_dir) -> Workspace:
    return Workspace(scratch_dir("type-sizes", create=True))


def test_a_build_without_a_change_compiles_nothing_and_finds_the_same(workspace):
    first = workspace.model("build", "first")
    assert workspace.compiled() == {"lore_below", "lore_beside", "lore"}
    assert {"{async fn body of held()}", "{async fn body of beside()}"} <= set(
        first["futures"]
    )
    assert workspace.model("build", "second") == first
    assert workspace.compiled() == set()
    assert (workspace.out / "second-lore").is_file()
    assert workspace.model("rebuild", "every") == first
    assert workspace.compiled() == {"lore_below", "lore_beside", "lore"}


def test_a_build_after_a_change_compiles_what_it_reaches(workspace):
    base = workspace.model("build", "base")
    workspace.source.write_text(LIBRARY.replace("64", "640"))
    change = workspace.model("build", "change")
    assert workspace.compiled() == {"lore_below", "lore"}
    assert held(change) > held(base)
    assert workspace.model("rebuild", "every") == change


def test_alternating_builds_find_each_versions_sizes(workspace):
    models = []
    for label, text in enumerate([LIBRARY, LIBRARY.replace("64", "640")] * 2):
        workspace.source.write_text(text)
        models.append(workspace.model("build", str(label)))
    assert models[:2] == models[2:]
    assert held(models[0]) < held(models[1])


@pytest.mark.parametrize("name", ["src/lib.rs", "build.rs"])
def test_a_source_given_back_its_contents_and_time_is_compiled_again(workspace, name):
    """Cargo takes the crate as up to date, since the file's time is before its last build."""
    (workspace.root / "lore-below" / "build.rs").write_text(BUILD_SCRIPT)
    workspace.source.write_text(
        LIBRARY.replace("64", 'include!(concat!(env!("OUT_DIR"), "/held")) + 64')
    )
    source = workspace.root / "lore-below" / name
    base = workspace.model("build", "base")
    backup = workspace.root / "backup"
    shutil.copy2(source, backup)
    source.write_text(source.read_text().replace("64", "640"))
    change = workspace.model("build", "change")
    assert held(change) > held(base)
    os.replace(backup, source)
    assert workspace.model("build", "again") == base


@pytest.mark.parametrize("name", ["lib.rs", "with space.rs"])
@pytest.mark.parametrize("replace", ["cp", "mv"])
def test_a_source_changed_while_it_compiles_is_compiled_again(workspace, replace, name):
    """The source changes once rustc has read it: by a write, or by a file with an earlier time
    moved over it, which cargo doesn't find afterward."""
    source = workspace.source.with_name(name)
    workspace.source.write_text(f'include!("{name}");')
    source.write_text(LIBRARY)
    following = workspace.root / "following"
    following.write_text(LIBRARY.replace("64", "640"))
    os.utime(following, (0, 0))
    workspace.rustc.write_text(
        CHANGING_RUSTC.replace("{replace}", replace)
        .replace("{following}", str(following))
        .replace("{source}", str(source))
    )
    found = workspace.model("build", "changed")
    assert held(found) > 640
    assert workspace.model("rebuild", "every") == found


def test_a_source_that_changes_at_each_compilation_fails_the_build(workspace):
    workspace.rustc.write_text(
        '#!/bin/sh\nrustc "$@" || exit\n'
        f'case "$*" in *"--crate-name lore_below "*) echo >> "{workspace.source}" ;; esac\n'
    )
    assert workspace.run("build", "changing") != 0
    assert not (workspace.out / "changing.json").exists()


def test_an_outdated_crate_its_dependent_does_not_compile_against_is_compiled_again(
    workspace,
):
    """`lore-below` gets back its earlier contents, with their earlier time, and `lore-client`
    changes to use them, so it doesn't compile against the build of the later ones."""
    base = workspace.model("build", "base")
    backup = workspace.root / "backup"
    shutil.copy2(workspace.source, backup)
    main = workspace.root / "lore-client" / "src" / "main.rs"
    workspace.source.write_text(LIBRARY.replace("size()", "later()"))
    main.write_text(MAIN.replace("size()", "later()"))
    workspace.model("build", "later")
    os.replace(backup, workspace.source)
    main.write_text(MAIN)
    assert workspace.model("build", "again") == base


def test_another_version_of_the_script_compiles_every_crate(workspace):
    first = workspace.model("build", "first")
    with (workspace.root / "scripts" / SCRIPT.name).open("a") as script:
        script.write("# Another version.\n")
    assert workspace.model("build", "second") == first
    assert workspace.compiled() == {"lore_below", "lore_beside", "lore"}


def test_builds_with_other_profile_settings_keep_their_own_sizes(workspace):
    other = {"CARGO_PROFILE_DEV_DEBUG_ASSERTIONS": "false"}
    checked = workspace.model("build", "checked")
    unchecked = workspace.model("build", "unchecked", **other)
    assert held(unchecked) < held(checked)
    assert workspace.model("build", "checked") == checked
    assert workspace.compiled() == set()
    assert workspace.model("build", "unchecked", **other) == unchecked
    assert workspace.compiled() == set()


def test_a_build_of_a_package_finds_its_futures_alone(workspace):
    workspace.model("build", "package")
    assert (workspace.out / "package-lore").is_file()
    package = workspace.model("build", "package", "-p", "lore-beside")
    assert set(package["futures"]) == {"{async fn body of beside()}"}
    assert not (workspace.out / "package-lore").exists()
    assert workspace.model("rebuild", "every", "-p", "lore-beside") == package


def test_a_rebuild_with_a_label_that_is_no_file_name_removes_nothing(workspace):
    first = workspace.model("build", "first")
    assert workspace.run("rebuild", "a/b") != 0
    assert workspace.model("build", "second") == first
    assert workspace.compiled() == set()


def test_a_build_that_does_not_compile_fails_and_writes_nothing(workspace):
    workspace.source.write_text(LIBRARY + "compile_error!();")
    assert workspace.run("build", "broken") != 0
    assert not (workspace.out / "broken.json").exists()
