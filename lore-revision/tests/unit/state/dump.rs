// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The State dump's report of each node.

use std::sync::Arc;
use std::sync::Mutex;

use lore_base::runtime::LORE_CONTEXT;
use lore_revision::interface::ExecutionContext;
use lore_revision::interface::LoreEvent;
use lore_revision::interface::LoreGlobalArgs;
use lore_revision::node::Node;
use lore_revision::node::NodeFileMode;
use lore_revision::node::ROOT_NODE;
use lore_revision::relay::EventDispatcher;
use lore_revision::repository::RepositoryContext;
use lore_revision::state::State;
use lore_revision::state::dump::dump;

use crate::state::add;
use crate::state::directory;
use crate::state::file;
use crate::state::link;
use crate::state::with_state;

/// The name and mode of each node a dump of `state` down to `max_depth` reports, in order.
async fn dumped(
    state: Arc<State>,
    repository: &Arc<RepositoryContext>,
    max_depth: usize,
) -> Vec<(String, u16)> {
    let reported = Arc::new(Mutex::new(Vec::new()));
    let recorded = reported.clone();
    let execution = Arc::new(ExecutionContext::new_client(
        LoreGlobalArgs::default(),
        EventDispatcher::new(Some(Box::new(move |event: &LoreEvent| {
            if let LoreEvent::RepositoryStateDumpNode(data) = event {
                recorded
                    .lock()
                    .expect("recording the nodes")
                    .push((data.name.as_str().to_string(), data.mode));
            }
        }))),
    ));
    LORE_CONTEXT
        .scope(execution.clone(), async {
            dump(state, repository.clone(), None, max_depth)
                .await
                .expect("the dump");
            execution.dispatcher.drain().await;
        })
        .await;
    reported.lock().expect("reading the nodes").clone()
}

/// A dumped node's mode holds bits 0 to 12, the caller's, and leaves out bits 13 to 15, which Lore
/// reserves.
#[tokio::test]
async fn a_dumped_mode_leaves_out_the_bits_lore_reserves() {
    with_state(|repository, state| async move {
        let record = Node {
            mode: 0o644 | NodeFileMode::RESERVED,
            ..file("art.psd")
        };
        add(&state, &repository, ROOT_NODE, record, "art.psd").await;
        let state = crate::state::reload(&state, &repository).await;

        let reported = dumped(state, &repository, 8).await;
        let mode = reported
            .iter()
            .find_map(|(name, mode)| name.ends_with("art.psd").then_some(*mode))
            .unwrap_or_else(|| panic!("the dump reports art.psd, got {reported:?}"));
        assert_eq!(mode, 0o644);
    })
    .await;
}

/// A dumped directory and link are named with a trailing `/`, and a file without one.
#[tokio::test]
async fn a_dumped_link_is_named_as_a_directory() {
    with_state(|repository, state| async move {
        let vendor = add(
            &state,
            &repository,
            ROOT_NODE,
            directory("vendor"),
            "vendor",
        )
        .await;
        add(&state, &repository, vendor, file("keep.txt"), "keep.txt").await;
        add(&state, &repository, vendor, link("lib", 1, 0), "lib").await;
        let state = crate::state::reload(&state, &repository).await;

        let mut names: Vec<String> = dumped(state, &repository, 2)
            .await
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        names.sort();
        assert_eq!(names, ["vendor/", "vendor/keep.txt", "vendor/lib/"]);
    })
    .await;
}
