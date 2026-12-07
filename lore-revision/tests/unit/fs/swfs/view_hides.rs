// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! What the view a mount serves under hides of the paths an SWFS operation wrote.
use std::sync::Arc;

use lore_revision::filter::FilterMode;
use lore_revision::fs::swfs::filesystem::view_hides_each;
use lore_revision::util::path::RelativePath;

use super::listing_fixture::in_context;
use super::listing_fixture::node;

/// The view asked of many paths at once answers for each what it answers asked of that path
/// alone: the root never hidden, a directory hidden with what is below it, and a path the view
/// re-includes below an excluded directory not hidden.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn the_view_asked_of_many_paths_answers_as_it_does_of_each() {
    in_context(async {
        let rules = ["/hidden/", "!/hidden/kept/", "*.tmp", "/top.txt"];
        let view = Arc::new(crate::helper::test_filter(&[], &rules));
        // A view of its own to ask each path of, which shares nothing it has folded.
        let alone = crate::helper::test_filter(&[], &rules);
        let mut paths = vec![
            (RelativePath::default(), true),
            (node("hidden"), true),
            (node("hidden/kept"), true),
            (node("top.txt"), false),
        ];
        // More than are answered on the calling task.
        for index in 0..70_000 {
            let directory = ["hidden", "hidden/kept", "shown"][index % 3];
            let name = if index % 7 == 0 { "tmp" } else { "txt" };
            paths.push((
                node(&format!("{directory}/d{}/f{index}.{name}", index % 50)),
                false,
            ));
        }
        let expected: Vec<bool> = paths
            .iter()
            .map(|(path, is_directory)| {
                !path.is_empty() && alone.excludes_tree(path, *is_directory, FilterMode::View)
            })
            .collect();

        let hidden = view_hides_each(view, paths)
            .await
            .expect("the view answers");

        assert!(hidden == expected);
        assert!(hidden.contains(&true) && hidden.contains(&false));
        assert!(!hidden[0], "the root is hidden");
    })
    .await;
}
