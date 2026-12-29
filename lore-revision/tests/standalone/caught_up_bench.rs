// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

//! Timing for the caught-up check, the walk of a file's history from a branch's latest revision
//! back to its chain latest.
//!
//! Each benchmark builds a repository in memory and commits a history onto it, asserts the
//! relation and the hop count the walk answers at every depth it times, then reports the clock
//! and what the walk read:
//!
//! - **the walk**: one file edited in each of 16 revisions, in trees of 20,000 and 200,000 files,
//!   caught up and ahead 1, 8 and 16 hops;
//! - **a long walk**: one file edited in each of 1,000 revisions, in a tree of 20,000 files, ahead
//!   64 hops with an acquisition's budget and a conclusion's, and 1,000 hops with a conclusion's,
//!   with the blocks and revisions the walk held at once;
//! - **a rebased merge**: a merge whose tree was built from its other parent gives the file
//!   another node ID than its first parent's line does, walked by the node IDs the history
//!   records and, for comparison, by the merge's own node ID;
//! - **a batch**: 2,000 files edited in each of 8 revisions, walked one entry at a time and as one
//!   batch, for files with contiguous node IDs and for files scattered over a 100,000-file tree;
//! - **holding back a stream**: 10,000 entries in lock-key order from a 100,000-file tree, a share
//!   of them walking two hops back, walked in groups of 1, 64 and 1,024 and as a whole;
//! - **a merged and a copied branch**: a branch that merged the concluding branch and one that
//!   copied the chain's bytes, each with eight edits of the file on its own line;
//! - **distinct chain revisions**: one group of files, each against a chain revision of its own
//!   numbered above the branch's latest, so that reading each chain revision's number is the
//!   whole walk, against the same files all naming one chain revision.
//!
//! Run with:
//!     `cargo test -p lore-revision --release --test standalone -- caught_up_bench:: --ignored --nocapture --test-threads 1`
//!
//! A process of its own, as it reports timings, which other tests running in the process would
//! distort.

#[cfg(test)]
mod tests {
    #![allow(clippy::disallowed_methods)] // Test fixture writes; not subject to repository write-token discipline.

    use std::sync::Arc;
    use std::time::Duration;
    use std::time::Instant;

    use lore_base::types::Address;
    use lore_base::types::Context;
    use lore_base::types::Hash;
    use lore_revision::lock::causal::Kept;
    use lore_revision::lock::causal::Latest;
    use lore_revision::node::Node;
    use lore_revision::node::NodeFlags;
    use lore_revision::node::NodeID;
    use lore_revision::node::ROOT_NODE;
    use lore_revision::repository::RepositoryContext;
    use lore_revision::revision::caught_up::CONCLUSION_HOP_BUDGET;
    use lore_revision::revision::caught_up::CaughtUpWalk;
    use lore_revision::revision::caught_up::Presence;
    use lore_revision::revision::caught_up::Relation;
    use lore_revision::revision::caught_up::WALK_GROUP;
    use lore_revision::revision::caught_up::WalkEntry;
    use lore_revision::revision::caught_up::Walked;
    use lore_revision::revision::caught_up::relation_without_walk;
    use lore_revision::state::State;
    use lore_storage::hash::hash_slice;

    use crate::helper::in_memory;
    use crate::helper::in_memory::add;
    use crate::helper::in_memory::bench;
    use crate::helper::in_memory::branch_id;
    use crate::helper::in_memory::commit;
    use crate::helper::in_memory::directory;
    use crate::helper::in_memory::file;
    use crate::helper::in_memory::history;
    use crate::helper::in_memory::modify;
    use crate::helper::in_memory::revision_state;
    use crate::helper::in_memory::rewrite_history;

    /// Files in each directory of a tree.
    const PER_DIRECTORY: usize = 1_000;

    /// A chain latest produced by `revision` with `content`.
    fn chain(revision: Hash, content: Hash) -> Latest {
        Latest {
            revision,
            content,
            deleted: None,
            off_protocol: None,
            kept: Kept::No,
        }
    }

    /// A content no revision holds.
    fn elsewhere() -> Hash {
        hash_slice(b"content no revision holds")
    }

    /// Adds `files` files to `state` in directories of [`PER_DIRECTORY`], answering each file's
    /// node and file ID in the order added.
    async fn add_files(
        repository: &Arc<RepositoryContext>,
        state: &State,
        files: usize,
    ) -> Vec<(NodeID, Context)> {
        let mut nodes = Vec::with_capacity(files);
        let mut parent = ROOT_NODE;
        for index in 0..files {
            if index % PER_DIRECTORY == 0 {
                let name = format!("d{:04}", index / PER_DIRECTORY);
                parent = add(
                    state,
                    repository.clone(),
                    ROOT_NODE,
                    directory(&name),
                    &name,
                )
                .await;
            }
            let name = format!("f{index:06}.bin");
            let f = file(&name);
            nodes.push((
                add(state, repository.clone(), parent, f, &name).await,
                f.address.context,
            ));
        }
        nodes
    }

    /// Commits `edits` revisions on `from`, each editing every file of `nodes`, answering them.
    async fn edit(
        repository: &Arc<RepositoryContext>,
        from: Hash,
        nodes: &[(NodeID, Context)],
        edits: usize,
        label: &str,
    ) -> Vec<Hash> {
        let branch = branch_id();
        let mut revisions = Vec::with_capacity(edits);
        let mut previous = from;
        for edit in 0..edits {
            let state = revision_state(repository, previous).await;
            for &(node, context) in nodes {
                let address = Address {
                    hash: hash_slice(format!("{label} {node} {edit}").as_bytes()),
                    context,
                };
                modify(&state, repository, node, address, NodeFlags::StagedModify).await;
            }
            previous = commit(repository, &state, previous, branch).await;
            revisions.push(previous);
        }
        revisions
    }

    /// A tree of `files` files, committed: its file nodes and its revision.
    async fn tree(
        repository: &Arc<RepositoryContext>,
        files: usize,
    ) -> (Vec<(NodeID, Context)>, Hash) {
        let state = State::new();
        let nodes = add_files(repository, &state, files).await;
        let revision = commit(repository, &state, Hash::default(), branch_id()).await;
        (nodes, revision)
    }

    /// A revision outside every history of the benchmark, numbered as a child of `from` is: an
    /// edit of `node` on a new branch made at `from`, or, for no `from`, a first revision of its
    /// own.
    async fn side(
        repository: &Arc<RepositoryContext>,
        from: Hash,
        node: (NodeID, Context),
    ) -> Hash {
        let state = if from.is_zero() {
            let state = State::new();
            add(
                &state,
                repository.clone(),
                ROOT_NODE,
                file("side.bin"),
                "side.bin",
            )
            .await;
            state
        } else {
            let state = revision_state(repository, from).await;
            let address = Address {
                hash: hash_slice(b"side"),
                context: node.1,
            };
            modify(&state, repository, node.0, address, NodeFlags::StagedModify).await;
            state
        };
        commit(repository, &state, from, branch_id()).await
    }

    /// The content of `node` at `state`.
    async fn content(repository: &Arc<RepositoryContext>, state: &State, node: NodeID) -> Hash {
        state
            .node(repository.clone(), node)
            .await
            .expect("Failed to read the node")
            .address
            .hash
    }

    /// The entry of `node` at `latest` against `chain`.
    async fn entry(
        repository: &Arc<RepositoryContext>,
        latest: &State,
        index: u32,
        (node, file): (NodeID, Context),
        chain: Latest,
    ) -> WalkEntry {
        WalkEntry {
            index,
            file,
            presence: Presence::Held {
                node,
                content: content(repository, latest, node).await,
            },
            latest: chain,
        }
    }

    /// Walks `entries` from `latest` in one walk, answering the walk.
    async fn walk(
        repository: &Arc<RepositoryContext>,
        latest: &Arc<State>,
        entries: &mut [WalkEntry],
        results: &mut Vec<Walked>,
    ) -> CaughtUpWalk {
        let mut walk = CaughtUpWalk::new(repository.clone(), latest.clone());
        walk.walk(entries, results).await.expect("Failed to walk");
        walk
    }

    /// The relation of one entry.
    async fn relation(
        repository: &Arc<RepositoryContext>,
        latest: &Arc<State>,
        entry: WalkEntry,
    ) -> Relation {
        let mut results = Vec::new();
        walk(repository, latest, &mut [entry], &mut results).await;
        results[0].relation
    }

    /// The mean time of `rounds` runs of `run`, after one run to warm up.
    async fn timed<Fut: Future<Output = ()>>(
        rounds: u32,
        mut run: impl FnMut() -> Fut,
    ) -> Duration {
        run().await;
        let start = Instant::now();
        for _ in 0..rounds {
            run().await;
        }
        start.elapsed() / rounds
    }

    /// One file edited in each of 16 revisions: the relation at every depth, then the time to
    /// answer caught up and ahead 1, 8 and 16 hops, in a tree of `files` files.
    async fn one_file(repository: Arc<RepositoryContext>, files: usize) {
        const EDITS: usize = 16;
        let (nodes, first) = tree(&repository, files).await;
        let f = nodes[files / 2];
        let mut revisions = vec![first];
        revisions.extend(edit(&repository, first, &[f], EDITS, "chain").await);
        let latest = revision_state(&repository, revisions[EDITS]).await;
        let at = async |depth: usize| {
            let produced = revisions[EDITS - depth];
            let state = revision_state(&repository, produced).await;
            chain(produced, content(&repository, &state, f.0).await)
        };
        for depth in 0..=EDITS {
            let chained = at(depth).await;
            let expected = if depth == 0 {
                Relation::CaughtUp
            } else {
                Relation::Ahead { hops: depth as u32 }
            };
            let found = entry(&repository, &latest, 0, f, chained).await;
            assert_eq!(
                relation(&repository, &latest, found).await,
                expected,
                "depth {depth}"
            );
            let before = if depth == EDITS {
                Hash::default()
            } else {
                revisions[EDITS - depth - 1]
            };
            let outside = side(&repository, before, f).await;
            let denied = entry(&repository, &latest, 0, f, chain(outside, elsewhere())).await;
            assert_eq!(
                relation(&repository, &latest, denied).await,
                Relation::Behind { hops: depth as u32 },
                "depth {depth}: a line ends below the chain or at the revision that added the file"
            );
        }
        println!("One file, {files}-file tree:");
        let chained = at(0).await;
        let caught_up = timed(100_000, || async {
            let held = content(&repository, &latest, f.0).await;
            assert_eq!(
                relation_without_walk(Some(held), &chained),
                Some(Relation::CaughtUp)
            );
        })
        .await;
        println!(
            "  caught up        {:>10.0} ns, 1 node read",
            caught_up.as_nanos()
        );
        for depth in [1, 8, 16] {
            let found = entry(&repository, &latest, 0, f, at(depth).await).await;
            let elapsed = timed(200, || async {
                relation(&repository, &latest, found.clone()).await;
            })
            .await;
            println!(
                "  ahead, {depth:>2} hops   {:>10.1} µs",
                elapsed.as_secs_f64() * 1e6
            );
        }
    }

    #[test]
    #[ignore = "benchmark: run on demand with --ignored"]
    fn the_walk_of_one_file() {
        lore_base::own_process!();
        for files in [20_000, 200_000] {
            bench(move |repository| one_file(repository, files));
        }
    }

    /// One file edited in each of 1,000 revisions in a 20,000-file tree: the time to answer ahead
    /// 64 hops with an acquisition's budget and with a conclusion's, and 1,000 hops with a
    /// conclusion's, with what each walk held at once.
    async fn long_walk(repository: Arc<RepositoryContext>) {
        const EDITS: usize = 1_000;
        let (nodes, first) = tree(&repository, 20_000).await;
        let f = nodes[10_000];
        let mut revisions = vec![first];
        revisions.extend(edit(&repository, first, &[f], EDITS, "long").await);
        let latest = revision_state(&repository, revisions[EDITS]).await;
        println!("A long walk, 20,000-file tree:");
        for (depth, budget, label) in [
            (64, None, "acquisition"),
            (64, Some(CONCLUSION_HOP_BUDGET), "conclusion"),
            (EDITS, Some(CONCLUSION_HOP_BUDGET), "conclusion"),
        ] {
            let produced = revisions[EDITS - depth];
            let state = revision_state(&repository, produced).await;
            let at = chain(produced, content(&repository, &state, f.0).await);
            let found = entry(&repository, &latest, 0, f, at).await;
            let walk_once = async || {
                let mut walk = CaughtUpWalk::new(repository.clone(), latest.clone());
                if let Some(budget) = budget {
                    walk = walk.with_budget(budget);
                }
                let mut results = Vec::new();
                walk.walk(&mut [found.clone()], &mut results)
                    .await
                    .expect("Failed to walk");
                assert_eq!(results[0].relation, Relation::Ahead { hops: depth as u32 });
                walk
            };
            let walk = walk_once().await;
            let elapsed = timed(20, || async {
                walk_once().await;
            })
            .await;
            println!(
                "  ahead, {depth:>4} hops, {label:<11} budget {:>10.1} µs, {:>4} blocks and {:>4} revisions held at most",
                elapsed.as_secs_f64() * 1e6,
                walk.peak_held_blocks(),
                walk.peak_held_states(),
            );
        }
    }

    #[test]
    #[ignore = "benchmark: run on demand with --ignored"]
    fn a_long_walk() {
        lore_base::own_process!();
        bench(long_walk);
    }

    /// `revision` stored again with parents `parents` and the history of `node` set to `slots`.
    async fn rewoven(
        repository: &Arc<RepositoryContext>,
        revision: Hash,
        parents: [Hash; 2],
        node: NodeID,
        slots: [(Hash, NodeID); 2],
    ) -> Hash {
        let state = revision_state(repository, revision).await;
        let mut number = 0;
        for parent in parents {
            number = number.max(revision_state(repository, parent).await.revision_number());
        }
        state.set_parent_self(parents[0]);
        state.set_parent_other(parents[1]);
        state.set_revision_number(number + 1);
        rewrite_history(repository, &state, node, |history| {
            history.revision = [slots[0].0, slots[1].0];
            history.node = [slots[0].1, slots[1].1];
            history.action = [lore_revision::change::FileAction::Keep as u16; 2];
            history.flags = [0, lore_revision::change::Flags::Merge.bits()];
        })
        .await;
        state.mark_dirty();
        state
            .serialize(repository.clone(), &in_memory::token())
            .await
            .expect("Failed to store the merge")
    }

    /// The relation a walk that reads every revision of the first parent's line at the merge's
    /// own node ID finds, and its hops: what a walk that ignores the recorded node IDs answers.
    async fn same_id_walk(
        repository: &Arc<RepositoryContext>,
        latest: &State,
        node: NodeID,
        chained: Latest,
    ) -> Relation {
        let bound = revision_state(repository, chained.revision)
            .await
            .revision_number();
        let mut revision = latest.revision();
        let mut hops = 0;
        loop {
            let history = history(repository, revision, node).await;
            if history.revision[0].is_zero() {
                return Relation::Behind { hops };
            }
            revision = history.revision[0];
            let earlier = revision_state(repository, revision).await;
            if earlier.revision_number() < bound {
                return Relation::Behind { hops };
            }
            hops += 1;
            let Ok(held) = earlier.node(repository.clone(), node).await else {
                return Relation::Behind { hops };
            };
            if held.address.hash == chained.content {
                return Relation::Ahead { hops };
            }
        }
    }

    /// A merge whose tree was built from its other parent, in a 100,000-file tree: the file has
    /// another node ID on the first parent's line, eight edits up it.
    async fn rebased_merge(repository: Arc<RepositoryContext>) {
        let (_, base) = tree(&repository, 100_000).await;
        let shared: Node = file("shared.bin");
        let remote = revision_state(&repository, base).await;
        for index in 0..1_001 {
            let name = format!("earlier{index:04}.bin");
            add(&remote, repository.clone(), ROOT_NODE, file(&name), &name).await;
        }
        let in_remote = add(&remote, repository.clone(), ROOT_NODE, shared, "shared.bin").await;
        let remote_added = commit(&repository, &remote, base, branch_id()).await;
        let remote_line = edit(
            &repository,
            remote_added,
            &[(in_remote, shared.address.context)],
            8,
            "remote",
        )
        .await;
        let remote_latest = remote_line[7];

        let local = revision_state(&repository, base).await;
        let in_local = add(&local, repository.clone(), ROOT_NODE, shared, "shared.bin").await;
        let local_added = commit(&repository, &local, base, branch_id()).await;
        let local_line = edit(
            &repository,
            local_added,
            &[(in_local, shared.address.context)],
            1,
            "local",
        )
        .await;
        let merged = rewoven(
            &repository,
            local_line[0],
            [remote_latest, local_line[0]],
            in_local,
            [(remote_latest, in_remote), (local_added, in_local)],
        )
        .await;
        let latest = revision_state(&repository, merged).await;
        println!(
            "Rebased merge, 100,000-file tree: the file is node {in_local} in the merge, {in_remote} in the first parent"
        );
        let file = (in_local, shared.address.context);
        let at = async |revision: Hash| {
            let state = revision_state(&repository, revision).await;
            chain(revision, content(&repository, &state, in_remote).await)
        };
        let cases = [
            (
                "the remote latest",
                at(remote_latest).await,
                Relation::Ahead { hops: 1 },
            ),
            (
                "four edits further back",
                at(remote_line[3]).await,
                Relation::Ahead { hops: 5 },
            ),
            (
                "not on the line",
                chain(
                    side(
                        &repository,
                        remote_added,
                        (in_remote, shared.address.context),
                    )
                    .await,
                    elsewhere(),
                ),
                Relation::Behind { hops: 8 },
            ),
        ];
        for (label, chained, expected) in cases {
            let found = entry(&repository, &latest, 0, file, chained).await;
            assert_eq!(
                relation(&repository, &latest, found.clone()).await,
                expected,
                "{label}"
            );
            let same_id = same_id_walk(&repository, &latest, in_local, chained).await;
            let elapsed = timed(200, || async {
                relation(&repository, &latest, found.clone()).await;
            })
            .await;
            println!(
                "  {label:<24} same id: {same_id:?}; recorded node ID: {expected:?}, {:.1} µs",
                elapsed.as_secs_f64() * 1e6
            );
        }
    }

    #[test]
    #[ignore = "benchmark: run on demand with --ignored"]
    fn the_walk_across_a_rebased_merge() {
        lore_base::own_process!();
        bench(rebased_merge);
    }

    /// One revision on a new branch made at `from`, setting `node` to `hash`.
    async fn set_to(
        repository: &Arc<RepositoryContext>,
        from: Hash,
        (node, context): (NodeID, Context),
        hash: Hash,
    ) -> Hash {
        let state = revision_state(repository, from).await;
        modify(
            &state,
            repository,
            node,
            Address { hash, context },
            NodeFlags::StagedModify,
        )
        .await;
        commit(repository, &state, from, branch_id()).await
    }

    /// A branch that merged the concluding branch and a branch that copied the chain's bytes, each
    /// made at the tree's first revision with eight edits of the file on its own line, numbered
    /// at or above the chain revision, and an edit on top, in a 20,000-file tree: the relation and
    /// hops of each walk, its block loads, and its time. The merge takes the file from the chain
    /// revision, one edit up from the first revision; the copy sets it to the chain's bytes.
    async fn merged_and_copied(repository: Arc<RepositoryContext>) {
        const OWN: usize = 8;
        let (nodes, first) = tree(&repository, 20_000).await;
        let f = nodes[10_000];
        let concluded = edit(&repository, first, &[f], 1, "chain").await[0];
        let chained = {
            let state = revision_state(&repository, concluded).await;
            chain(concluded, content(&repository, &state, f.0).await)
        };
        let own = edit(&repository, first, &[f], OWN, "copier").await;
        let copy = set_to(&repository, own[OWN - 1], f, chained.content).await;
        let copied = edit(&repository, copy, &[f], 1, "copied top").await[0];

        let own = edit(&repository, first, &[f], OWN, "merger").await;
        let took = set_to(&repository, own[OWN - 1], f, chained.content).await;
        let merge = rewoven(
            &repository,
            took,
            [own[OWN - 1], concluded],
            f.0,
            [(own[OWN - 1], f.0), (concluded, f.0)],
        )
        .await;
        let merged = edit(&repository, merge, &[f], 1, "merged top").await[0];

        println!("A merged and a copied branch, {OWN} own edits, 20,000-file tree:");
        for (label, latest, expected) in [
            (
                "merged",
                merged,
                Relation::Ahead {
                    hops: OWN as u32 + 2,
                },
            ),
            (
                "copied",
                copied,
                Relation::Behind {
                    hops: OWN as u32 + 1,
                },
            ),
        ] {
            let latest = revision_state(&repository, latest).await;
            let found = entry(&repository, &latest, 0, f, chained).await;
            let mut results = Vec::new();
            let one_walk = walk(&repository, &latest, &mut [found.clone()], &mut results).await;
            assert_eq!(results[0].relation, expected, "{label}");
            let elapsed = timed(200, || async {
                relation(&repository, &latest, found.clone()).await;
            })
            .await;
            println!(
                "  {label}: {expected:?}, {} block loads, {:.1} µs",
                one_walk.block_loads(),
                elapsed.as_secs_f64() * 1e6
            );
        }
    }

    #[test]
    #[ignore = "benchmark: run on demand with --ignored"]
    fn a_merged_and_a_copied_branch() {
        lore_base::own_process!();
        bench(merged_and_copied);
    }

    /// 2,000 files edited in each of 8 revisions, each denied against a chain produced outside the
    /// history and numbered as the tree's first revision, 8 hops back. Walked one entry at a time
    /// and in one batch, reporting the time per file and the blocks the batch holds.
    async fn batch(repository: Arc<RepositoryContext>, label: &str, files: usize, stride: usize) {
        const EDITS: usize = 8;
        const WALKED: usize = 2_000;
        let (nodes, first) = tree(&repository, files).await;
        let walked: Vec<(NodeID, Context)> =
            nodes.iter().step_by(stride).take(WALKED).copied().collect();
        let revisions = edit(&repository, first, &walked, EDITS, "batch").await;
        let side_first = side(&repository, Hash::default(), walked[0]).await;
        let latest = revision_state(&repository, revisions[EDITS - 1]).await;
        let mut entries = Vec::with_capacity(WALKED);
        for (index, &node) in walked.iter().enumerate() {
            entries.push(
                entry(
                    &repository,
                    &latest,
                    index as u32,
                    node,
                    chain(side_first, elsewhere()),
                )
                .await,
            );
        }
        let expected = Relation::Behind { hops: EDITS as u32 };
        let mut results = Vec::with_capacity(WALKED);
        let one_walk = walk(&repository, &latest, &mut entries.clone(), &mut results).await;
        assert!(results.iter().all(|walked| walked.relation == expected));

        let single = timed(1, || async {
            for entry in &entries {
                assert_eq!(
                    relation(&repository, &latest, entry.clone()).await,
                    expected
                );
            }
        })
        .await;
        let batched = timed(5, || async {
            let mut results = Vec::with_capacity(WALKED);
            walk(&repository, &latest, &mut entries.clone(), &mut results).await;
        })
        .await;
        let per_file = |elapsed: Duration| elapsed.as_secs_f64() * 1e6 / WALKED as f64;
        println!(
            "2,000 files x 8 hops, {label}: one at a time {:.2} µs/file; block-sorted batch {:.2} µs/file, {} blocks resident at most, {} block loads",
            per_file(single),
            per_file(batched),
            one_walk.peak_held_blocks(),
            one_walk.block_loads()
        );
    }

    #[test]
    #[ignore = "benchmark: run on demand with --ignored"]
    fn a_batch_of_denied_files() {
        lore_base::own_process!();
        bench(|repository| batch(repository, "contiguous", 2_000, 1));
        bench(|repository| batch(repository, "scattered over 100,000", 100_000, 50));
    }

    /// Walks `stream`, the entries its caller built in lock-key order from a 100,000-file tree, a
    /// share of them walking two hops back and the rest caught up, as the server holds walking
    /// entries back: in groups of `group`. Answers the block loads, the most blocks held at once,
    /// and the time walking took.
    async fn hold_back(
        repository: &Arc<RepositoryContext>,
        latest: &Arc<State>,
        stream: &[WalkEntry],
        group: usize,
    ) -> (u64, usize, Duration) {
        let mut walk = CaughtUpWalk::new(repository.clone(), latest.clone());
        let mut held: Vec<WalkEntry> = Vec::with_capacity(group.min(WALK_GROUP));
        let mut results = Vec::new();
        let mut walking = Duration::ZERO;
        for entry in stream {
            let Presence::Held { content, .. } = entry.presence else {
                unreachable!("every entry holds its file");
            };
            if relation_without_walk(Some(content), &entry.latest).is_some() {
                continue;
            }
            held.push(entry.clone());
            if held.len() == group {
                let start = Instant::now();
                walk.walk(&mut held, &mut results)
                    .await
                    .expect("Failed to walk");
                walking += start.elapsed();
                held.clear();
            }
        }
        let start = Instant::now();
        walk.walk(&mut held, &mut results)
            .await
            .expect("Failed to walk");
        walking += start.elapsed();
        assert!(
            results
                .iter()
                .all(|walked| walked.relation == Relation::Ahead { hops: 2 })
        );
        (walk.block_loads(), walk.peak_held_blocks(), walking)
    }

    async fn stream_hold_scale(repository: Arc<RepositoryContext>) {
        const ENTRIES: usize = 10_000;
        const FILES: usize = 100_000;
        let (nodes, first) = tree(&repository, FILES).await;
        let stream_nodes: Vec<(NodeID, Context)> =
            nodes.iter().step_by(FILES / ENTRIES).copied().collect();
        let revisions = edit(&repository, first, &stream_nodes, 3, "stream").await;
        let latest = revision_state(&repository, revisions[2]).await;
        let concluded = revision_state(&repository, revisions[0]).await;
        let mut keyed: Vec<(Hash, (NodeID, Context))> = stream_nodes
            .iter()
            .map(|&(node, file)| (hash_slice(format!("{file:?}").as_bytes()), (node, file)))
            .collect();
        keyed.sort_unstable_by_key(|(key, _)| *key);
        println!("stream_hold_scale, {ENTRIES} entries in lock-key order, 100,000-file tree:");
        println!("  walking share       group 1       group 64     group 1,024   whole stream");
        for percent in [1, 10, 100] {
            let mut stream = Vec::with_capacity(ENTRIES);
            let mut walking = 0;
            for (index, &(_, node)) in keyed.iter().enumerate() {
                let walks = (index * percent) % 100 < percent;
                let at = if walks {
                    walking += 1;
                    chain(revisions[0], content(&repository, &concluded, node.0).await)
                } else {
                    chain(revisions[2], content(&repository, &latest, node.0).await)
                };
                stream.push(entry(&repository, &latest, index as u32, node, at).await);
            }
            let mut row = format!("  {percent:>3}% ({walking:>5})");
            let mut timings = Vec::new();
            for group in [1, 64, WALK_GROUP, ENTRIES] {
                let (loads, resident, elapsed) =
                    hold_back(&repository, &latest, &stream, group).await;
                row.push_str(&format!("  {loads:>6} / {resident:>3}"));
                timings.push(format!("{:.1} ms", elapsed.as_secs_f64() * 1e3));
            }
            println!(
                "{row}    block loads / blocks resident; walking took {}",
                timings.join(", ")
            );
        }
    }

    #[test]
    #[ignore = "benchmark: run on demand with --ignored"]
    fn holding_back_the_walking_entries_of_a_stream() {
        lore_base::own_process!();
        bench(stream_hold_scale);
    }

    /// `count` revisions of one file on a branch of their own, after a first revision, oldest
    /// first.
    async fn chain_revisions(repository: &Arc<RepositoryContext>, count: usize) -> Vec<Hash> {
        let state = State::new();
        let like = file("chained.bin");
        let node = add(&state, repository.clone(), ROOT_NODE, like, "chained.bin").await;
        let branch = branch_id();
        let mut previous = commit(repository, &state, Hash::default(), branch).await;
        let mut revisions = Vec::with_capacity(count);
        for at in 0..count {
            let state = revision_state(repository, previous).await;
            let address = Address {
                hash: hash_slice(format!("chained {at}").as_bytes()),
                context: like.address.context,
            };
            modify(&state, repository, node, address, NodeFlags::StagedModify).await;
            previous = commit(repository, &state, previous, branch).await;
            revisions.push(previous);
        }
        revisions
    }

    /// One group of files at a first revision, each against a chain revision of its own numbered
    /// above it, so each is behind with no hop and its walk is the read of its chain revision's
    /// number: the time per file, against the same files all naming one chain revision.
    async fn distinct_chains(repository: Arc<RepositoryContext>) {
        let (nodes, first) = tree(&repository, WALK_GROUP).await;
        let latest = revision_state(&repository, first).await;
        let chains = chain_revisions(&repository, WALK_GROUP).await;
        let mut distinct = Vec::with_capacity(WALK_GROUP);
        let mut shared = Vec::with_capacity(WALK_GROUP);
        for (index, (&node, &revision)) in nodes.iter().zip(&chains).enumerate() {
            distinct.push(
                entry(
                    &repository,
                    &latest,
                    index as u32,
                    node,
                    chain(revision, elsewhere()),
                )
                .await,
            );
            shared.push(
                entry(
                    &repository,
                    &latest,
                    index as u32,
                    node,
                    chain(chains[0], elsewhere()),
                )
                .await,
            );
        }
        let expected = Relation::Behind { hops: 0 };
        for entries in [&distinct, &shared] {
            let mut results = Vec::with_capacity(WALK_GROUP);
            walk(&repository, &latest, &mut entries.clone(), &mut results).await;
            assert!(results.iter().all(|walked| walked.relation == expected));
        }
        let per_file = |entries: &Vec<WalkEntry>| {
            let entries = entries.clone();
            let repository = repository.clone();
            let latest = latest.clone();
            async move {
                let elapsed = timed(20, || async {
                    let mut results = Vec::with_capacity(WALK_GROUP);
                    walk(&repository, &latest, &mut entries.clone(), &mut results).await;
                })
                .await;
                elapsed.as_secs_f64() * 1e6 / WALK_GROUP as f64
            }
        };
        println!(
            "{WALK_GROUP} files behind with no hop: {:.2} µs/file with distinct chain revisions, {:.2} µs/file with one shared",
            per_file(&distinct).await,
            per_file(&shared).await
        );
    }

    #[test]
    #[ignore = "benchmark: run on demand with --ignored"]
    fn a_group_with_distinct_chain_revisions() {
        lore_base::own_process!();
        bench(distinct_chains);
    }
}
