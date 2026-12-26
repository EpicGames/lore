# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Tests for `scripts/check-local-trait-futures.py`, run against scratch workspaces."""

import importlib.util
import subprocess
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / "check-local-trait-futures.py"


def _load():
    spec = importlib.util.spec_from_file_location("check_local_trait_futures", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


CHECK = _load()

MANIFEST = """[package]
name = "scratch-crate"

[dependencies]
other-crate = { workspace = true }
renamed = { package = "real-name", version = "1" }

[target.'cfg(windows)'.dependencies]
windows-only = "1"
"""

TRAITS = """
pub trait Walk {
    async fn walk(&self);
    fn ahead(&self) -> impl Future<Output = ()> + Send;
    fn plain(&self) -> u32;
    fn provided(&self) -> impl Future<Output = ()> {
        async {}
    }
    fn takes_closure(&self, f: impl Fn(u8) -> u8) -> u8;
    fn paired(&self) -> (impl Future<Output = ()>, u8);
    fn listed(&self) -> [impl Sized; 2];
}

#[async_trait]
pub trait Boxed {
    async fn boxed(&self);
}
"""


def _workspace(
    scratch_dir,
    files: dict[str, str],
    macros: dict[str, str] | None = None,
    modules: str = "",
):
    """A scratch workspace holding `scratch-crate`, whose `src/` holds `TRAITS` and `modules` in
    `lib.rs` and `files` by their path in `src/`, and the procedural macro crate `lore-macro`,
    whose `src/` holds `macros`."""
    root = scratch_dir("local-trait-futures", create=True)
    crate = root / "scratch-crate"
    (crate / "src").mkdir(parents=True)
    (crate / "Cargo.toml").write_text(MANIFEST)
    (crate / "src" / "lib.rs").write_text(modules + TRAITS)
    for name, text in files.items():
        (crate / "src" / name).parent.mkdir(parents=True, exist_ok=True)
        (crate / "src" / name).write_text(text)
    if macros is not None:
        (root / "lore-macro" / "src").mkdir(parents=True)
        for name, text in macros.items():
            (root / "lore-macro" / "src" / name).write_text(text)
    return crate


def _found(scratch_dir, files, macros=None, modules="") -> set[tuple[str, str]]:
    crate = _workspace(scratch_dir, files, macros, modules)
    return {(finding.trait, finding.method) for finding in CHECK.check(crate)}


@pytest.mark.smoke
def test_an_impl_of_an_async_or_impl_trait_method_of_a_local_trait_is_found(
    scratch_dir,
):
    found = _found(
        scratch_dir,
        {
            "walker.rs": """
impl Walk for Walker {
    async fn walk(&self) {}
    fn ahead(&self) -> impl Future<Output = ()> + Send { async {} }
    fn plain(&self) -> u32 { 0 }
    fn takes_closure(&self, f: impl Fn(u8) -> u8) -> u8 { f(0) }
}
"""
        },
    )

    assert found == {("Walk", "walk"), ("Walk", "ahead")}


@pytest.mark.smoke
def test_a_provided_method_and_methods_returning_named_types_are_not_found(scratch_dir):
    found = _found(
        scratch_dir,
        {
            "walker.rs": """
impl Walk for Walker {
    fn plain(&self) -> u32 { 0 }
}

impl Walker {
    async fn walk(&self) {}
}
"""
        },
    )

    assert found == set()


@pytest.mark.smoke
def test_an_impl_of_a_trait_of_another_crate_is_not_found(scratch_dir):
    """A path that starts with a dependency's name, or with `::`, names another crate's trait, and
    so does a name a `use` gives another crate's trait where none of the crate's traits has it."""
    found = _found(
        scratch_dir,
        {
            "foreign.rs": """
use renamed::Walk as Renamed;

impl other_crate::Walk for Walker {
    async fn walk(&self) {}
}

impl Renamed for Third {
    async fn walk(&self) {}
}

impl ::windows_only::Walk for Fourth {
    async fn walk(&self) {}
}
"""
        },
    )

    assert found == set()


@pytest.mark.smoke
def test_an_impl_of_another_crate_s_trait_under_a_local_trait_s_name_is_found(
    scratch_dir,
):
    """A bare name is read by the name, whatever `use` items bring into scope: an impl of another
    crate's trait that a `use` brings in under the name of one of the crate's own traits is read as
    that trait's, and found where it implements a method that trait declares so."""
    found = _found(
        scratch_dir,
        {
            "foreign.rs": """
use other_crate::Walk;

impl Walk for Other {
    async fn walk(&self) {}
}
"""
        },
    )

    assert found == {("Walk", "walk")}


@pytest.mark.smoke
def test_an_impl_of_a_local_module_named_as_a_renamed_dependency_s_package_is_found(
    scratch_dir,
):
    found = _found(
        scratch_dir,
        {},
        modules="""
mod real_name {
    pub trait Walk {
        async fn walk(&self);
    }
}

impl real_name::Walk for Walker {
    async fn walk(&self) {}
}
""",
    )

    assert found == {("Walk", "walk")}


@pytest.mark.smoke
def test_an_impl_through_a_local_module_named_as_a_dependency_is_found(scratch_dir):
    """A module of the crate named as a dependency shadows it for a path that starts with the
    name, which a path that starts with `::` still names the dependency by."""
    crate = _workspace(
        scratch_dir,
        {},
        modules="""mod renamed {
    pub trait Walk {
        async fn walk(&self);
    }
}

impl renamed::Walk for Walker {
    async fn walk(&self) {}
}

impl ::renamed::Walk for Other {
    async fn walk(&self) {}
}
""",
    )
    found = {(finding.line, finding.method) for finding in CHECK.check(crate)}

    assert found == {(8, "walk")}


@pytest.mark.smoke
def test_a_method_only_test_util_builds_compile_is_not_found(scratch_dir):
    """An impl method declared under `cfg(feature = "test-util")` is code only test builds
    compile, inside an impl every build compiles; one under `cfg(not(...))` is not."""
    crate = _workspace(
        scratch_dir,
        {
            "gated.rs": """
pub trait Stroll {
    async fn stroll(&self) {}
}

impl Stroll for Walker {
    #[cfg(feature = "test-util")]
    async fn stroll(&self) {}
}

impl Stroll for Other {
    #[cfg(not(feature = "test-util"))]
    async fn stroll(&self) {}
}
"""
        },
    )
    found = {
        (finding.line, finding.trait, finding.method) for finding in CHECK.check(crate)
    }

    assert found == {(13, "Stroll", "stroll")}


@pytest.mark.smoke
def test_a_cfg_that_needs_test_util_among_other_conditions_exempts_its_method(
    scratch_dir,
):
    """A `cfg` that holds only with `test-util` on, also where `all` joins it with an `any` or a
    `not`, exempts its method; one that `any`, or a `not` around a condition that `test-util` off
    doesn't settle, lets hold without `test-util` does not."""
    crate = _workspace(
        scratch_dir,
        {
            "compound.rs": """
pub trait Amble {
    async fn amble(&self) {}
}

impl Amble for A {
    #[cfg(all(feature = "test-util", any(target_os = "linux", target_os = "macos")))]
    async fn amble(&self) {}
}

impl Amble for B {
    #[cfg(all(feature = "test-util", not(feature = "bench")))]
    async fn amble(&self) {}
}

impl Amble for C {
    #[cfg(any(feature = "test-util", unix))]
    async fn amble(&self) {}
}

impl Amble for D {
    #[cfg(not(all(not(feature = "test-util"), unix)))]
    async fn amble(&self) {}
}
"""
        },
    )
    found = {
        (finding.line, finding.trait, finding.method) for finding in CHECK.check(crate)
    }

    assert found == {(18, "Amble", "amble"), (23, "Amble", "amble")}


@pytest.mark.smoke
def test_a_method_a_macro_repetition_writes_is_read(scratch_dir):
    """A method inside a macro repetition `$( ... )` of an impl or a trait body is a method of
    that body, in the impl that implements it and in the trait that declares it."""
    crate = _workspace(
        scratch_dir,
        {
            "repeated.rs": """
macro_rules! walker {
    ($t:ty, $($body:block)?) => {
        impl Walk for $t {
            $(async fn walk(&self) $body)?
        }
    };
}

macro_rules! paced {
    ($($extra:tt)?) => {
        pub trait Paced {
            $(async fn pace(&self); $extra)?
        }
    };
}

impl Paced for Walker {
    async fn pace(&self) {}
}
"""
        },
    )
    found = {
        (finding.line, finding.trait, finding.method) for finding in CHECK.check(crate)
    }

    assert found == {(5, "Walk", "walk"), (19, "Paced", "pace")}


@pytest.mark.smoke
def test_an_impl_header_s_brackets_and_braces_hide_no_body(scratch_dir):
    """An impl header's braced const argument or array type ends neither the header nor the
    `test-util` gate around the impl: the gated impl is exempt, and the others are found."""
    crate = _workspace(
        scratch_dir,
        {
            "headers.rs": """
pub trait Gait<const N: usize> {
    async fn gait(&self);
}

#[cfg(feature = "test-util")]
impl Gait<{ 1 + 1 }> for Walker {
    async fn gait(&self) {}
}

impl Gait<{ 1 + 1 }> for Other {
    async fn gait(&self) {}
}

impl Gait<2> for [u8; 4] {
    async fn gait(&self) {}
}
"""
        },
    )
    found = {
        (finding.line, finding.trait, finding.method) for finding in CHECK.check(crate)
    }

    assert found == {(12, "Gait", "gait"), (16, "Gait", "gait")}


@pytest.mark.smoke
def test_a_method_a_quote_repetition_writes_is_read(scratch_dir):
    """A method inside a `quote!` repetition `#( ... )` of an impl body that a procedural macro
    writes is a method of that impl."""
    found = _found(
        scratch_dir,
        {},
        macros={
            "lib.rs": """
fn expand(body: Vec<TokenStream>) -> TokenStream {
    quote! {
        impl crate::Walk for Walker {
            #(async fn walk(&self) { #body })*
        }
    }
}
"""
        },
    )

    assert found == {("Walk", "walk")}


@pytest.mark.smoke
def test_a_braced_const_generic_argument_hides_no_method(scratch_dir):
    """A const generic argument in braces, in an impl's trait path or in a method's return type,
    is read past whole: neither its `<` nor its `{` opens generic arguments or a body."""
    crate = _workspace(
        scratch_dir,
        {
            "consts.rs": """
pub trait Stretch<const N: usize> {
    async fn stretch(&self);
}

impl Stretch<{ 1 << 2 }> for Walker {
    async fn stretch(&self) {}
}

pub trait Tag {
    fn tagged(&self) -> Tagged<{ 1 }, impl std::fmt::Debug>;
}

impl Tag for Walker {
    fn tagged(&self) -> Tagged<{ 1 }, impl std::fmt::Debug> {
        Tagged
    }
}
"""
        },
    )
    found = {
        (finding.line, finding.trait, finding.method) for finding in CHECK.check(crate)
    }

    assert found == {(7, "Stretch", "stretch"), (15, "Tag", "tagged")}


@pytest.mark.smoke
def test_a_raw_identifier_names_what_its_plain_spelling_names(scratch_dir):
    """`r#Stride` and `Stride` name one trait, and `r#stride` and `stride` one method, in a
    declaration and in an impl."""
    crate = _workspace(
        scratch_dir,
        {
            "raw.rs": """
pub trait r#Stride {
    async fn r#stride(&self);
}

impl Stride for Walker {
    async fn stride(&self) {}
}

impl r#Stride for Other {
    async fn r#stride(&self) {}
}
"""
        },
    )
    found = {
        (finding.line, finding.trait, finding.method) for finding in CHECK.check(crate)
    }

    assert found == {(7, "Stride", "stride"), (11, "Stride", "stride")}


@pytest.mark.smoke
def test_an_alias_through_a_local_module_named_as_a_dependency_is_found(scratch_dir):
    """A `use` that names a trait through a module of the crate named as a dependency gives the
    crate's own trait another name, and one that starts with `::` gives the dependency's."""
    crate = _workspace(
        scratch_dir,
        {},
        modules="""mod renamed {
    pub trait Walk {
        async fn walk(&self);
    }
}

use renamed::Walk as LocalWalk;
use ::renamed::Walk as ForeignWalk;

impl LocalWalk for Walker {
    async fn walk(&self) {}
}

impl ForeignWalk for Other {
    async fn walk(&self) {}
}
""",
    )
    found = {(finding.line, finding.method) for finding in CHECK.check(crate)}

    assert found == {(11, "walk")}


@pytest.mark.smoke
def test_an_impl_a_macro_writes_is_read_by_name_whatever_its_definition_imports(
    scratch_dir,
):
    """The trait an impl in a `macro_rules!` body names resolves where the macro is used, so the
    `use` items of the module that defines the macro don't rule out the crate's own trait."""
    found = _found(
        scratch_dir,
        {
            "defines.rs": """use other_crate::Walk;

macro_rules! walker {
    ($t:ty) => {
        impl Walk for $t {
            async fn walk(&self) {}
        }
    };
}
""",
            "uses.rs": "use crate::Walk;\n\nwalker!(Local);\n",
        },
        modules="#[macro_use]\nmod defines;\nmod uses;\n",
    )

    assert found == {("Walk", "walk")}


@pytest.mark.smoke
def test_an_async_trait_is_not_found(scratch_dir):
    found = _found(
        scratch_dir,
        {
            "boxed.rs": """
#[async_trait]
impl Boxed for Walker {
    async fn boxed(&self) {}
}
"""
        },
    )

    assert found == set()


@pytest.mark.smoke
def test_an_impl_of_a_trait_async_trait_boxes_under_a_cfg_alone_is_found(scratch_dir):
    found = _found(
        scratch_dir,
        {
            "boxed.rs": """
#[cfg_attr(windows, async_trait::async_trait)]
pub trait BoxedOnWindows {
    async fn boxed(&self);
}

#[cfg_attr(windows, async_trait::async_trait)]
impl BoxedOnWindows for Walker {
    async fn boxed(&self) {}
}
"""
        },
    )

    assert found == {("BoxedOnWindows", "boxed")}


@pytest.mark.smoke
def test_an_impl_through_a_module_path_alias_or_cfg_is_found(scratch_dir):
    crate = _workspace(
        scratch_dir,
        {
            "paths.rs": """
use crate::walk;
use crate::Walk as Stepping;
use other_crate::Walk as OtherWalk;

impl walk::Walk for First {
    fn ahead(&self) -> impl Future<Output = ()> + Send { async {} }
}

#[cfg(windows)]
impl<T: Send> Stepping for Second<T> where T: Sync {
    async fn walk(&self) {}
}

#[cfg(target_os = "macos")]
impl crate::Walk for Third {
    async fn walk(&self) {}
}

impl Walk for Fourth {
    async fn walk(&self) {}
}
"""
        },
    )
    found = {(finding.line, finding.method) for finding in CHECK.check(crate)}

    assert found == {(7, "ahead"), (12, "walk"), (17, "walk"), (21, "walk")}


@pytest.mark.smoke
def test_an_impl_through_a_re_export_under_another_name_is_found(scratch_dir):
    found = _found(
        scratch_dir,
        {
            "prelude.rs": "pub use crate::Walk as Stepping;\npub use self::Stepping as Pacing;\n",
            "walker.rs": """
impl crate::prelude::Stepping for First {
    async fn walk(&self) {}
}

use crate::prelude::Pacing;

impl Pacing for Second {
    fn ahead(&self) -> impl Future<Output = ()> + Send { async {} }
}
""",
        },
    )

    assert found == {("Stepping", "walk"), ("Pacing", "ahead")}


@pytest.mark.smoke
def test_an_impl_of_a_name_one_cfg_imports_from_the_crate_is_found(scratch_dir):
    """The name a `use` gives one of the crate's traits stands for that trait wherever the crate
    uses it, under any `cfg`, and a finding names the trait by the name the impl writes."""
    found = _found(
        scratch_dir,
        {
            "platform.rs": """
#[cfg(windows)]
use crate::Walk as Walker;
#[cfg(not(windows))]
use other_crate::Walk as Walker;

impl Walker for Windowed {
    async fn walk(&self) {}
}
""",
            "reversed.rs": """
#[cfg(not(windows))]
use other_crate::Walk as Walker;
#[cfg(windows)]
use crate::Walk as Walker;

impl Walker for Reversed {
    fn ahead(&self) -> impl Future<Output = ()> + Send { async {} }
}
""",
        },
    )

    assert found == {("Walker", "walk"), ("Walker", "ahead")}


@pytest.mark.smoke
def test_an_impl_of_a_name_imports_give_two_local_traits_is_checked_against_both(
    scratch_dir,
):
    """A name `use` items give two of the crate's traits stands for both, and an impl of it is
    found where either declares the method so."""
    found = _found(
        scratch_dir,
        {
            "platform.rs": """
#[cfg(unix)]
use crate::Calm as Either;
#[cfg(windows)]
use crate::Walk as Either;

impl Either for Windowed {
    async fn walk(&self) {}
}
""",
        },
        modules="pub trait Calm {\n    fn walk(&self) -> u32;\n}\n",
    )

    assert found == {("Either", "walk")}


PACES = {
    "a.rs": "pub trait Pace {\n    async fn pace(&self);\n}\n",
    "b.rs": "pub trait Pace {\n    fn pace(&self) -> u32;\n}\n",
}
PACE_MODULES = "pub mod a;\npub mod b;\n"


@pytest.mark.smoke
def test_an_impl_is_checked_against_the_trait_its_module_path_names(scratch_dir):
    crate = _workspace(
        scratch_dir,
        PACES
        | {
            "walker.rs": """
impl crate::b::Pace for First {
    fn pace(&self) -> u32 { 0 }
}

impl crate::a::Pace for Second {
    async fn pace(&self) {}
}

mod inner {
    impl self::super::super::b::Pace for Third {
        fn pace(&self) -> u32 { 0 }
    }
}
""",
            "nested/mod.rs": "impl super::a::Pace for Fourth {\n    async fn pace(&self) {}\n}\n",
        },
        modules=PACE_MODULES + "mod walker;\nmod nested;\n",
    )
    found = {
        (
            finding.path.parent.name + "/" + finding.path.name,
            finding.line,
            finding.trait,
        )
        for finding in CHECK.check(crate)
    }

    assert found == {("src/walker.rs", 7, "a::Pace"), ("nested/mod.rs", 2, "a::Pace")}


@pytest.mark.smoke
def test_a_path_to_a_name_a_module_also_imports_is_read_by_name(
    scratch_dir,
):
    found = _found(
        scratch_dir,
        PACES
        | {
            "p.rs": """
#[cfg(unix)]
pub trait Pace {
    fn pace(&self) -> u32;
}
#[cfg(windows)]
pub use crate::a::Pace;
""",
            "c.rs": "impl crate::p::Pace for X {\n    async fn pace(&self) {}\n}\n",
        },
        modules=PACE_MODULES + "pub mod p;\n",
    )

    assert found == {("Pace", "pace")}


@pytest.mark.smoke
def test_a_path_into_a_module_with_a_glob_import_is_read_by_name(scratch_dir):
    found = _found(
        scratch_dir,
        PACES
        | {
            "p.rs": """
#[cfg(unix)]
pub trait Pace {
    fn pace(&self) -> u32;
}
#[cfg(windows)]
pub use crate::a::*;
""",
            "c.rs": "#[cfg(windows)]\nimpl crate::p::Pace for X {\n    async fn pace(&self) {}\n}\n",
        },
        modules=PACE_MODULES + "pub mod p;\n",
    )

    assert found == {("Pace", "pace")}


@pytest.mark.smoke
def test_an_impl_in_a_macro_body_is_read_by_name_unless_rooted_at_dollar_crate(
    scratch_dir,
):
    crate = _workspace(
        scratch_dir,
        PACES
        | {
            "m.rs": """
use crate::b::Pace;
macro_rules! by_name {
    ($t:ident) => { impl Pace for $t { async fn pace(&self) {} } };
}
macro_rules! rooted {
    ($t:ident) => { impl $crate::b::Pace for $t { fn pace(&self) -> u32 { 0 } } };
}
""",
        },
        modules=PACE_MODULES + "mod m;\n",
    )
    found = {(finding.line, finding.method) for finding in CHECK.check(crate)}

    assert found == {(4, "pace")}


@pytest.mark.smoke
def test_a_use_in_a_block_leaves_its_name_to_be_read_by_name(scratch_dir):
    found = _found(
        scratch_dir,
        PACES
        | {
            "c.rs": """
use crate::a::*;
fn f() {
    use crate::b::Pace;
}
impl Pace for X {
    async fn pace(&self) {}
}
""",
        },
        modules=PACE_MODULES + "mod c;\n",
    )

    assert found == {("Pace", "pace")}


@pytest.mark.smoke
def test_a_self_path_in_a_macro_body_is_read_by_name(scratch_dir):
    found = _found(
        scratch_dir,
        PACES
        | {
            "m.rs": """
pub trait Pace {
    fn pace(&self) -> u32;
}
macro_rules! mk {
    ($t:ident) => { impl self::Pace for $t { async fn pace(&self) {} } };
}
""",
        },
        modules=PACE_MODULES + "mod m;\n",
    )

    assert found == {("Pace", "pace")}


BOUND_ELSEWHERE = {
    "a_macro_body_elsewhere": {
        "m.rs": "macro_rules! bring {\n    () => { use crate::a::Pace; };\n}\n",
    },
    "an_include_in_the_module": {"include.rs": ""},
    "a_module_with_a_path_attribute": {"q.rs": ""},
}
BOUND_ELSEWHERE_MODULES = {
    "a_macro_body_elsewhere": "mod m;\n",
    "an_include_in_the_module": "",
    "a_module_with_a_path_attribute": '#[path = "q.rs"]\nmod renamed;\n',
}


@pytest.mark.smoke
@pytest.mark.parametrize("case", sorted(BOUND_ELSEWHERE))
def test_a_path_whose_segment_something_else_may_bind_is_read_by_name(
    scratch_dir, case
):
    paces = dict(PACES)
    if case == "an_include_in_the_module":
        paces["b.rs"] += 'include!("include.rs");\n'
    found = _found(
        scratch_dir,
        paces
        | BOUND_ELSEWHERE[case]
        | {"c.rs": "impl crate::b::Pace for X {\n    fn pace(&self) -> u32 { 0 }\n}\n"},
        modules=PACE_MODULES + "mod c;\n" + BOUND_ELSEWHERE_MODULES[case],
    )

    assert found == {("Pace", "pace")}


@pytest.mark.smoke
def test_a_name_a_procedural_macro_binds_is_read_by_name(scratch_dir):
    found = _found(
        scratch_dir,
        PACES
        | {"c.rs": "impl crate::b::Pace for X {\n    fn pace(&self) -> u32 { 0 }\n}\n"},
        macros={"lib.rs": "fn expand() { quote! { use crate::a::Pace; } }\n"},
        modules=PACE_MODULES + "mod c;\n",
    )

    assert found == {("Pace", "pace")}


UNCERTAIN_PATHS = {
    "a_module_named_like_a_dependency": {
        "c.rs": """
use crate::other_crate;
impl other_crate::Pace for A {
    async fn pace(&self) {}
}
""",
        "other_crate.rs": "pub use crate::a::Pace;\n",
    },
    "a_module_and_an_alias_under_other_cfgs": {
        "c.rs": """
#[cfg(unix)]
mod imp {
    pub use crate::b::Pace;
}
#[cfg(windows)]
use crate::a as imp;
impl imp::Pace for B {
    async fn pace(&self) {}
}
""",
    },
    "a_glob_beside_an_import": {
        "c.rs": """
#[cfg(unix)]
use crate::b::Pace;
#[cfg(windows)]
use crate::a::*;
impl Pace for C {
    async fn pace(&self) {}
}
""",
    },
    "a_module_with_a_path_attribute": {
        "c.rs": """
#[cfg(unix)]
mod imp;
#[cfg(windows)]
#[path = "imp_win.rs"]
mod imp;
impl imp::Pace for D {
    async fn pace(&self) {}
}
""",
        "c/imp.rs": "pub use crate::b::Pace;\n",
        "c/imp_win.rs": "pub use crate::a::Pace;\n",
    },
    "a_use_in_a_block": {
        "c.rs": """
use crate::b::Pace;
fn f() {
    use crate::a::Pace;
    impl Pace for E {
        async fn pace(&self) {}
    }
}
""",
    },
    "a_trait_a_macro_declares": {
        "c.rs": """
use crate::b::Pace;
macro_rules! declare {
    () => {
        pub trait Pace {
            async fn pace(&self);
        }
    };
}
impl Pace for G {
    async fn pace(&self) {}
}
""",
    },
    "a_use_in_a_parenthesised_macro_body": {
        "c.rs": """
use crate::b::Pace;
macro_rules! bring (
    () => ( fn g() {} use crate::a::Pace; )
);
impl Pace for H {
    async fn pace(&self) {}
}
""",
    },
}


@pytest.mark.smoke
@pytest.mark.parametrize("case", sorted(UNCERTAIN_PATHS))
def test_an_impl_is_found_through_every_binding_its_path_may_have(scratch_dir, case):
    found = _found(
        scratch_dir, PACES | UNCERTAIN_PATHS[case], modules=PACE_MODULES + "mod c;\n"
    )

    assert {method for _, method in found} == {"pace"}


@pytest.mark.smoke
def test_a_cycle_of_re_exports_under_other_cfgs_is_read_by_name(scratch_dir):
    found = _found(
        scratch_dir,
        {
            "c.rs": """
mod x {
    #[cfg(unix)]
    pub trait Pace {
        fn pace(&self) -> u32;
    }
    #[cfg(windows)]
    pub use super::y::Pace;
}
mod y {
    #[cfg(unix)]
    pub use super::x::Pace;
    #[cfg(windows)]
    pub trait Pace {
        async fn pace(&self);
    }
}
impl x::Pace for F {
    async fn pace(&self) {}
}
""",
        },
        modules="mod c;\n",
    )

    assert found == {("Pace", "pace")}


@pytest.mark.smoke
def test_an_impl_of_a_method_returning_impl_trait_in_a_tuple_or_array_is_found(
    scratch_dir,
):
    found = _found(
        scratch_dir,
        {
            "nested.rs": """
impl Walk for Walker {
    fn paired(&self) -> (impl Future<Output = ()>, u8) { (async {}, 0) }
    fn listed(&self) -> [impl Sized; 2] { [0, 0] }
}
"""
        },
    )

    assert found == {("Walk", "paired"), ("Walk", "listed")}


@pytest.mark.smoke
def test_an_import_in_another_module_hides_no_impl(scratch_dir):
    found = _found(
        scratch_dir,
        {
            "scopes.rs": """
mod elsewhere {
    use other_crate::Walk;

    impl Walk for Foreign {
        async fn walk(&self) {}
    }
}

impl Walk for Local {
    async fn walk(&self) {}
}
"""
        },
    )

    assert found == {("Walk", "walk")}


@pytest.mark.smoke
def test_an_import_in_a_function_hides_no_impl(scratch_dir):
    """A function's `use` of another crate's trait under a name of the crate's own trait hides no
    impl of the name, inside the function or outside it: each is read by the name."""
    crate = _workspace(
        scratch_dir,
        {
            "scopes.rs": """fn helper() {
    use other_crate::Walk;
    impl Walk for Foreign {
        async fn walk(&self) {}
    }
}
impl Walk for Local {
    async fn walk(&self) {}
}
"""
        },
        modules="mod scopes;\n",
    )
    found = {(finding.line, finding.method) for finding in CHECK.check(crate)}

    assert found == {(4, "walk"), (8, "walk")}


@pytest.mark.smoke
def test_a_file_an_inline_test_util_module_declares_is_not_checked(scratch_dir):
    crate = _workspace(
        scratch_dir,
        {
            "tests/adapter.rs": "impl Walk for Adapter {\n    async fn walk(&self) {}\n}\n",
            "kept/shipped.rs": "impl Walk for Shipped {\n    async fn walk(&self) {}\n}\n",
        },
        None,
        """
#[cfg(feature = "test-util")]
mod tests {
    mod adapter;
}
mod kept {
    mod shipped;
}
""",
    )
    found = {(finding.path.name, finding.method) for finding in CHECK.check(crate)}

    assert found == {("shipped.rs", "walk")}


@pytest.mark.smoke
def test_an_impl_inside_a_macro_is_found(scratch_dir):
    crate = _workspace(
        scratch_dir,
        {
            "rules.rs": """
macro_rules! walker {
    ($name:ident) => {
        impl Walk for $name {
            async fn walk(&self) {}
        }
    };
}

macro_rules! each {
    ($($name:ident),*) => {
        $(impl Walk for $name {
            async fn walk(&self) {}
        })*
    };
}

macro_rules! repeated {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        impl Walk for $name {
            fn ahead(&self) -> impl Future<Output = ()> + Send { async {} }
        }
    };
}

macro_rules! any_trait {
    ($trait:path, $name:ident) => {
        impl $trait for $name {
            fn opaque(&self) -> impl Sized {}
        }
    };
}

macro_rules! parenthesized {
    ($name:ident) => (impl Walk for $name {
        async fn walk(&self) {}
    });
}
"""
        },
    )
    found = {(finding.line, finding.method) for finding in CHECK.check(crate)}

    assert found == {
        (5, "walk"),
        (13, "walk"),
        (22, "ahead"),
        (30, "opaque"),
        (37, "walk"),
    }


@pytest.mark.smoke
def test_an_impl_whose_trait_a_quote_interpolation_names_is_found(scratch_dir):
    found = _found(
        scratch_dir,
        {},
        {
            "lib.rs": """
fn expand(trait_path: Path, name: Ident) -> TokenStream {
    quote! {
        impl #trait_path for #name {
            async fn walk(&self) {}
        }
    }
}

fn each(names: Vec<Ident>) -> TokenStream {
    quote! {
        #(impl crate::Walk for #names {
            async fn walk(&self) {}
        })*
    }
}

fn repeated(attributes: Vec<Attribute>, name: Ident) -> TokenStream {
    quote! {
        #(#attributes)*
        impl crate::Walk for #name {
            fn ahead(&self) -> impl Future<Output = ()> + Send { async {} }
        }
    }
}
"""
        },
    )

    assert found == {("#trait_path", "walk"), ("Walk", "walk"), ("Walk", "ahead")}


@pytest.mark.smoke
def test_an_impl_a_procedural_macro_writes_is_found(scratch_dir):
    found = _found(
        scratch_dir,
        {},
        {
            "lib.rs": """
fn expand(name: Ident) -> TokenStream {
    quote! {
        #helpers
        impl crate::Walk for #name {
            fn ahead(&self) -> impl ::core::future::Future<Output = ()> + Send {
                async {}
            }
        }
    }
}
"""
        },
    )

    assert found == {("Walk", "ahead")}


@pytest.mark.smoke
def test_code_only_test_util_builds_compile_is_not_found(scratch_dir):
    crate = _workspace(
        scratch_dir,
        {
            "suite.rs": "mod nested;\nimpl Walk for Suite {\n    async fn walk(&self) {}\n}\n",
            "suite/nested.rs": "impl Walk for Nested {\n    async fn walk(&self) {}\n}\n",
            "switched.rs": "impl Walk for Switched {\n    async fn walk(&self) {}\n}\n",
            "shipped.rs": """
#[cfg(feature = "test-util")]
pub mod test_util {
    impl crate::Walk for Inline {
        async fn walk(&self) {}
    }
}

#[cfg(feature = "test-util")]
impl crate::Walk for Gated {
    async fn walk(&self) {}
}

#[cfg(not(feature = "test-util"))]
impl crate::Walk for Ungated {
    fn ahead(&self) -> impl Future<Output = ()> + Send { async {} }
}

#[cfg_attr(feature = "test-util", derive(Debug))]
#[cfg(unix)]
impl crate::Walk for DerivedInTests {
    async fn walk(&self) {}
}
""",
        },
        None,
        """
#[cfg(feature = "test-util")]
pub mod suite;
#[cfg(not(feature = "test-util"))]
mod switched;
#[cfg(feature = "test-util")]
pub mod switched;
mod shipped;
""",
    )

    found = {(finding.path.name, finding.method) for finding in CHECK.check(crate)}

    assert found == {
        ("switched.rs", "walk"),
        ("shipped.rs", "ahead"),
        ("shipped.rs", "walk"),
    }


@pytest.mark.smoke
def test_comments_and_strings_are_not_read(scratch_dir):
    found = _found(
        scratch_dir,
        {
            "text.rs": """
// impl Walk for Commented { async fn walk(&self) {} }
/* impl Walk for Blocked { /* nested */ async fn walk(&self) {} } */
const TEXT: &str = "impl Walk for Quoted { async fn walk(&self) {} }";
const RAW: &str = r#"impl Walk for Raw { async fn walk(&self) {} }"#;
const QUOTE: char = '"';
fn lifetime<'a>(value: &'a str) -> &'a str { value }
"""
        },
    )

    assert found == set()


@pytest.mark.smoke
def test_the_command_exits_one_on_a_finding_and_zero_without(scratch_dir):
    with_finding = _workspace(
        scratch_dir,
        {"walker.rs": "impl Walk for Walker {\n    async fn walk(&self) {}\n}\n"},
    )
    without = _workspace(scratch_dir, {})

    failed = subprocess.run(
        [sys.executable, str(SCRIPT), str(with_finding)],
        capture_output=True,
        check=False,
    )
    passed = subprocess.run(
        [sys.executable, str(SCRIPT), str(without)], capture_output=True, check=False
    )

    assert failed.returncode == 1
    assert passed.returncode == 0
