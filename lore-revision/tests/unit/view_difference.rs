// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! [`ViewDifference`]: where it answers that two views agree below a directory, every path below
//! it gets the same verdicts from both, held against both filters asked one path at a time, and
//! the cases its answer has to stay `false` in. The generated views and trees are shared with the
//! walk's differential test in `state/diff.rs`.

use lore_revision::filter::*;
use lore_revision::util::path::RelativePath;

use crate::xorshift::XorShift;

/// Rules a generated view draws from: exclusions and re-inclusions, name rules, directory-only
/// rules, globstars at the start, middle and end, brace groups, bracket expressions, escapes and
/// path rules that get a subtree companion, over the names [`generated_tree`] uses.
pub(crate) const RULES: &[&str] = &[
    "**",
    "/*",
    "*",
    "/a",
    "/a/",
    "/a/*",
    "/a/**",
    "a/b",
    "/b/c/",
    "/b/**/d",
    "**/c/*",
    "**/d",
    "*.txt",
    "x.txt",
    "d/",
    "/c/*/",
    "/{a,b}/c",
    "/[ab]/d",
    "/a/\\[x\\]",
    "/c/a*",
    "/a/b/c",
    "/d/**/b/*",
    "!/a",
    "!/a/b",
    "!/a/b/",
    "!/b/**",
    "!/a/**/c",
    "!/b/*/x.txt",
    "!*.dat",
    "!x.txt",
    "!c/",
    "!/c/{a,d}",
    "!/c/{a,d}/",
    "!/[cd]/a/",
    "!a/b/c/",
    "!/d/*",
    "!/a/c/d",
    "!/b/c/[xy]*",
    "!/d/b/x.txt",
    "!/c/a\\*",
];

/// Component names a generated tree draws from.
const NAMES: &[&str] = &["a", "b", "c", "d", "enginetest", "[x]", "a*"];

/// File names a generated tree draws from.
const FILES: &[&str] = &["x.txt", "y.dat", "z", "c"];

/// A generated view: `count` rules drawn from [`RULES`].
pub(crate) fn generated_rules(rng: &mut XorShift, count: usize) -> Vec<&'static str> {
    (0..count)
        .map(|_| RULES[rng.next_u64() as usize % RULES.len()])
        .collect()
}

/// The components of the deep chain a deep view and a deep tree are built on, two more than
/// [`MAX_PREFIX_COMPONENTS`] past it, so a rule or a path ends on either side of the cap.
const DEEP_CHAIN: &[&str] = &["p", "q", "r", "s", "t", "u", "v", "w", "x", "y", "z"];

/// Rules a deep view draws from beside [`RULES`]: literal paths along [`DEEP_CHAIN`] of one fewer
/// to two more components than [`MAX_PREFIX_COMPONENTS`], each as an exclusion and as a
/// re-inclusion, and globstars and wildcards below the chain.
static DEEP_RULES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
    let mut rules = Vec::new();
    for length in MAX_PREFIX_COMPONENTS - 1..=MAX_PREFIX_COMPONENTS + 2 {
        let chain = DEEP_CHAIN[..length].join("/");
        rules.push(format!("/{chain}"));
        rules.push(format!("!/{chain}/"));
        rules.push(format!("/{chain}/*"));
        rules.push(format!("!/{chain}/**/content"));
    }
    rules.push("/p/**/content/**".to_string());
    rules.push(format!("!/{}/*/x.txt", DEEP_CHAIN.join("/")));
    rules
});

/// How many sibling re-inclusions a plug-in view holds: enough that with their subtree companions
/// the view passes [`INDEXED_LINES`] on its own lines.
const PLUGINS: usize = INDEXED_LINES / 2 + 20;

/// The plug-in names a generated tree holds: a few of the plug-ins a plug-in view re-includes,
/// and one it does not.
const TREE_PLUGINS: &[&str] = &["plug000", "plug001", "plug007", "plug519", "plugnew"];

/// A plug-in view, the shape a large view gives its plug-ins: their content excluded at any
/// depth below `g`, and each plug-in's content re-included by a rule of its own, which the line
/// index lists under the plug-in's name.
static PLUGIN_RULES: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
    std::iter::once("/g/**/content/**".to_string())
        .chain((0..PLUGINS).map(|plugin| format!("!/g/**/plug{plugin:03}/content")))
        .collect()
});

/// Rules an edit of a plug-in view draws from beside [`RULES`]: re-inclusions of plug-ins the
/// trees hold, one the view does not hold, and exclusions below the plug-ins.
const PLUGIN_EDITS: &[&str] = &[
    "!/g/**/plug000/content",
    "!/g/**/plug007/content",
    "!/g/**/plugnew/content",
    "!/g/a/plug001/content/",
    "/g/**/plug001/content/d/**",
    "/g/**/content/**",
    "/g/a/*",
    "!/g/**/content/*.txt",
];

/// The families a generated pair of views is drawn from.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Family {
    /// Up to eight rules from [`RULES`].
    Plain,
    /// Up to eight rules from [`RULES`] and [`DEEP_RULES`].
    Deep,
    /// A [`PLUGIN_RULES`] view with up to four rules from [`RULES`] among its lines.
    Plugins,
}

/// A generated pair of views, from the family `case` picks, differing by up to four edits
/// ([`edited_rules`]), in either order.
pub(crate) fn generated_pair(
    rng: &mut XorShift,
    case: usize,
) -> (Family, Vec<&'static str>, Vec<&'static str>) {
    let family = match case % 4 {
        0 | 1 => Family::Plain,
        2 => Family::Deep,
        _ => Family::Plugins,
    };
    let deep: Vec<&'static str> = DEEP_RULES.iter().map(String::as_str).collect();
    let plain_and_deep: Vec<&'static str> = RULES.iter().copied().chain(deep).collect();
    let (rules, pool) = match family {
        Family::Plain => {
            let count = 1 + rng.next_u64() as usize % 8;
            (generated_rules(rng, count), RULES.to_vec())
        }
        Family::Deep => {
            let count = 1 + rng.next_u64() as usize % 8;
            let rules = (0..count)
                .map(|_| plain_and_deep[rng.next_u64() as usize % plain_and_deep.len()])
                .collect();
            (rules, plain_and_deep)
        }
        Family::Plugins => {
            let mut rules: Vec<&'static str> = PLUGIN_RULES.iter().map(String::as_str).collect();
            for _ in 0..1 + rng.next_u64() % 4 {
                let at = rng.next_u64() as usize % (rules.len() + 1);
                rules.insert(at, RULES[rng.next_u64() as usize % RULES.len()]);
            }
            (rules, RULES.iter().chain(PLUGIN_EDITS).copied().collect())
        }
    };
    let edited = edited_rules(rng, &rules, &pool);
    if rng.next_u64().is_multiple_of(2) {
        (family, rules, edited)
    } else {
        (family, edited, rules)
    }
}

/// `rules` with one to four lines added, removed, changed or moved, the added and changed ones
/// drawn from `pool`: scattered, each at the start, the middle, the end or anywhere, or as one
/// contiguous run at one place.
pub(crate) fn edited_rules(
    rng: &mut XorShift,
    rules: &[&'static str],
    pool: &[&'static str],
) -> Vec<&'static str> {
    let mut edited = rules.to_vec();
    let edits = 1 + rng.next_u64() as usize % 4;
    let place = |rng: &mut XorShift, len: usize| match rng.next_u64() % 4 {
        0 => 0,
        1 => len / 2,
        2 => len.saturating_sub(1),
        _ => rng.next_u64() as usize % len.max(1),
    };
    let contiguous = rng.next_u64().is_multiple_of(2);
    let run_kind = rng.next_u64() % 4;
    let run_at = place(rng, edited.len());
    for edit in 0..edits {
        let (kind, at) = if contiguous {
            (run_kind, run_at + if run_kind == 2 { edit } else { 0 })
        } else {
            (rng.next_u64() % 4, place(rng, edited.len()))
        };
        let rule = pool[rng.next_u64() as usize % pool.len()];
        match kind {
            1 if at < edited.len() => {
                edited.remove(at);
            }
            2 if at < edited.len() => edited[at] = rule,
            3 if at < edited.len() && edited.len() > 1 => {
                let moved = edited.remove(at);
                let to = rng.next_u64() as usize % (edited.len() + 1);
                edited.insert(to, moved);
            }
            _ => edited.insert(at.min(edited.len()), rule),
        }
    }
    edited
}

/// `rules` after [`INDEXED_LINES`] copies of the exclusion `/padding`, so a view holding them
/// reads its lines through the line index, where `padded`, and `rules` alone otherwise.
pub(crate) fn padded(rules: &[&'static str], padded: bool) -> Vec<&'static str> {
    let padding = if padded { INDEXED_LINES } else { 0 };
    std::iter::repeat_n("/padding", padding)
        .chain(rules.iter().copied())
        .collect()
}

/// A view holding `rules`, a leading `!` re-including.
pub(crate) fn view(rules: &[&str]) -> FilterInstance {
    let mut filter = FilterInstance::default();
    for rule in rules {
        match rule.strip_prefix('!') {
            Some(included) => filter.add_inclusion(included).expect("include"),
            None => filter.add_exclusion(rule).expect("exclude"),
        }
    }
    filter
}

/// A generated tree: its files and its directories, each directory with every ancestor, some of
/// them empty. Most paths are up to four components of [`NAMES`]; some run along [`DEEP_CHAIN`]
/// to either side of [`MAX_PREFIX_COMPONENTS`], and some stand below `g` at one to three levels
/// under a plug-in of [`TREE_PLUGINS`] or another directory, in its `content` or beside it.
pub(crate) fn generated_tree(rng: &mut XorShift) -> (Vec<String>, Vec<String>) {
    let mut directories = std::collections::BTreeSet::new();
    let mut files = std::collections::BTreeSet::new();
    for shape in 0..18 {
        let components: Vec<&str> = match shape {
            0..12 => (0..1 + rng.next_u64() as usize % 4)
                .map(|_| NAMES[rng.next_u64() as usize % NAMES.len()])
                .collect(),
            12..14 => {
                let length = MAX_PREFIX_COMPONENTS - 2 + rng.next_u64() as usize % 6;
                let mut chain = DEEP_CHAIN[..length].to_vec();
                if rng.next_u64().is_multiple_of(2) {
                    chain.push("content");
                }
                chain
            }
            _ => {
                let mut below = vec!["g"];
                for _ in 0..rng.next_u64() % 3 {
                    below.push(["a", "b"][rng.next_u64() as usize % 2]);
                }
                below.push(if rng.next_u64().is_multiple_of(4) {
                    "other"
                } else {
                    TREE_PLUGINS[rng.next_u64() as usize % TREE_PLUGINS.len()]
                });
                if !rng.next_u64().is_multiple_of(4) {
                    below.push("content");
                }
                if rng.next_u64().is_multiple_of(2) {
                    below.push("d");
                }
                below
            }
        };
        let mut path = String::new();
        for name in components {
            if !path.is_empty() {
                path.push('/');
            }
            path.push_str(name);
            directories.insert(path.clone());
        }
        if !rng.next_u64().is_multiple_of(4) {
            files.insert(format!(
                "{path}/{}",
                FILES[rng.next_u64() as usize % FILES.len()]
            ));
        }
    }
    let files = files
        .into_iter()
        .filter(|file| !directories.contains(file))
        .collect();
    (files, directories.into_iter().collect())
}

fn path(text: &str) -> RelativePath {
    RelativePath::new_from_initial_path(text).expect("a path")
}

/// What a walk reads of `filter` at `path`: whether it is excluded, and for a directory whether
/// its subtree is settled, whether it is covered, and whether the view names it.
fn verdicts(
    filter: &FilterInstance,
    path: &RelativePath,
    is_directory: bool,
) -> (bool, bool, bool, bool) {
    let state = filter.exclusion_state(path, is_directory);
    if !is_directory {
        return (state.excluded(), false, false, false);
    }
    let lowercase = path.as_lowercase_str();
    (
        state.excluded(),
        !filter.should_descend(state, path),
        filter.covers_subtree(state, lowercase, lowercase.split('/').count() as u32),
        filter.names_directory(path),
    )
}

/// Whether `difference` answers that the views agree below the directory `directory`, from the
/// verdicts each folds down to it.
fn agree_below(
    difference: &ViewDifference,
    from: &FilterInstance,
    to: &FilterInstance,
    directory: &str,
) -> bool {
    let directory = path(directory);
    difference.agree_below(
        from.exclusion_state(&directory, true),
        to.exclusion_state(&directory, true),
        directory.as_lowercase_str(),
    )
}

/// Asserts that every path below `directory` in the tree gets the same verdicts from `from` and
/// `to`.
fn assert_same_below(
    from: &FilterInstance,
    to: &FilterInstance,
    directory: &str,
    files: &[String],
    directories: &[String],
    context: &str,
) {
    let prefix = format!("{}/", directory.to_lowercase());
    let below = |entry: &&String| entry.to_lowercase().starts_with(&prefix);
    for (entry, is_directory) in files
        .iter()
        .filter(below)
        .map(|file| (file, false))
        .chain(directories.iter().filter(below).map(|entry| (entry, true)))
    {
        let entry_path = path(entry);
        assert_eq!(
            verdicts(from, &entry_path, is_directory),
            verdicts(to, &entry_path, is_directory),
            "{context}: the views agree below {directory} and differ at {entry}"
        );
    }
}

/// Over generated pairs of views that differ by up to four edited lines, of every [`Family`], and
/// generated trees: wherever the difference answers that the views agree below a directory, every
/// path below it is excluded, settled, covered and named alike by both views, asked one path at a
/// time. Some plain pairs read their lines through the line index, both views or one of them, and
/// every plug-in pair does. Each family agrees below some directories.
#[test]
fn views_agreeing_below_a_directory_give_every_path_below_it_the_same_verdicts() {
    let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
    let mut agreed = [0usize; 3];
    for case in 0..3000 {
        let (family, rules, edited) = generated_pair(&mut rng, case);
        let (rules, edited) = match case % 16 {
            1 => (padded(&rules, true), padded(&edited, true)),
            3 => (padded(&rules, true), edited),
            5 => (rules, padded(&edited, true)),
            _ => (rules, edited),
        };
        let (from, to) = (view(&rules), view(&edited));
        let Some(difference) = ViewDifference::between(&from, &to) else {
            continue;
        };
        let (files, directories) = generated_tree(&mut rng);
        for directory in &directories {
            if agree_below(&difference, &from, &to, directory) {
                agreed[family as usize] += 1;
                assert_same_below(
                    &from,
                    &to,
                    directory,
                    &files,
                    &directories,
                    &format!("case {case}: {rules:?} against {edited:?}"),
                );
            }
        }
    }
    assert!(
        agreed.iter().all(|&count| count > 2000),
        "directories agreed per family: {agreed:?}"
    );
}

/// Views holding the same rules agree below every directory whatever the states folded to it,
/// as long as the two sides are folded alike.
#[test]
fn equal_views_agree_below_every_directory() {
    let rules = ["**", "!/a/**/c", "/a/b/", "!*.dat"];
    let (from, to) = (view(&rules), view(&rules));
    let difference = ViewDifference::between(&from, &to).expect("a difference");
    for directory in ["a", "a/b", "a/b/c", "d"] {
        assert!(
            agree_below(&difference, &from, &to, directory),
            "{directory}"
        );
    }
}

/// A line appended to a view agrees below every directory it cannot match below, and not below
/// one it can: `/enginetest/*` reaches below `enginetest` and nowhere else. Below `enginetest`,
/// one view excludes what the other includes.
#[test]
fn an_appended_line_agrees_away_from_the_paths_it_reaches() {
    let new = ["**", "!/a/**/c", "!/a/**/c/**", "!*.dat", "!/enginetest"];
    let old = [&new[..], &["/enginetest/*"]].concat();
    for (from, to) in [(view(&old), view(&new)), (view(&new), view(&old))] {
        let difference = ViewDifference::between(&from, &to).expect("a difference");
        for (directory, agrees) in [
            ("a", true),
            ("a/b/c", true),
            ("d", true),
            ("enginetest", false),
            ("enginetest/x", false),
        ] {
            assert_eq!(
                agree_below(&difference, &from, &to, directory),
                agrees,
                "{directory}"
            );
        }
    }
}

/// A differing line the index follows past a globstar reaches below every directory its prefix
/// leads to, at any depth.
#[test]
fn a_differing_globstar_reaches_below_its_prefix() {
    let (from, to) = (view(&["/*", "!/a/**/b"]), view(&["/*"]));
    let difference = ViewDifference::between(&from, &to).expect("a difference");
    for (directory, agrees) in [("a", false), ("a/x/y", false), ("c", true)] {
        assert_eq!(
            agree_below(&difference, &from, &to, directory),
            agrees,
            "{directory}"
        );
    }
}

/// Excluded alike by lines numbered differently, a directory agrees below only where the lines
/// that decided it are one shared line: a re-inclusion authored before the deciding line lost
/// there and must not win below it, so the line is the floor of everything below.
#[test]
fn excluded_directories_agree_only_when_decided_at_one_shared_line() {
    // The from view's `/z/` shifts the shared lines after it by one, so the exclusion `/a/`
    // decides `a` at line 3 in the from view and 2 in the to view, after the re-inclusion and
    // its companion: the same shared line.
    let from = view(&["/z/", "!/a/b/c", "/a/"]);
    let to = view(&["!/a/b/c", "/a/"]);
    let difference = ViewDifference::between(&from, &to).expect("a difference");
    assert!(agree_below(&difference, &from, &to, "a"));

    // Here the shared `/a` decides `a` in the from view and the differing `/a/` in the to view.
    // Both views exclude everything below it, but the lines are not one shared line, so the
    // answer stays `false`.
    let from = view(&["/a"]);
    let to = view(&["/a/", "/a"]);
    let difference = ViewDifference::between(&from, &to).expect("a difference");
    assert!(
        !agree_below(&difference, &from, &to, "a"),
        "a decided at a differing line agrees"
    );
}

/// A directory one view excludes and the other includes never agrees below, even where no
/// differing line can match below it.
#[test]
fn a_directory_excluded_by_one_view_alone_does_not_agree() {
    let (from, to) = (view(&["/a"]), view(&[]));
    let difference = ViewDifference::between(&from, &to).expect("a difference");
    assert!(!agree_below(&difference, &from, &to, "a"));
}

/// The rule indexes answer for the highest line and the greatest depth of the rules recorded at a
/// node, so a differing rule that cannot itself match below a directory still changes an answer
/// below it, paired with a shared rule's depth. Here `!/a/{...}x*`, more alternatives than the
/// index enumerates, is recorded at `a` for two components; with the shared `!/a/**/k` there,
/// the from view leaves `a/b/c`, which `/a/b/c` decides after `!/a/**/k`, unsettled, where the to
/// view settles it. So no directory below `a` agrees.
#[test]
fn a_differing_rule_recorded_beside_a_deeper_one_does_not_agree() {
    let alternatives = (0..70).map(|n| n.to_string()).collect::<Vec<_>>().join(",");
    let wide = format!("!/a/{{{alternatives}}}x*");
    let shared = ["**", "!/a/**/k", "/a/b/c"];
    let from = view(&[&shared[..], &[wide.as_str()]].concat());
    let to = view(&shared);
    let c = path("a/b/c");
    assert_ne!(
        verdicts(&from, &c, true),
        verdicts(&to, &c, true),
        "the views must settle a/b/c apart for this case to test anything"
    );
    let difference = ViewDifference::between(&from, &to).expect("a difference");
    for directory in ["a", "a/b"] {
        assert!(
            !agree_below(&difference, &from, &to, directory),
            "{directory}"
        );
    }
}

/// A differing name rule matches at any depth, so there is no difference to ask.
#[test]
fn a_differing_name_rule_gives_no_difference() {
    for rule in ["*.txt", "!*.dat", "d/"] {
        assert!(
            ViewDifference::between(&view(&["/a", rule]), &view(&["/a"])).is_none(),
            "{rule}"
        );
    }
}

/// A view holding a line its rule indexes record by the call that added it gives no difference,
/// whichever side holds it and whether or not it differs: the escaped subtree companion of a path
/// re-inclusion holding a `{` or a `*`, and of the same rule authored.
#[test]
fn a_line_indexed_by_its_origin_gives_no_difference() {
    let mut braced = view(&["**"]);
    braced.add_path_inclusion(&path("a{b"));
    let mut escaped = view(&["**"]);
    escaped.add_path_inclusion(&path("a*b"));
    for odd in [
        braced,
        escaped,
        view(&["**", "!/a\\*b"]),
        view(&["**", "!/a{b"]),
    ] {
        let plain = view(&["**"]);
        assert!(ViewDifference::between(&odd, &plain).is_none());
        assert!(ViewDifference::between(&plain, &odd).is_none());
        assert!(ViewDifference::between(&odd, &odd).is_none());
    }
}

/// A path re-inclusion holding no `{` and no escaped character is indexed as the same rule
/// authored is, so a view holding one compares with an authored one line by line.
#[test]
fn a_plain_path_inclusion_compares_with_the_rule_authored() {
    let mut added = view(&["**"]);
    added.add_path_inclusion(&path("a/b"));
    let authored = view(&["**", "!/a/b"]);
    let difference = ViewDifference::between(&added, &authored).expect("a difference");
    for directory in ["a", "a/b", "c"] {
        assert!(
            agree_below(&difference, &added, &authored, directory),
            "{directory}"
        );
    }
}

/// Two filters whose ignore rules differ give no difference, nor one whose ignore rules hold a
/// line indexed by its origin, while equal plain ignore rules leave the views to decide.
#[test]
fn the_ignore_rules_have_to_be_alike() {
    let filter = |ignore: &[&str], rules: &[&str]| {
        let mut filter = Filter::default();
        filter.ignore = view(ignore);
        filter.view = view(rules);
        filter
    };
    let from = filter(&["*.tmp"], &["/a"]);
    assert!(
        from.view_difference(&filter(&["*.tmp"], &["/a", "/b"]))
            .is_some()
    );
    assert!(
        from.view_difference(&filter(&["*.bak"], &["/a", "/b"]))
            .is_none()
    );
    assert!(from.view_difference(&filter(&[], &["/a"])).is_none());
    let odd = filter(&["**", "!/a{b"], &["/a"]);
    assert!(odd.view_difference(&odd.clone()).is_none());
}
