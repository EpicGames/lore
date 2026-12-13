// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The arithmetic behind a [`RuleIndex`] answer, which nothing outside the
//! module can reach, the rules [`FilterInstance::add_path_inclusion`]
//! produces, and the verdicts of authored rules where they depend on which
//! lines a step visits. The other behaviour of authored rules is asserted in
//! `tests/unit/filter/rules.rs`, except the subtree companion an escaped
//! trailing `*` does not get.

mod rules;

use lore_revision::filter::*;
use lore_revision::util::path::RelativePath;

/// Both bounds over every construct the compiler can hand the index.
///
/// The upper bound is the one that has to be an over-estimate: it decides
/// whether a rule is dropped from an answer, and a bound that is too small
/// drops content with nothing downstream able to tell. It is checked beside
/// the lower one, since a pair that crossed would describe a rule able to
/// match at no depth at all.
///
/// The compiled glob is asserted too, because the bounds read the compiled
/// text rather than the authored rule, and the interesting rows differ in
/// how `compile` treats them: a leading separator is what decides whether
/// `*` is a name rule or a path one, and `**/a/b` keeps a prefix that
/// `**/name` loses.
#[test]
fn the_depth_bounds_agree_on_every_glob_shape() {
    // Authored rule, compiled glob, name rule, fewest, most.
    let cases: &[(&str, &str, bool, u32, u32)] = &[
        ("/Engine/Intermediate", "engine/intermediate", false, 2, 2),
        ("/*", "*", false, 1, 1),
        ("/Some/**/Path", "some/**/path", false, 2, u32::MAX),
        ("*.tmp", "*.tmp", true, 1, u32::MAX),
        ("Thumbs.db", "thumbs.db", true, 1, u32::MAX),
        ("**/a/b", "**/a/b", false, 2, u32::MAX),
        ("**/node_modules", "node_modules", true, 1, u32::MAX),
        ("/engine/**", "engine/**", false, 2, u32::MAX),
        ("**", "**", false, 1, u32::MAX),
        // A brace group expands to no more components than its text, so
        // counting the text stays an upper bound over both alternatives. In a
        // glob compared as text it is text; in one the matcher evaluates, a
        // group holding a `/` may expand to fewer, so the lower bound is 1.
        ("/a{b,c/d}", "a{b,c/d}", false, 2, 2),
        ("/a{b,c/d}*", "a{b,c/d}*", false, 1, 2),
        ("/{a,b/c}*", "{a,b/c}*", false, 1, 2),
        ("/{a,b}/c*", "{a,b}/c*", false, 2, 2),
        // Two or more `*` as a whole component compile to `**`, and to `*/**`
        // before an escaped `/`, where they match at least one component.
        ("/a/***/b", "a/**/b", false, 2, u32::MAX),
        ("/a/***", "a/**", false, 2, u32::MAX),
        ("***/a", "a", true, 1, u32::MAX),
        ("/**/a", "a", true, 1, u32::MAX),
        ("/***/a", "a", true, 1, u32::MAX),
        ("/**/a/b", "**/a/b", false, 2, u32::MAX),
        ("/a/**\\/b", "a/*/**/b", false, 3, u32::MAX),
        ("/a/***\\/b", "a/*/**/b", false, 3, u32::MAX),
        ("**\\/b", "*/**/b", false, 2, u32::MAX),
        ("/a\\/**\\/b\\/c", "a\\/*/**/b\\/c", false, 4, u32::MAX),
        ("/a\\/**/b", "a\\/**/b", false, 2, u32::MAX),
        ("/a**\\/b", "a**\\/b", false, 2, 2),
        // A bracket expression matches one character other than a separator,
        // whatever it holds, and an escaped or unclosed `[` opens none. A `/`
        // between the first `[` and the last `]` may match no separator, so the
        // lower bound is 1.
        ("/x[a/b]y", "x[a/b]y", false, 1, 2),
        ("/a[b/c]/d", "a[b/c]/d", false, 1, 3),
        ("/[a]/[b]", "[a]/[b]", false, 1, 2),
        ("/a[!x]b", "a[!x]b", false, 1, 1),
        ("/a[^x]b", "a[^x]b", false, 1, 1),
        ("/a[--0]b", "a[--0]b", false, 1, 1),
        ("/src/*.[ch]", "src/*.[ch]", false, 2, 2),
        ("/a/\\[b\\]", "a/\\[b\\]", false, 2, 2),
        ("/a/[b", "a/[b", false, 2, 2),
        // Two or more `*` sharing their component with other text are `*`.
        ("/a**", "a**", false, 1, 1),
        ("/a***", "a***", false, 1, 1),
        ("/**b", "**b", false, 1, 1),
        ("/a**b", "a**b", false, 1, 1),
        ("/a/b**", "a/b**", false, 2, 2),
        ("/a/**b/c", "a/**b/c", false, 3, 3),
        // A leading `!` that reaches the glob is a literal character, not a
        // negation that would match at any depth.
        ("/!Temp*", "!temp*", false, 1, 1),
        ("/!a/b", "!a/b", false, 2, 2),
    ];

    for (rule, glob, filename, min, max) in cases {
        let (compiled, compiled_filename, _) = FilterInstance::compile(rule);
        assert_eq!(
            (compiled.as_str(), compiled_filename),
            (*glob, *filename),
            "{rule} compiled to something else"
        );
        let braced = glob.contains('{') && !is_literal(glob);
        assert_eq!(
            FilterInstance::depth_range(glob, *filename, braced),
            (*min, *max),
            "{rule} has different bounds"
        );
        assert!(*min <= *max, "{rule} can match at no depth at all");
    }
}

/// A reach holding no rule matters to no query, whatever it is asked, and
/// line zero still matters to a floor of zero.
///
/// The default is what every unvisited node carries and what a filter with
/// no rules of that polarity carries throughout, which is the commonest
/// filter there is. Line zero is the boundary the count encoding turns on:
/// one off and either no rule is ever consulted or an empty index answers
/// for a rule it does not hold.
#[test]
fn an_empty_reach_reaches_nothing() {
    let empty = RuleReach::default();
    for floor in [0, 1, u32::MAX] {
        for depth in [0, 1, u32::MAX] {
            assert!(!empty.reaches(floor, depth), "floor {floor}, depth {depth}");
        }
    }
    assert!(
        RuleReach::rule(0, 1).reaches(0, 0),
        "the first line of a filter has to clear a floor of zero"
    );
}

/// A filter re-includes below an excluded directory only through an inclusion that can land
/// below one: a name rule matches at any depth but re-opens no directory a rule excluded.
#[test]
fn a_filter_reincludes_only_through_an_inclusion_below_a_directory() {
    for (rules, reincludes) in [
        (&[][..], false),
        (&["/engine/", "*.tmp"][..], false),
        (&["/*", "!*.ini"][..], false),
        (&["/*", "!/game/saved/config/"][..], true),
        (&["/*", "!*/saved/config/"][..], true),
    ] {
        let mut filter = FilterInstance::default();
        add_rules(&mut filter, rules);
        assert_eq!(filter.reincludes(), reincludes, "{rules:?}");
    }
}

/// Adds `rules` to `filter` in authored order, a leading `!` marking an
/// inclusion.
fn add_rules(filter: &mut FilterInstance, rules: &[&str]) {
    for rule in rules {
        match rule.strip_prefix('!') {
            Some(inclusion) => filter.add_inclusion(inclusion).expect("include"),
            None => filter.add_exclusion(rule).expect("exclude"),
        }
    }
}

fn path(text: &str) -> RelativePath {
    RelativePath::new_from_initial_path(text).expect("a path")
}

/// The filter `add` builds, alone, which a step scans, and padded with copies of
/// the exclusion `/padding`, which a step reads through the index once there are
/// [`INDEXED_LINES`] lines. With all of them before the lines `add` adds, those
/// are listed one at a time; with one fewer, the first of them lists every line;
/// and with all of them after, the padding does.
fn layouts(add: impl Fn(&mut FilterInstance)) -> [(&'static str, FilterInstance); 4] {
    [
        ("alone", 0, 0),
        ("after padding", INDEXED_LINES, 0),
        ("after padding one line short", INDEXED_LINES - 1, 0),
        ("before padding", 0, INDEXED_LINES),
    ]
    .map(|(layout, before, after)| {
        let mut filter = FilterInstance::default();
        for _ in 0..before {
            filter.add_exclusion("/padding").expect("exclude");
        }
        add(&mut filter);
        for _ in 0..after {
            filter.add_exclusion("/padding").expect("exclude");
        }
        (layout, filter)
    })
}

/// Asserts that `rules` exclude each of `excluded` and none of `included`, all
/// asked about as files, in every one of their [`layouts`].
fn assert_verdicts(rules: &[&str], excluded: &[&str], included: &[&str]) {
    for (layout, filter) in layouts(|filter| add_rules(filter, rules)) {
        for file in excluded {
            assert!(
                filter.excludes(&path(file), false),
                "{rules:?} {layout} keeps {file}"
            );
        }
        for file in included {
            assert!(
                !filter.excludes(&path(file), false),
                "{rules:?} {layout} drops {file}"
            );
        }
    }
}

/// A filter that excludes every path and re-includes `added` through
/// [`FilterInstance::add_path_inclusion`].
fn path_inclusion(added: &RelativePath) -> FilterInstance {
    let mut filter = FilterInstance::default();
    filter.add_exclusion("**").expect("exclude");
    filter.add_path_inclusion(added);
    filter
}

/// A path inclusion re-includes the path and everything below it, and no other
/// path its text matches as a glob or as a name, whatever its case and
/// characters, and at the top level too.
#[test]
fn a_path_inclusion_reincludes_its_path_alone() {
    for (added, others) in [
        ("dir/[x].txt", &["dir/x.txt"][..]),
        ("d/[x]/f", &["d/x/f"][..]),
        ("{guid}/[x].txt", &["guid/x.txt"][..]),
        ("**/f.txt", &["f.txt", "a/f.txt"][..]),
        ("dir/notes*", &["dir/notes", "dir/notesx"][..]),
        ("[x].txt", &["x.txt", "d/[x].txt"][..]),
        ("a{b,c}.txt", &["ab.txt", "d/a{b,c}.txt"][..]),
        ("Dir/\u{c4}[X].txt", &["dir/\u{e4}x.txt"][..]),
        ("!x/f.txt", &["x/f.txt"][..]),
        ("#x.txt", &["x.txt"][..]),
        (" x/f.txt", &["x/f.txt"][..]),
    ] {
        let added_path = path(added);
        for (layout, filter) in layouts(|filter| {
            filter.add_exclusion("**").expect("exclude");
            filter.add_path_inclusion(&added_path);
        }) {
            for kept in [added.to_lowercase(), format!("{added}/x")] {
                assert!(
                    !filter.excludes(&path(&kept), false),
                    "{added} {layout} does not re-include {kept}"
                );
            }
            for other in others {
                assert!(
                    filter.excludes(&path(other), false),
                    "{added} {layout} re-includes {other}"
                );
            }
        }
    }
}

/// A path inclusion sends a walk towards its path and nowhere else, whatever
/// its first component holds: the index records every component as text.
#[test]
fn a_path_inclusion_bounds_the_walk_whatever_its_first_component_holds() {
    for first in ["{guid}", "[x]", "x]", "*", "?", "**", "a\\b"] {
        let filter = path_inclusion(&RelativePath::new_from_clean_parts(first, "f.txt"));
        let descends = |directory: &RelativePath| {
            let state = filter.child_exclusion_state(FilterState::ROOT, directory, true);
            filter.should_descend(state, directory)
        };
        assert!(
            descends(&RelativePath::new_from_clean_parts(first, "")),
            "the walk never reaches {first}/f.txt"
        );
        assert!(
            !descends(&path("engine")),
            "{first}/f.txt sends the walk into engine"
        );
        assert!(
            filter.excludes_subtree(&path("engine")),
            "{first}/f.txt holds engine open"
        );
    }
}

/// A path inclusion and a rule holding the same component text reach apart,
/// whichever is added first, at a node narrow enough to scan and at one wide
/// enough to search, whose other edges sort before both: `[x]` names the
/// directory `[x]` in the path `[x]/b/f`, and the directory `x` in the rule
/// `/[x]/a/`.
#[test]
fn a_path_inclusion_and_a_rule_with_its_text_reach_apart() {
    for (path_first, siblings) in [
        (true, 0),
        (false, 0),
        (true, SCANNED_CHILDREN),
        (false, SCANNED_CHILDREN),
    ] {
        for (layout, filter) in layouts(|filter| {
            filter.add_exclusion("**").expect("exclude");
            for sibling in 0..siblings {
                filter
                    .add_inclusion(&format!("/{sibling:02}/f"))
                    .expect("include");
            }
            if path_first {
                filter.add_path_inclusion(&path("[x]/b/f"));
            }
            filter.add_inclusion("/[x]/a/").expect("include");
            if !path_first {
                filter.add_path_inclusion(&path("[x]/b/f"));
            }
        }) {
            for kept in ["[x]/b/f/g", "x/a/g"] {
                assert!(
                    !filter.excludes(&path(kept), false),
                    "{kept} is excluded {layout} beside {siblings} siblings, the path inclusion added first: {path_first}"
                );
            }
        }
    }
}

/// An authored rule ending in `*` gets no subtree companion, escaped or not:
/// with `**` and `!art/foo\*`, `art/foo*` comes back and nothing below it does.
#[test]
fn an_authored_rule_ending_in_an_escaped_star_gets_no_companion() {
    let mut filter = FilterInstance::default();
    filter.add_exclusion("**").expect("exclude");
    filter.add_inclusion("art/foo\\*").expect("include");
    assert!(
        !filter.excludes(&path("art/foo*"), false),
        "art/foo\\* does not re-include art/foo*"
    );
    assert!(
        filter.excludes(&path("art/foo*/x.png"), false),
        "art/foo\\* re-includes art/foo*/x.png"
    );
}

/// Lines listed under different leading components apply in authored order: a
/// name rule listed at the root and a rule listed under `a/b` each override
/// the other when authored after it.
#[test]
fn lines_under_different_prefixes_apply_in_authored_order() {
    let shared = ["/**", "!/a/**", "/a/b/c/**"];
    for name_rule_last in [false, true] {
        let mut rules = shared.to_vec();
        if name_rule_last {
            rules.extend(["!/a/b/*.tmp", "*.tmp"]);
        } else {
            rules.extend(["*.tmp", "!/a/b/*.tmp"]);
        }
        let (excluded, included) = if name_rule_last {
            (["z/x", "a/x.tmp", "a/b/c/x", "a/b/x.tmp"], ["a/x", "a/b/x"])
        } else {
            (
                ["z/x", "a/x.tmp", "a/b/c/x", "a/b/c/x.tmp"],
                ["a/x", "a/b/x.tmp"],
            )
        };
        assert_verdicts(&rules, &excluded, &included);
    }
}

/// Below an excluded directory, a line authored before the line that excluded it
/// re-includes nothing, whether it is listed at the root, as `!*/drop/y` is, or
/// under the directory's own components, as the `src/**` companion of `!/src`
/// is; and one authored after it does. `!/src/drop/z` keeps a fold going past
/// `src/drop`, so the step below it runs.
#[test]
fn the_floor_holds_for_every_list() {
    assert_verdicts(
        &["/**", "!/src", "!*/drop/y", "/src/*", "!/src/drop/z"],
        &["src/drop/y"],
        &["src", "src/drop/z"],
    );
    assert_verdicts(
        &["/**", "!/src", "/src/*", "!*/drop/y"],
        &[],
        &["src", "src/drop/y"],
    );
}

/// The floor below an excluded directory is the last line that excludes it,
/// though an earlier line excludes it too. With `/**`, `!/a*`, `!*/d/y` and
/// `/a/*`, `/a/*` is the last line to exclude `a/d`, so `!*/d/y`, authored
/// before it, re-includes nothing below `a/d` and a walk does not enter it, as
/// Git prunes there. Only `/**` excludes `ab/d`, so `!*/d/y` re-includes
/// `ab/d/y`, which Git leaves out by pruning at `ab/d`. A view and an ignore
/// file answer alike, folding a whole path and stepping down a walk, in every
/// layout.
///
/// Where several exclusions follow the floor, the last of them floors the step
/// below: `/a/d/` floors `a/d` past `!*/d/y*`, which follows `/a/*`. And a
/// later rule excluding a directory on the way stops a deep re-inclusion that
/// an earlier one would not.
#[test]
fn the_floor_is_the_last_line_that_excludes_a_directory() {
    let rules = ["/**", "!/a*", "!*/d/y", "/a/*"];
    assert_verdicts(&rules, &["a/d/y", "a/x"], &["ab/d/y"]);
    assert_verdicts(
        &["/**", "!/a*", "/a/*", "!*/d/y*", "/a/d/"],
        &["a/d/y"],
        &["ab/d/y"],
    );
    assert_verdicts(&["/*", "!/e/s/r/p/i", "/e/*/"], &["e/s/r/p/i"], &[]);
    assert_verdicts(&["/*", "/e/*/", "!/e/s/r/p/i"], &[], &["e/s/r/p/i"]);
    for mode in [FilterMode::View, FilterMode::Ignore] {
        for (layout, instance) in layouts(|filter| add_rules(filter, &rules)) {
            let mut filter = Filter::default();
            if mode == FilterMode::View {
                filter.view = instance;
            } else {
                filter.ignore = instance;
            }
            for (top, kept) in [("a", false), ("ab", true)] {
                let file = format!("{top}/d/y");
                assert_eq!(
                    !filter.excludes(&path(&file), false, mode),
                    kept,
                    "{mode:?} {layout} folds {file}"
                );
                let (top_states, _) =
                    filter.child_exclusion_states(FilterStates::ROOT, &path(top), true, mode);
                assert!(!top_states.excluded(mode), "{mode:?} {layout} steps {top}");
                let directory = path(&format!("{top}/d"));
                let (states, _) = filter.child_exclusion_states(top_states, &directory, true, mode);
                assert!(states.excluded(mode), "{mode:?} {layout} steps {top}/d");
                assert_eq!(
                    filter.should_descend(states, &directory, mode),
                    kept,
                    "{mode:?} {layout} descends into {top}/d"
                );
                let (states, _) = filter.child_exclusion_states(states, &path(&file), false, mode);
                assert_eq!(
                    !states.excluded(mode),
                    kept,
                    "{mode:?} {layout} steps {file}"
                );
            }
        }
    }
}

/// Re-inclusions added out of the order their text sorts in each reach their
/// own directory, so a fold descends into it, and no other, at a node narrow
/// enough to scan and at one wide enough to search.
#[test]
fn reinclusions_added_out_of_order_each_reach_their_directory() {
    for width in [4, SCANNED_CHILDREN + 4] {
        let names: Vec<String> = (0..width)
            .map(|index| format!("d{:02}", index * 7 % width))
            .collect();
        let rules: Vec<String> = std::iter::once("**".to_owned())
            .chain(names.iter().map(|name| format!("!/{name}/f")))
            .collect();
        let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
        let included: Vec<String> = names.iter().map(|name| format!("{name}/f")).collect();
        let included: Vec<&str> = included.iter().map(String::as_str).collect();
        assert_verdicts(&rules, &["zz/f", "d00/g"], &included);
    }
}

/// A line applies to every path it matches whatever its first component holds,
/// and a line whose leading components are text applies to no path that starts
/// otherwise.
#[test]
fn a_line_applies_whatever_its_leading_components_hold() {
    for (rule, excluded, included) in [
        ("/a/x", &["a/x", "A/X"][..], &["ab/x", "b/a/x", "a"][..]),
        (
            "/Top/Sub/*.TMP",
            &["top/sub/x.tmp"][..],
            &["top/x.tmp", "top/subx/x.tmp"][..],
        ),
        ("/a*/x", &["a/x", "ab/x"][..], &["b/x"][..]),
        ("/a?/x", &["ab/x"][..], &["a/x"][..]),
        ("/a,b/*.c", &["a,b/x.c"][..], &["a/x.c"][..]),
        ("/a}/x*", &["a}/xy"][..], &["a/xy"][..]),
        ("/[ab]/x", &["b/x"][..], &["c/x"][..]),
        ("/{a,b}/x*", &["b/x", "a/xy"][..], &["c/x"][..]),
        ("/{a,b}/x", &["{a,b}/x"][..], &["b/x"][..]),
        ("/a\\*/x", &["a*/x"][..], &["ab/x"][..]),
        ("/x[a/b]y", &["xay"][..], &["x/y"][..]),
        ("**/a/b", &["a/b", "x/a/b"][..], &["a/x/b"][..]),
        ("*/saved", &["game/saved"][..], &["saved"][..]),
        ("/a/*/c", &["a/b/c"][..], &["b/b/c"][..]),
    ] {
        assert_verdicts(&[rule], excluded, included);
    }
}

/// A line whose literal prefix is deeper than the index lists it under still
/// applies to its own paths alone.
#[test]
fn a_line_with_a_deep_literal_prefix_applies_to_its_own_paths() {
    assert_verdicts(
        &["/a/b/c/d/e/f/g/h/i", "/a/b/c/d/e/f/g/h/*.tmp"],
        &["a/b/c/d/e/f/g/h/i", "a/b/c/d/e/f/g/h/x.tmp"],
        &[
            "a/b/c/d/e/f/g/h/j",
            "a/b/c/d/e/f/g/x/i",
            "a/b/c/d/e/f/g/x.tmp",
            "a/b/c/d/e/f/g/h/x/y.tmp",
        ],
    );
}

/// A path through every level the index lists lines at, the deepest one
/// included, gets the verdict of the line authored last, whether it is listed
/// at the root or at the deepest level.
#[test]
fn a_path_through_every_listed_level_visits_them_in_authored_order() {
    let levels = [
        "a",
        "a/b",
        "a/b/c",
        "a/b/c/d",
        "a/b/c/d/e",
        "a/b/c/d/e/f",
        "a/b/c/d/e/f/g",
        "a/b/c/d/e/f/g/h",
    ];
    let deep = "a/b/c/d/e/f/g/h/k.x";
    for root_last in [false, true] {
        let mut rules: Vec<String> = levels.iter().map(|level| format!("/{level}/*.y")).collect();
        let pair = ["*.x".to_owned(), "!/a/b/c/d/e/f/g/h/*.x".to_owned()];
        if root_last {
            rules.extend(pair.into_iter().rev());
        } else {
            rules.extend(pair);
        }
        let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
        let (excluded, included): (&[&str], &[&str]) = if root_last {
            (&[deep, "a/b/k.y", "a/b/c/d/e/f/g/h/k.y"], &[])
        } else {
            (&["a/b/k.y", "a/b/c/d/e/f/g/h/k.y", "a/k.x"], &[deep])
        };
        assert_verdicts(&rules, excluded, included);
    }
}

/// A view of the shape a Perforce stream client view produces: everything
/// excluded, prefixes re-included, and under each an extension excluded except
/// in directories named like it.
#[test]
fn a_view_of_reincluded_prefixes_with_excluded_extensions() {
    let mut rules = vec!["/**".to_owned()];
    for prefix in ["/top0", "/top1/group0"] {
        rules.push(format!("!{prefix}/**"));
        for extension in ["ext0", "ext1"] {
            let glob = format!("{prefix}/**/*.{extension}");
            rules.extend([glob.clone(), format!("!{glob}/*"), format!("!{glob}/*/**")]);
        }
    }
    let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
    assert_verdicts(
        &rules,
        &[
            "top0/m/a.ext0",
            "top0/a.ext1",
            "top1/x",
            "top1/group0/m/n/a.ext1",
            "top1/group1/a.src",
            "top2/a.src",
        ],
        &[
            "top0/m/a.src",
            "top0/m/a.ext0/b",
            "top0/m/a.ext0/b/c.ext2",
            "top1/group0/m/a.src",
            "top1/group0/a.ext1/b",
        ],
    );
}

/// Every named mode other than the keep bits, [`FilterMode::KeepTracked`] and
/// [`FilterMode::KeepStagedInView`], keeps its bits through [`FilterMode::at`], so no mode can
/// share a keep bit.
#[test]
fn a_mode_keeps_every_bit_but_the_keep_bits_through_at() {
    use bitflags::Flags;

    let keeps = FilterMode::KeepTracked | FilterMode::KeepStagedInView;
    for flag in FilterMode::FLAGS {
        let mode = *flag.value();
        if keeps.contains(mode) {
            continue;
        }
        assert_eq!(mode.at(false), mode, "{}", flag.name());
        assert_eq!((mode | keeps).at(false), mode, "{}", flag.name());
    }
}

/// A tracked node passes the ignore slot, which still folds it, so an untracked child inherits the
/// exclusion. A whole-path query, a descent and a question about any kind keep a tracked path's
/// ancestors too, since every one of them is tracked.
#[test]
fn a_tracked_node_passes_the_ignore_slot_and_its_untracked_children_do_not() {
    let mut filter = Filter::default();
    filter
        .ignore
        .add_exclusion("bin/")
        .expect("Filter exclusion");
    let bin = path("bin");
    let child = path("bin/a.txt");

    let (states, excluded) =
        filter.child_excludes_tree(FilterStates::ROOT, &bin, true, FilterMode::TRACKED.at(true));
    assert!(!excluded, "a tracked directory passes the ignore slot");
    assert!(
        filter
            .child_excludes_tree(
                FilterStates::ROOT,
                &bin,
                true,
                FilterMode::TRACKED.at(false)
            )
            .1,
        "an untracked directory does not"
    );
    assert!(
        filter
            .child_excludes_tree(states, &child, false, FilterMode::TRACKED.at(false))
            .1,
        "an untracked child of the tracked directory inherits the exclusion"
    );
    assert!(
        !filter
            .child_excludes_tree(states, &child, false, FilterMode::TRACKED.at(true))
            .1,
        "a tracked child passes it"
    );
    assert!(!filter.excludes_tree(&child, false, FilterMode::TRACKED));
    assert!(filter.excludes_tree(&child, false, FilterMode::TRACKED.at(false)));
    assert!(filter.should_descend(states, &bin, FilterMode::TRACKED));
    assert!(!filter.should_descend(states, &bin, FilterMode::TRACKED.at(false)));
    assert!(!filter.excludes_any_kind(states, &child, FilterMode::TRACKED));
    assert!(filter.excludes_any_kind(states, &child, FilterMode::TRACKED.at(false)));
}

/// The view slot keeps a node that holds a staged change in a comparison of trees and nowhere
/// else, and steps its children from the node's verdict, so a child holding nothing staged is
/// excluded below it, a tracked one marked dirty included.
#[test]
fn a_staged_node_passes_the_view_slot_only_in_a_comparison() {
    let mut filter = Filter::default();
    filter.view.add_exclusion("/*").expect("Filter exclusion");
    let engine = path("Engine");
    let child = path("Engine/a.txt");
    let staged = FilterMode::CHANGES.at(true).at_staged(true);

    let (states, excluded) = filter.child_excludes_tree(FilterStates::ROOT, &engine, true, staged);
    assert!(
        !excluded,
        "a staged directory passes the view in a comparison"
    );
    for mode in [
        FilterMode::CHANGES.at(false),
        FilterMode::CHANGES.at(true).at_staged(false),
        FilterMode::TRACKED.at(true),
    ] {
        assert!(
            filter
                .child_excludes_tree(FilterStates::ROOT, &engine, true, mode)
                .1,
            "{mode:?} keeps the directory"
        );
        assert!(
            filter.child_excludes_tree(states, &child, false, mode).1,
            "{mode:?} keeps the child of the staged directory"
        );
    }
    assert!(
        !filter.child_excludes_tree(states, &child, false, staged).1,
        "a staged child passes it"
    );
    assert!(!filter.excludes_tree(&child, false, FilterMode::CHANGES));
    assert!(filter.excludes_tree(&child, false, FilterMode::TRACKED));
}

/// The states a whole-path query folds for a directory are the ones a walk stepping down from
/// the root reaches there, whichever directories were asked about before: deepest first, where
/// nothing above is known yet, and shallowest first, where each is folded on from the one above.
#[test]
fn the_states_folded_for_a_directory_are_those_a_walk_from_the_root_reaches() {
    let ignore = ["*.tmp", "/a/*/c/", "!/a/b/c/keep/", "build/"];
    let view = ["/a/b/c/d/", "!/a/b/c/d/e/", "/x/*"];
    let directories = [
        "a",
        "a/b",
        "a/b/c",
        "a/b/c/d",
        "a/b/c/d/e",
        "a/b/c/keep",
        "a/other/c",
        "x",
        "x/build",
    ];
    let stepped = |filter: &Filter, directory: &str| {
        let mut states = FilterStates::ROOT;
        let mut at = String::new();
        for name in directory.split('/') {
            if !at.is_empty() {
                at.push('/');
            }
            at.push_str(name);
            (states, _) = filter.child_exclusion_states(states, &path(&at), true, FilterMode::Full);
        }
        states
    };
    let deepest_first: Vec<&str> = directories.iter().rev().copied().collect();
    for order in [&directories[..], &deepest_first[..]] {
        // A filter of its own for each order, so nothing is known before the first question.
        let filter = crate::helper::test_filter(&ignore, &view);
        for directory in order {
            assert_eq!(
                filter.exclusion_states(&path(directory)),
                stepped(&filter, directory),
                "{directory} asked in the order {order:?}"
            );
            // What a rule anchored at a depth says of a child, against a filter asked nothing
            // before.
            for name in ["c", "d", "e", "keep", "f.tmp"] {
                let child = path(&format!("{directory}/{name}"));
                let unasked = crate::helper::test_filter(&ignore, &view);
                for mode in [FilterMode::Full, FilterMode::View] {
                    assert_eq!(
                        filter.excludes_tree(&child, true, mode),
                        unasked.excludes_tree(&child, true, mode),
                        "{child} asked in the order {order:?}"
                    );
                }
            }
        }
    }
}

/// The state `filter` steps a walk to at the directory `directory`, one component at a time from
/// the root.
fn walked_directory_state(filter: &FilterInstance, directory: &str) -> FilterState {
    let mut walked = String::new();
    let mut state = FilterState::ROOT;
    for component in directory.split('/') {
        if !walked.is_empty() {
            walked.push('/');
        }
        walked.push_str(component);
        state = filter.child_exclusion_state(state, &path(&walked), true);
    }
    state
}

/// The view creates for itself each empty directory it keeps and none it excludes, and a directory
/// holding entries only where it keeps it and names it: `/a` and `/a/` exclude `a` with everything
/// in it, `/a/*` and `/a/**` exclude what `a` holds and keep `a`. A re-inclusion of `a` itself, `!/a`
/// or `!/a/`, keeps `a` and everything in it, past `**` too, and names `a`; `!/a/*` and `!/a/**`
/// keep what `a` holds and leave `a` excluded, and `!/a/*` reaches deeper only where no earlier
/// line matches the deeper path itself. A later exclusion takes a directory out again. A walk and a
/// whole-path query agree, and so does a step that reads the lines through the index.
#[test]
fn the_view_creates_each_empty_directory_it_keeps_and_none_it_excludes() {
    // The cases below whose directory, holding entries, the view creates for itself, as it names it.
    let named: &[(&[&str], &str)] = &[
        (&["/*", "!/a"], "a"),
        (&["/*", "!/a/"], "a"),
        (&["**", "!/a"], "a"),
        (&["**", "!/a/"], "a"),
        (
            &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            "foo/bar",
        ),
        (&["/foo/", "!/foo/bar/", "/foo/bar/*"], "foo/bar"),
        (&["/*", "!*/Saved/Config/"], "engine/saved/config"),
    ];
    // Rules, directory, created.
    let cases: &[(&[&str], &str, bool)] = &[
        (&["/a"], "a", false),
        (&["/a"], "a/b", false),
        (&["/a/"], "a", false),
        (&["/a/"], "a/b", false),
        (&["/a/*"], "a", true),
        (&["/a/*"], "a/b", false),
        (&["/a/*"], "a/b/c", false),
        (&["/a/**"], "a", true),
        (&["/a/**"], "a/b", false),
        (&["/a/**"], "a/b/c", false),
        (&["/*", "!/a"], "a", true),
        (&["/*", "!/a"], "a/b", true),
        (&["/*", "!/a/"], "a", true),
        (&["/*", "!/a/"], "a/b/c", true),
        (&["/*", "!/a/"], "b", false),
        (&["/*", "!/a/*"], "a", false),
        (&["/*", "!/a/*"], "a/b", true),
        (&["/*", "!/a/*"], "a/b/c", true),
        (&["/*", "!/a/**"], "a", false),
        (&["/*", "!/a/**"], "a/b", true),
        (&["/*", "!/a/**"], "a/b/c", true),
        (&["**", "!/a"], "a", true),
        (&["**", "!/a"], "a/b/c", true),
        (&["**", "!/a/"], "a", true),
        (&["**", "!/a/"], "a/b/c", true),
        (&["**", "!/a/*"], "a", false),
        (&["**", "!/a/*"], "a/b", true),
        (&["**", "!/a/*"], "a/b/c", false),
        (&["**", "!/a/**"], "a", false),
        (&["**", "!/a/**"], "a/b", true),
        (&["**", "!/a/**"], "a/b/c", true),
        (&["/a/*", "!/a/b/*"], "a/b", false),
        (&["/a/*", "!/a/b/*"], "a/b/c", true),
        (&["/a/*", "!/a/b/*"], "a/b/c/d", true),
        (&["/a/**", "!/a/b/*"], "a/b", false),
        (&["/a/**", "!/a/b/*"], "a/b/c", true),
        (&["/a/**", "!/a/b/*"], "a/b/c/d", false),
        (
            &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            "foo",
            false,
        ),
        (
            &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            "foo/bar",
            true,
        ),
        (
            &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            "foo/bar/something",
            true,
        ),
        (
            &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            "foo/bar/something/specific",
            false,
        ),
        (
            &["/foo/", "!/foo/bar/", "/foo/bar/something/specific/"],
            "foo/bar/something/specific/deep",
            false,
        ),
        (&["/foo/", "!/foo/bar/", "/foo/bar/*"], "foo/bar", true),
        (&["/foo/", "!/foo/bar/", "/foo/bar/*"], "foo/bar/x", false),
        (&["/foo/", "!/foo/bar/", "/foo/bar/**"], "foo/bar/x", false),
        (&["*.bat", "*.uasset"], "a", true),
        (&["*.bat", "*.uasset"], "a/b", true),
        (&["/*", "!*/Saved/Config/"], "engine", false),
        (&["/*", "!*/Saved/Config/"], "engine/saved", false),
        (&["/*", "!*/Saved/Config/"], "engine/saved/config", true),
        (&["/*", "!*/Saved/Config/"], "engine/saved/config/sub", true),
        (&["!/a/b/", "**", "!/a/"], "a/b", true),
        (&["!/a/", "/a/"], "a", false),
    ];
    for (rules, directory, created) in cases {
        let holding = named.contains(&(*rules, *directory));
        for (layout, filter) in layouts(|filter| add_rules(filter, rules)) {
            let walked = walked_directory_state(&filter, directory);
            let states = FilterStates {
                ignore: FilterState::ROOT,
                view: walked,
            };
            let view = from_instances(FilterInstance::default(), filter.clone()).expect("filter");
            let directory_path = path(directory);
            assert_eq!(
                (
                    view.creates_directory(states, &directory_path, true),
                    view.creates_directory(states, &directory_path, false)
                ),
                (*created, holding),
                "{rules:?} {layout} creates {directory} empty and holding entries: {walked:?}"
            );
            assert_eq!(
                filter.exclusion_state(&path(directory), true),
                walked,
                "{rules:?} {layout}: a whole-path query of {directory} agrees with the walk"
            );
        }
    }
}

/// The directory rule reads the view slot alone: an empty directory the ignore file excludes and
/// the view keeps is created, and one the view excludes is not, whatever the ignore file says.
#[test]
fn the_view_creates_a_directory_whatever_the_ignore_file_says() {
    let mut ignore = FilterInstance::default();
    add_rules(&mut ignore, &["/a/"]);
    let mut view = FilterInstance::default();
    add_rules(&mut view, &["/b/"]);
    let filter = from_instances(ignore, view).expect("the filter");
    for (directory, created) in [("a", true), ("b", false), ("c", true)] {
        let directory = path(directory);
        assert_eq!(
            filter.creates_directory(filter.exclusion_states(&directory), &directory, true),
            created,
            "{directory}"
        );
    }
    let unfiltered = Filter::default();
    assert_eq!(
        (
            unfiltered.creates_directory(FilterStates::ROOT, &path("a"), true),
            unfiltered.creates_directory(FilterStates::ROOT, &path("a"), false)
        ),
        (true, false),
        "with no view, every empty directory is created for itself, and no other"
    );
}

/// A rule names a directory where it is a re-inclusion that targets directories and matches the
/// directory, and no later exclusion matches the directory: a rule ending in `/`, literal or a
/// glob, a path rule of literal components, or a name rule ending in `/`. A rule that matches files
/// as well names none, and neither does the subtree companion of a path rule, a path inclusion's
/// own companion included. Below an excluded parent, a rule before the line that decided the parent,
/// or a name rule, names nothing, as a walk doesn't read it there. Asked in every layout, so a
/// filter read through the index agrees.
#[test]
fn the_view_names_a_directory_only_by_a_rule_that_targets_directories() {
    // Rules, directory, named.
    let cases: &[(&[&str], &str, bool)] = &[
        (
            &["/*", "!/Engine/Content/", "/Engine/Content/*"],
            "engine/content",
            true,
        ),
        (
            &["/*", "!/Engine/Content/", "/Engine/Content/*"],
            "engine",
            false,
        ),
        (
            &["/*", "!/Engine/Content", "/Engine/Content/*"],
            "engine/content",
            true,
        ),
        (
            &["/*", "!/Engine/Content", "/Engine/Content/*"],
            "engine/content/a",
            false,
        ),
        (&["!/Engine/Content/"], "Engine/Content", true),
        (&["/Plugins/**/*.uasset"], "plugins/p/content", false),
        (&["/Plugins/**/*.uasset"], "plugins", false),
        (&["**", "!/Plugins/**"], "plugins/p", false),
        (&["**", "!/Plugins/*"], "plugins/p", false),
        (&["**", "!/Plugins/*/"], "plugins/p", true),
        (&["**", "!/Plugins/*/"], "plugins/p/content", false),
        (&["**", "!/Plugins/**/"], "plugins/p/content", true),
        (&["**", "!/Plugins/**/*.uasset"], "plugins/p", false),
        (&["!Content/"], "plugins/p/content", true),
        (&["!Content"], "plugins/p/content", false),
        (&["!*.uasset"], "plugins/p/content", false),
        (&["!/a/", "/a/"], "a", false),
        (&["!/a/", "**", "!/*"], "a", false),
        (&["!/a/", "/a/*"], "a", true),
        (&["!/a/b/", "**", "!/a/"], "a/b", false),
        (&["!/a/b/", "/a/", "!/a/*", "/a/b/*"], "a/b", false),
        (&["/a/", "!/a/*", "!/a/b/"], "a/b", true),
        (&["/*", "!Content/", "!/Engine/**"], "engine/content", false),
        (&["/a/"], "a", false),
        (&[], "a", false),
    ];
    for (rules, directory, named) in cases {
        for (layout, filter) in layouts(|filter| add_rules(filter, rules)) {
            assert_eq!(
                filter.names_directory(&path(directory)),
                *named,
                "{rules:?} {layout} names {directory}"
            );
        }
    }
    let mut scoped = FilterInstance::default();
    scoped.add_exclusion("**").expect("exclude");
    scoped.add_path_inclusion(&path("a/b"));
    assert!(
        scoped.names_directory(&path("a/b")),
        "a path inclusion names its path"
    );
    assert!(
        !scoped.names_directory(&path("a/b/c")),
        "a path inclusion's companion names nothing below it"
    );
}

/// A directory the view keeps only because no rule excludes it, all of whose files a pattern
/// excludes, isn't created, where a directory the view names is, whether it is empty or every file
/// in it is excluded; and a directory the view excludes isn't created for itself, named or not.
#[test]
fn the_view_creates_a_directory_it_names_and_no_directory_it_keeps_implicitly() {
    let view = |rules: &[&str]| {
        let mut view = FilterInstance::default();
        add_rules(&mut view, rules);
        from_instances(FilterInstance::default(), view).expect("filter")
    };
    // Rules, directory, created holding entries.
    let cases: &[(&[&str], &str, bool)] = &[
        (&["/Plugins/**/*.uasset"], "plugins/p/content", false),
        (
            &["/*", "!/Engine/Content/", "/Engine/Content/*"],
            "engine/content",
            true,
        ),
        (
            &["/*", "!/Engine/Content/", "/Engine/Content/*"],
            "engine",
            false,
        ),
        (&["!/Engine/Content/", "/Engine/"], "engine/content", false),
        (
            &["/*", "!/Engine/**", "/Engine/Secret/"],
            "engine/secret/nested",
            false,
        ),
    ];
    for (rules, directory, created) in cases {
        let filter = view(rules);
        let directory = path(directory);
        let states = filter.exclusion_states(&directory);
        assert_eq!(
            filter.creates_directory(states, &directory, false),
            *created,
            "{rules:?} creates {directory} holding entries"
        );
    }
}

/// A name rule of `*` and literal text, decided as the ending of the name, matches what the glob
/// matches: the text alone, a longer name ending in it, the name at any depth, and no name that
/// holds it elsewhere; a rule with more syntax after the `*` is still evaluated as a glob.
#[test]
fn a_name_rule_ending_in_literal_text_matches_as_its_glob_does() {
    // Rule, path, excluded.
    let cases: &[(&str, &str, bool)] = &[
        ("*.ini", "a.ini", true),
        ("*.ini", ".ini", true),
        ("*.INI", "a/b/c.ini", true),
        ("*.ini", "ini", false),
        ("*.ini", "a.ini.bak", false),
        ("*", "a", true),
        ("*.i?i", "a.ixi", true),
        ("*.i?i", "a.ini.x", false),
        ("*[.]ini", "a.ini", true),
        ("*.{ini,txt}", "a.txt", true),
        ("*.{ini,txt}", "a.{ini,txt}", false),
    ];
    for (rule, file, excluded) in cases {
        let mut filter = FilterInstance::default();
        add_rules(&mut filter, &[rule]);
        assert_eq!(
            filter.exclusion_state(&path(file), false).excluded(),
            *excluded,
            "{rule} on {file}"
        );
    }
}

/// The view hides everything below a directory only where a line that applies below it excludes
/// every name and no later rule can re-include anything there, and every child and grandchild a
/// walk meets below such a directory is excluded with its subtree.
#[test]
fn the_view_hides_everything_below_a_directory_only_where_it_is_certain() {
    // Rules, directory, hidden below.
    let cases: &[(&[&str], &str, bool)] = &[
        (&["**", "!/a/b/", "/a/b/*"], "a/b", true),
        (&["**", "!/a/b/", "/a/b/**"], "a/b", true),
        (&["!/a/b/", "/a/**"], "a/b", true),
        (&["!/a/b/k.txt", "/a/b/*"], "a/b", true),
        (&["**", "!/a/b/k.txt", "/a/b/*"], "a/b", true),
        (&["**", "!/a/b/k.txt", "/a/b/*", "!*.bat"], "a/b", true),
        (&["**"], "a", true),
        (&["!/a/", "*"], "a", true),
        (&["**", "!/a/"], "a", false),
        (&["**", "!/a/b/", "/a/b/*"], "a", false),
        (&["**", "!/a/b/", "/a/b/*", "!/a/b/k.txt"], "a/b", false),
        (&["**", "!/a/b/", "/a/b/*", "!*.bat"], "a/b", false),
        (&["**", "!/a/b/", "/a/b/x*"], "a/b", false),
        (&["**", "!/a/b/", "/a/b/*/"], "a/b", false),
        (&["**", "!/a/b/", "/a/*/*"], "a/b", false),
        (&["*.bat"], "a", false),
    ];
    for (rules, directory, hidden) in cases {
        for (layout, instance) in layouts(|filter| add_rules(filter, rules)) {
            let mut filter = Filter::default();
            filter.view = instance;
            let at = path(directory);
            let states = filter.exclusion_states(&at);
            assert_eq!(
                filter.view_hides_below(states, &at),
                *hidden,
                "{rules:?} {layout} hides below {directory}"
            );
            if !*hidden {
                continue;
            }
            for name in ["x", "k.txt", "y.bat", "s000"] {
                for is_directory in [false, true] {
                    let child = path(&format!("{directory}/{name}"));
                    let (child_states, excluded) =
                        filter.child_excludes_tree(states, &child, is_directory, FilterMode::View);
                    assert!(excluded, "{rules:?} {layout} keeps {child}");
                    let below = path(&format!("{directory}/{name}/k.txt"));
                    assert!(
                        filter
                            .child_excludes_tree(child_states, &below, false, FilterMode::View)
                            .1,
                        "{rules:?} {layout} keeps {below}"
                    );
                }
            }
        }
    }
}

/// Components a generated glob for the line index draws from after its literal prefix: globstars,
/// wildcards, bracket expressions, one that may hold a separator, brace groups, escapes, and text.
const INDEXED_COMPONENTS: &[&str] = &[
    "**", "*", "a*", "?", "[ab]", "[a/b]", "{a,b}", "{a,b/c}", "a\\*", "\\[x]", "a", "b", "c", "x",
    "content", "ab", "a**", "**b",
];

/// A generated rule for the line index: up to two literal components, then up to three drawn
/// from [`INDEXED_COMPONENTS`], an exclusion or a re-inclusion, a name rule or a directory-only
/// rule now and then.
fn indexed_rule(rng: &mut crate::xorshift::XorShift) -> String {
    let mut components = Vec::new();
    for _ in 0..rng.next_u64() % 3 {
        components.push(["a", "b", "c"][rng.next_u64() as usize % 3]);
    }
    for _ in 0..1 + rng.next_u64() % 3 {
        components.push(INDEXED_COMPONENTS[rng.next_u64() as usize % INDEXED_COMPONENTS.len()]);
    }
    let mut rule = components.join("/");
    match rng.next_u64() % 8 {
        0 => {}
        1 => rule.push('/'),
        _ => rule.insert(0, '/'),
    }
    // A re-inclusion starting with a globstar is refused.
    if components[0] != "**" && rng.next_u64().is_multiple_of(2) {
        rule.insert(0, '!');
    }
    rule
}

/// A generated path: one to six components drawn from the names the generated rules use.
fn indexed_path(rng: &mut crate::xorshift::XorShift) -> String {
    let names = ["a", "b", "c", "x", "ab", "content", "a*", "[x]", "b,c"];
    (0..1 + rng.next_u64() % 6)
        .map(|_| names[rng.next_u64() as usize % names.len()])
        .collect::<Vec<_>>()
        .join("/")
}

/// Over generated rules, path re-inclusions and paths, the line index visits every line whose glob
/// matches a path, as the matcher decides it, whatever it lists the line under: a line it leaves
/// out for a path never matches the path.
#[test]
fn the_line_index_visits_every_line_matching_a_path() {
    let mut rng = crate::xorshift::XorShift(0x51ed_270b_27d4_1a3f);
    for case in 0..200 {
        let rules: Vec<String> = (0..40).map(|_| indexed_rule(&mut rng)).collect();
        let mut filter = FilterInstance::default();
        for _ in 0..INDEXED_LINES {
            filter.add_exclusion("/padding").expect("exclude");
        }
        let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
        add_rules(&mut filter, &rules);
        for _ in 0..4 {
            filter.add_path_inclusion(&path(&indexed_path(&mut rng)));
        }
        for _ in 0..50 {
            let lowercase = indexed_path(&mut rng);
            let visited = filter.visited_lines(&lowercase);
            assert!(
                visited.windows(2).all(|pair| pair[0] < pair[1]),
                "case {case}: {lowercase}"
            );
            for number in 0..filter.len() {
                if visited.binary_search(&number).is_err() {
                    assert!(
                        !filter.line_hits(number, &lowercase),
                        "case {case}: line {number} of {rules:?} matches {lowercase} and is not visited"
                    );
                }
            }
        }
    }
}

/// Over generated rules, path re-inclusions and paths, a filter read through its line index answers
/// every path as the same rules scanned line by line do: excluded alike, settled alike and named alike, as a
/// file and as a directory, with the index built as the lines arrive and built at once.
#[test]
fn the_line_index_answers_as_a_scan_does() {
    let mut rng = crate::xorshift::XorShift(0x2b99_2ddf_a232_49d6);
    for case in 0..300 {
        let rules: Vec<String> = (0..1 + rng.next_u64() % 24)
            .map(|_| indexed_rule(&mut rng))
            .collect();
        let rules: Vec<&str> = rules.iter().map(String::as_str).collect();
        let inclusions: Vec<RelativePath> = (0..rng.next_u64() % 3)
            .map(|_| path(&indexed_path(&mut rng)))
            .collect();
        let [(_, alone), indexed @ ..] = layouts(|filter| {
            add_rules(filter, &rules);
            for inclusion in &inclusions {
                filter.add_path_inclusion(inclusion);
            }
        });
        for _ in 0..40 {
            let entry = path(&indexed_path(&mut rng));
            for is_directory in [false, true] {
                let verdicts = |filter: &FilterInstance| {
                    let state = filter.exclusion_state(&entry, is_directory);
                    (
                        state.excluded(),
                        is_directory && !filter.should_descend(state, &entry),
                        is_directory && filter.names_directory(&entry),
                    )
                };
                for (layout, filter) in &indexed {
                    assert_eq!(
                        verdicts(filter),
                        verdicts(&alone),
                        "case {case}: {rules:?} {layout} at {entry}, a directory: {is_directory}"
                    );
                }
            }
        }
    }
}

/// A line whose literal prefix ends at a globstar is visited for a path holding the component of
/// text after it, and only for such a path; one holding a brace group, an escape or a bracket
/// expression that may hold a separator is visited for every path below its prefix.
#[test]
fn the_line_index_lists_a_line_under_the_text_after_its_globstar() {
    let mut filter = FilterInstance::default();
    for _ in 0..INDEXED_LINES {
        filter.add_exclusion("/padding").expect("exclude");
    }
    let first = filter.len();
    for rule in [
        "!/g/**/plugin/content",
        "**/platforms/xsx/*",
        "/g/**/{a,b}/content",
        "/g/**/a\\*/content",
        "/g/**/x[a/b]y/content",
    ] {
        add_rules(&mut filter, &[rule]);
    }
    let visited = |path: &str| {
        filter
            .visited_lines(path)
            .into_iter()
            .filter(|number| *number >= first)
            .collect::<Vec<_>>()
    };
    let (plugin, companion, platforms, braced, escaped, bracketed) =
        (first, first + 1, first + 2, first + 3, first + 4, first + 5);
    assert_eq!(visited("g/a/b"), [braced, escaped, bracketed]);
    assert_eq!(
        visited("g/x/plugin/content"),
        [plugin, companion, braced, escaped, bracketed]
    );
    assert_eq!(visited("x/platforms"), [platforms]);
    assert_eq!(visited("x/y"), Vec::<usize>::new());
}
