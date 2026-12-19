// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! The process-wide count of the chain steps finds by name take. A process of its own, as the test
//! turns counting off and asserts the total holds still, which any other test's finds with counting
//! on would move.
#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

    use std::sync::Arc;

    use lore_base::runtime::LORE_CONTEXT;
    use lore_base::runtime::runtime;
    use lore_base::types::Address;
    use lore_revision::node::*;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::state::State;
    use lore_storage::hash::hash_string;
    use lore_storage::local::immutable_store::LocalImmutableStore;

    use crate::helper::*;

    /// Run `body` against a fresh in-memory state, inside the execution scope the
    /// state edits read their globals from. Nothing here serializes, so the
    /// repository needs no write token; its path is a scratch directory, as a
    /// provider over it reads its Lore directory.
    async fn with_state<F, Fut>(body: F)
    where
        F: FnOnce(Arc<RepositoryContext>, Arc<State>) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = ()> + Send,
    {
        let (_immutable_store, mutable_store, execution) =
            test_store_create().await.expect("Failed to create stores");

        #[allow(clippy::disallowed_methods)]
        runtime()
            .spawn(LORE_CONTEXT.scope(execution.clone(), async move {
                let immutable_store = LocalImmutableStore::new(
                    None,
                    lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
                )
                .await
                .expect("Failed to create store");
                let tempdir = generate_tempdir();
                let repository = Arc::new(RepositoryContext::new(
                    default_repository_creation_args(immutable_store, mutable_store)
                        .with_path(tempdir.path()),
                ));
                body(repository, State::new()).await;
            }))
            .await
            .expect("Test task failed");
    }

    /// Add a node of `flags` under `parent`, carrying a file id of its own so a move
    /// can be shown to keep it.
    async fn add_node(
        repository: &Arc<RepositoryContext>,
        state: &Arc<State>,
        parent: NodeID,
        name: &str,
        flags: NodeFlags,
    ) -> NodeID {
        state
            .node_add(
                repository.clone(),
                parent,
                Node {
                    flags: flags.bits(),
                    name_hash: hash_string(name),
                    address: Address {
                        hash: lore_base::types::Hash::from_u64(7),
                        context: lore_base::types::Context::from(uuid::Uuid::now_v7()),
                    },
                    ..Default::default()
                },
                name,
            )
            .await
            .unwrap_or_else(|error| panic!("Failed to add node {name}: {error}"))
    }

    /// The process-wide total takes each find's steps once, on any thread, only while counting
    /// is on; no other test here turns it on.
    #[tokio::test]
    async fn chain_steps_total_counts_only_while_enabled() {
        lore_base::own_process!();
        with_state(|repository, state| async move {
            use lore_revision::state::step_counting;
            let dir = add_node(&repository, &state, ROOT_NODE, "dir", NodeFlags::NoFlags).await;
            for name in ["a", "b", "c"] {
                add_node(&repository, &state, dir, name, NodeFlags::File).await;
            }
            // The first attached is last in the chain, three steps from its head.
            let find = || state.find_subnode(repository.clone(), dir, hash_string("a"));
            let total = step_counting::total_chain_steps;

            step_counting::set_chain_step_counting(false);
            let off = total();
            find().await.expect("a");
            assert_eq!(total(), off, "a find is not counted while counting is off");

            step_counting::set_chain_step_counting(true);
            let (on, thread) = (total(), step_counting::thread_chain_steps());
            find().await.expect("a");
            let counted = (total() - on, step_counting::thread_chain_steps() - thread);
            step_counting::set_chain_step_counting(false);
            assert_eq!(counted.1, 3, "the find's three steps, on its thread");
            assert!(
                counted.0 >= 3,
                "the total holds the find's steps: {counted:?}"
            );

            let after = total();
            find().await.expect("a");
            assert_eq!(total(), after, "counting stops when disabled");
        })
        .await;
    }
}
