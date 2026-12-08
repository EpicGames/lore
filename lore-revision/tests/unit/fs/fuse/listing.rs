// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT

use std::sync::Arc;

use lore_base::lore_spawn;
use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::filter::Filter;
use lore_revision::filter::FilterStates;
use lore_revision::fs::fuse::listing::Hit;
use lore_revision::fs::fuse::listing::LeftOut;
use lore_revision::fs::fuse::listing::Listing;
use lore_revision::fs::fuse::listing::ListingEntry;
use lore_revision::fs::fuse::listing::Undecided;
use lore_revision::fs::fuse::listing::entry_flags;
use lore_revision::fs::fuse::listing::is_representable;
use lore_revision::fs::fuse::listing_cache::LISTING_BLOCK_BYTES;
use lore_revision::fs::fuse::listing_cache::LISTING_CACHE_BYTES;
use lore_revision::fs::fuse::listing_cache::ListingCache;
use lore_revision::fs::fuse::served::Served;
use lore_revision::fs::fuse::view::filter_states_from_packed;
use lore_revision::fs::fuse::view::filter_states_from_u8;
use lore_revision::fs::fuse::view::same_view;
use lore_revision::node::Node;
use lore_revision::node::NodeBlock;
use lore_revision::node::NodeFlags;
use lore_revision::node::NodeID;
use lore_revision::node::ROOT_NODE;
use lore_revision::repository::InMemoryContext;
use lore_revision::repository::RepositoryContext;
use lore_revision::repository::RepositoryWriteToken;
use lore_revision::state::Mark;
use lore_revision::state::State;
use lore_revision::util::path::RelativePath;
use lore_storage::hash::hash_string;
use lore_storage::local::immutable_store::LocalImmutableStore;

use crate::fs::fuse::fuse_fixture;
use crate::fs::fuse::fuse_fixture::RepositoryContextCreationArgsExt;

/// Builds a `Listing` the way [`Listing::build`] would, minus the async
/// State walk: sorted by `(name_hash, name bytes)`, one arena, `flags`
/// taken as given. `hash_override` lets a case hand-pick a colliding hash
/// to prove the fold-compare (not just the hash) decides a hit.
fn hand_built_listing(specs: &[(&str, u8, Option<u64>)]) -> Listing {
    let mut with_hash: Vec<(&str, u8, u64)> = specs
        .iter()
        .map(|(name, flags, hash_override)| {
            (
                *name,
                *flags,
                hash_override.unwrap_or_else(|| hash_string(name)),
            )
        })
        .collect();
    with_hash.sort_by(|a, b| {
        a.2.cmp(&b.2)
            .then_with(|| a.0.as_bytes().cmp(b.0.as_bytes()))
    });

    let mut entries = Vec::new();
    let mut names = Vec::new();
    let mut node_ids = Vec::new();
    for (index, (name, flags, name_hash)) in with_hash.into_iter().enumerate() {
        let name_offset = names.len() as u32;
        names.extend_from_slice(name.as_bytes());
        entries.push(ListingEntry {
            name_hash,
            size: 0,
            address: lore_base::types::Address::default(),
            name_offset,
            name_len: name.len() as u16,
            mode: 0,
            flags,
            filter_state: 0,
            block: 0,
            view_line: 0,
        });
        node_ids.push(index as NodeID);
    }

    Listing::from_parts(
        entries.into_boxed_slice(),
        names.into_boxed_slice(),
        node_ids.into_boxed_slice(),
    )
}

#[test]
fn find_hits_exact_and_case_variant_spelling() {
    let listing = hand_built_listing(&[("Rock.mesh", 0, None), ("paper.txt", 0, None)]);

    let exact = listing.find(b"Rock.mesh").expect("exact spelling must hit");
    assert_eq!(listing.name(exact), b"Rock.mesh");

    let variant = listing.find(b"ROCK.MESH").expect("case variant must hit");
    assert_eq!(listing.name(variant), b"Rock.mesh");
}

#[test]
fn find_miss_returns_none_without_allocating() {
    let listing = hand_built_listing(&[("Rock.mesh", 0, None)]);

    lore_base::allocator::set_allocation_counting(true);
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            lore_base::allocator::set_allocation_counting(false);
        }
    }
    let _restore = Restore;

    let before = lore_base::allocator::thread_allocation_count();
    let result = std::hint::black_box(listing.find(b"paper.txt"));
    let after = lore_base::allocator::thread_allocation_count();

    assert_eq!(result, None);
    assert_eq!(after, before, "a miss must not allocate");
}

#[test]
fn find_distinguishes_hash_collision_by_fold_eq() {
    let zebra_hash = hash_string("zebra.txt");
    // "aardvark.txt" is hand-patched to collide with zebra.txt's real
    // hash, and sorts first in that shared bucket (by name bytes): a
    // `find` that only checked the hash, never the fold-compare, would
    // wrongly stop on it instead of scanning on to zebra.txt.
    let listing = hand_built_listing(&[
        ("aardvark.txt", 0, Some(zebra_hash)),
        ("zebra.txt", 0, None),
    ]);

    let zebra = listing
        .find(b"zebra.txt")
        .expect("zebra.txt must hit despite aardvark.txt sharing its hash bucket");
    assert_eq!(listing.name(zebra), b"zebra.txt");

    assert_eq!(
        listing.find(b"gamma.txt"),
        None,
        "an entirely unrelated name must miss"
    );
}

#[test]
fn find_skips_view_excluded() {
    let listing = hand_built_listing(&[("secret.txt", entry_flags::VIEW_EXCLUDED, None)]);
    assert_eq!(
        listing.find(b"secret.txt"),
        None,
        "a view-excluded entry must not be found by name"
    );
}

#[test]
fn find_rejects_non_utf8() {
    let listing = hand_built_listing(&[("valid.txt", 0, None)]);
    assert_eq!(
        listing.find(b"\xff\xfe"),
        None,
        "non-UTF-8 input must miss, not panic"
    );
}

#[test]
fn representable_name_is_accepted() {
    assert!(is_representable(b"rock.mesh"));
    assert!(is_representable(b".gitignore"));
}

#[test]
fn slash_is_rejected() {
    assert!(!is_representable(b"a/b"));
}

#[test]
fn nul_is_rejected() {
    assert!(!is_representable(b"a\0b"));
}

#[test]
fn dot_and_dotdot_are_rejected() {
    assert!(!is_representable(b"."));
    assert!(!is_representable(b".."));
}

#[test]
fn over_255_bytes_is_rejected() {
    let long = vec![b'a'; 256];
    assert!(!is_representable(&long));
    let boundary = vec![b'a'; 255];
    assert!(is_representable(&boundary));
}

#[test]
fn empty_is_rejected() {
    assert!(!is_representable(b""));
}

/// An empty listing of a fresh root block, its log installed, with one `Attached` patch for
/// `name` naming `child`'s block.
fn listing_with_a_patch(
    name: &str,
    child: &std::sync::Arc<lore_revision::node::NodeBlock>,
) -> (
    std::sync::Arc<Listing>,
    std::sync::Arc<lore_revision::node::NodeBlock>,
) {
    use lore_revision::node::ChainPatch;
    use lore_revision::node::NodeBlock;
    use lore_revision::node::PatchKind;
    let dir_block = NodeBlock::new_zeroed();
    let listing = Listing::empty(0, dir_block.clone()).expect("an empty directory");
    dir_block
        .write_for_tests()
        .chain_log_mut(0)
        .expect("the listing installed its directory's log")
        .append(ChainPatch {
            name_hash: hash_string(name),
            block: std::sync::Arc::downgrade(child),
            node: 515,
            kind: PatchKind::Attached,
        });
    (listing, dir_block)
}

#[test]
fn a_patch_names_its_node_through_the_block_it_holds() {
    let child = lore_revision::node::NodeBlock::new_zeroed();
    let (listing, _dir_block) = listing_with_a_patch("new.txt", &child);
    match listing.lookup("new.txt") {
        Hit::Added(node, block) => {
            assert_eq!(node, 515);
            assert!(std::sync::Arc::ptr_eq(&block, &child));
        }
        other => panic!("expected the patched node, got {other:?}"),
    }
    assert!(matches!(listing.lookup("other.txt"), Hit::Miss));
}

/// The name may still be live in the State with its block on the store, so a miss would be
/// wrong.
#[test]
fn a_patch_whose_block_was_dropped_answers_stale() {
    let child = lore_revision::node::NodeBlock::new_zeroed();
    let (listing, _dir_block) = listing_with_a_patch("gone.txt", &child);
    drop(child);
    assert!(matches!(listing.lookup("gone.txt"), Hit::Stale));
}

/// A child the build left out may hold any name, so the listing shows none absent.
#[test]
fn a_build_that_left_a_child_out_shows_no_name_absent() {
    let dir_block = lore_revision::node::NodeBlock::new_zeroed();
    let listing = Listing::empty(0, dir_block).expect("an empty directory");
    let state = State::new();
    let absent = |listing: &Listing| listing.lookup_to_attach(&state, "free.txt").1;
    assert!(absent(&listing).is_some(), "nothing holds the name");
    let Ok(mut listing) = std::sync::Arc::try_unwrap(listing) else {
        panic!("the test holds the only reference");
    };
    listing.skipped_staged = 1;
    assert!(absent(&listing).is_none(), "a staged delete was left out");
    listing.skipped_staged = 0;
    listing.skipped_unrepresentable = 1;
    assert!(
        absent(&listing).is_none(),
        "an unrepresentable name was left out"
    );
    listing.skipped_unrepresentable = 0;
    listing.skipped_invalid = 1;
    assert!(
        absent(&listing).is_none(),
        "a child whose name its block could not give back was left out"
    );
}

/// The newest patch for the name since the build decides: an attach holds it, a detach frees
/// it.
#[test]
fn a_name_attached_since_the_build_is_not_absent_until_detached() {
    use lore_revision::node::ChainPatch;
    use lore_revision::node::PatchKind;
    let child = lore_revision::node::NodeBlock::new_zeroed();
    let (listing, dir_block) = listing_with_a_patch("new.txt", &child);
    let state = State::new();
    assert!(
        matches!(
            listing.lookup_to_attach(&state, "new.txt"),
            (Hit::Added(515, _), None)
        ),
        "the attach holds the name"
    );
    assert!(
        matches!(
            listing.lookup_to_attach(&state, "other.txt"),
            (Hit::Miss, Some(_))
        ),
        "another name is free"
    );
    dir_block
        .write_for_tests()
        .chain_log_mut(0)
        .expect("the directory's log")
        .append(ChainPatch {
            name_hash: hash_string("new.txt"),
            block: std::sync::Arc::downgrade(&child),
            node: 515,
            kind: PatchKind::Detached,
        });
    let (hit, absent) = listing.lookup_to_attach(&state, "new.txt");
    assert!(matches!(hit, Hit::Miss));
    let absent = absent.expect("the detach freed the name");
    assert_eq!(absent.at(), 2, "the position after both patches");
}

struct InMemoryMarker;
impl InMemoryContext for InMemoryMarker {}
const IN_MEMORY_MARKER: InMemoryMarker = InMemoryMarker;

/// What a provider serves over `state`/`repository`, for a `Listing::build` call.
fn test_served(state: Arc<State>, repository: Arc<RepositoryContext>) -> Served {
    Served::new(
        state,
        repository,
        Arc::new(ListingCache::new(LISTING_CACHE_BYTES, LISTING_BLOCK_BYTES)),
    )
}

/// A repository over freshly minted in-memory stores, for constructing nodes
/// `state.node_add` accepts but no real filesystem write ever could (a link,
/// or a bare `.` name) -- the same technique `commit_in_memory.rs` uses.
async fn in_memory_repository(
    mutable_store: Arc<dyn lore_storage::MutableStore>,
) -> Arc<RepositoryContext> {
    let immutable_store = LocalImmutableStore::new(
        None,
        lore_storage::local::immutable_store::ImmutableStoreSettings::default(),
    )
    .await
    .expect("in-memory immutable store");
    Arc::new(
        RepositoryContext::new(fuse_fixture::default_repository_creation_args(
            immutable_store,
            mutable_store,
        ))
        .with_write_token(RepositoryWriteToken::in_memory(&IN_MEMORY_MARKER)),
    )
}

/// Adds `node` under `parent` as `name` and marks it staged, exactly as a real
/// write would leave it -- `commit_in_memory.rs`'s helper of the same name.
async fn add(
    state: &State,
    repository: Arc<RepositoryContext>,
    parent: NodeID,
    node: Node,
    name: &str,
) -> NodeID {
    let node_id = state
        .node_add(repository.clone(), parent, node, name)
        .await
        .expect("adding the node must succeed");
    state
        .node_mark(
            &repository,
            node_id,
            Mark::staged_and_dirty(NodeFlags::StagedAdd, NodeFlags::DirtyAdd),
        )
        .await
        .expect("marking the addition must succeed");
    node_id
}

fn placeholder_address(marker: u64) -> Address {
    Address {
        hash: Hash::from_u64(marker),
        context: Context::from(uuid::Uuid::now_v7()),
    }
}

/// A repository over the same stores, path, id and instance id as `fixture`'s,
/// but with `globs` loaded into the view slot instead of an empty default.
///
/// Inlines what `tests/helper.rs`'s `test_filter_context` does, since that
/// helper takes a `&TestRepository` and `fuse_fixture::committed` does not
/// hand one back (it consumes it building `FuseFixture`). A leading `!`
/// re-includes, exactly as it does in an authored view file.
fn view_repository(fixture: &fuse_fixture::FuseFixture, globs: &[&str]) -> Arc<RepositoryContext> {
    let mut filter = Filter::default();
    for glob in globs {
        match glob.strip_prefix('!') {
            Some(inclusion) => filter
                .view
                .add_inclusion(inclusion)
                .expect("filter inclusion"),
            None => filter.view.add_exclusion(glob).expect("filter exclusion"),
        }
    }
    let mutable_store = fixture
        .repository
        .try_mutable_store_arc()
        .expect("fixture repository must hold a write token");
    Arc::new(RepositoryContext::new(
        fuse_fixture::default_repository_creation_args(
            fixture.repository.immutable_store(),
            mutable_store,
        )
        .with_path(&fixture.path)
        .with_id(fixture.repository.id)
        .with_instance_id(fixture.repository.instance_id)
        .with_filter(Arc::new(filter)),
    ))
}

#[tokio::test]
async fn listing_is_sorted_by_name_hash_and_holds_every_child() {
    let fixture = fuse_fixture::committed(&[
        ("zebra.txt", b"z"),
        ("apple.txt", b"a"),
        ("mango.txt", b"m"),
        ("dir/nested.txt", b"n"),
    ])
    .await;

    let served = test_served(fixture.state.clone(), fixture.repository.clone());
    let listing = Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
        .await
        .expect("build must succeed for a plain directory");

    assert_eq!(listing.len(), 4, "every top-level child must be present");

    let mut names: Vec<Vec<u8>> = (0..listing.len())
        .map(|i| listing.name(i).to_vec())
        .collect();
    names.sort();
    let mut expected = vec![
        b"apple.txt".to_vec(),
        b"dir".to_vec(),
        b"mango.txt".to_vec(),
        b"zebra.txt".to_vec(),
    ];
    expected.sort();
    assert_eq!(names, expected, "the listing must hold every child by name");

    for pair in listing.entries.windows(2) {
        assert!(
            pair[0].name_hash <= pair[1].name_hash,
            "entries must be sorted by name_hash"
        );
    }
}

#[tokio::test]
async fn listing_skips_names_with_slash_nul_dot_dotdot_or_over_255_bytes_and_counts_them() {
    // `is_representable`'s own unit tests cover all five categories directly.
    // A State refuses `/`, NUL, `.` and `..` in a name it adds or reads, but
    // holds a name of up to `MAX_NODE_NAME_LEN` bytes, past the 255 a FUSE
    // entry carries: 128 `é`s, 256 bytes in UTF-8, are a name a Windows client
    // commits. This test runs that one reachable category through `build`.
    let (_immutable, mutable, execution) = fuse_fixture::test_store_create()
        .await
        .expect("test store creation must succeed");
    lore_spawn!(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory_repository(mutable).await;
        let state = State::new();

        let long_name = "é".repeat(128);
        let long = Node {
            flags: NodeFlags::File.bits(),
            mode: 0o644,
            size: 1,
            address: placeholder_address(1),
            name_hash: hash_string(&long_name),
            ..Default::default()
        };
        add(&state, repository.clone(), ROOT_NODE, long, &long_name).await;

        let ok = Node {
            flags: NodeFlags::File.bits(),
            mode: 0o644,
            size: 2,
            address: placeholder_address(2),
            name_hash: hash_string("a.txt"),
            ..Default::default()
        };
        add(&state, repository.clone(), ROOT_NODE, ok, "a.txt").await;

        let served = test_served(state, repository);
        let listing = Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
            .await
            .expect("build must succeed, skipping the unrepresentable name");

        assert_eq!(
            listing.skipped_unrepresentable, 1,
            "the 256-byte child must be skipped and counted"
        );
        assert_eq!(listing.len(), 1, "the representable child must remain");
        assert_eq!(listing.name(0), b"a.txt");
    }))
    .await
    .expect("task failed");
}

/// A link is listed as a directory marked a link, and its own listing holds nothing: the mount
/// does not serve a link's content.
#[tokio::test]
async fn a_link_is_listed_as_a_directory_with_an_empty_listing() {
    let (_immutable, mutable, execution) = fuse_fixture::test_store_create()
        .await
        .expect("test store creation must succeed");
    lore_spawn!(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory_repository(mutable).await;
        let state = State::new();

        let link = Node {
            flags: NodeFlags::Link.bits(),
            mode: 0o755,
            name_hash: hash_string("vendor"),
            child: 0,
            address: placeholder_address(0x5a),
            ..Default::default()
        };
        let link = add(&state, repository.clone(), ROOT_NODE, link, "vendor").await;

        let served = test_served(state, repository);
        let listing = Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
            .await
            .expect("a directory holding a link lists");
        assert_eq!(listing.len(), 1);
        assert_eq!(listing.name(0), b"vendor");
        assert_eq!(
            listing.entry(0).flags & (entry_flags::IS_DIR | entry_flags::LINK),
            entry_flags::IS_DIR | entry_flags::LINK,
            "a link is listed as a directory marked a link"
        );

        let linked = Listing::build(
            &served,
            link,
            FilterStates::ROOT,
            &RelativePath::new().join("vendor"),
        )
        .await
        .expect("a link's own listing builds");
        assert_eq!(linked.len(), 0, "a link's content is not served");
        assert_eq!(linked.dir, link);
    }))
    .await
    .expect("task failed");
}

#[tokio::test]
async fn entry_records_dir_flag_mode_size_address_and_node_id() {
    let fixture = fuse_fixture::committed(&[
        ("top.txt", b"hello world"),
        ("dir/child.txt", b"nested contents"),
    ])
    .await;

    let served = test_served(fixture.state.clone(), fixture.repository.clone());
    let listing = Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
        .await
        .expect("build must succeed");

    assert_eq!(listing.len(), 2);

    for i in 0..listing.len() {
        let entry = listing.entry(i);
        let node_id = listing.node_ids[i];
        let node = fixture
            .state
            .node(fixture.repository.clone(), node_id)
            .await
            .expect("node must read back for a listed child");

        assert_eq!(entry.mode, node.mode, "entry mode must match the node's");
        assert_eq!(
            entry.address, node.address,
            "entry address must match the node's full address (hash and context)"
        );
        assert_eq!(
            entry.flags & entry_flags::IS_DIR != 0,
            node.is_directory(),
            "IS_DIR must reflect the node's own directory-ness"
        );
        if !node.is_directory() {
            assert_eq!(entry.size, node.size, "entry size must match a file node's");
        }
    }
}

#[tokio::test]
async fn root_listing_build_uses_root_node() {
    let fixture = fuse_fixture::committed(&[("only.txt", b"root child")]).await;

    let served = test_served(fixture.state.clone(), fixture.repository.clone());
    let listing = Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
        .await
        .expect("build must succeed against the root node");

    assert_eq!(listing.len(), 1, "the root's own child must be listed");
    assert_eq!(listing.name(0), b"only.txt");
}

// `child_filter` reports a hit through `LoreEvent::send`, which reads the
// task-local execution context -- absent under a bare `#[tokio::test]` once
// `fuse_fixture::committed`'s own internal scope has returned. The other
// tests never trip this because `FilterStates::ROOT` over an unfiltered
// default `Filter` never actually excludes anything, so `emit` never sends.
// These three actually exclude something, so they need the same
// `lore_spawn!(LORE_CONTEXT.scope(...))` wrapping `commit_in_memory.rs` uses.
#[tokio::test]
async fn view_excluded_children_are_flagged() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture =
                fuse_fixture::committed(&[("keep.txt", b"k"), ("secret.txt", b"s")]).await;

            let repository = view_repository(&fixture, &["secret.txt"]);
            let served = test_served(fixture.state.clone(), repository);
            let listing =
                Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
                    .await
                    .expect("build must succeed under a restrictive view");

            assert_eq!(
                listing.len(),
                2,
                "an excluded child is still listed, just flagged"
            );

            let secret = (0..listing.len())
                .find(|&i| listing.name(i) == b"secret.txt")
                .expect("secret.txt must be listed");
            let keep = (0..listing.len())
                .find(|&i| listing.name(i) == b"keep.txt")
                .expect("keep.txt must be listed");

            assert_ne!(
                listing.entry(secret).flags & entry_flags::VIEW_EXCLUDED,
                0,
                "secret.txt must be flagged view-excluded"
            );
            assert!(
                filter_states_from_u8(listing.entry(secret).filter_state)
                    .view
                    .excluded(),
                "secret.txt's packed filter_state must decode as view-excluded"
            );
            assert_eq!(
                listing.entry(keep).flags & entry_flags::VIEW_EXCLUDED,
                0,
                "keep.txt must not be flagged view-excluded"
            );
        })
    )
    .await
    .expect("task failed");
}

#[tokio::test]
async fn nested_directory_inherits_filter_state() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture =
                fuse_fixture::committed(&[("dir/keep.txt", b"k"), ("dir/secret.txt", b"s")]).await;

            // A bare name excludes any node called "dir" at any depth; "dir"
            // itself is the only such node here.
            let repository = view_repository(&fixture, &["dir"]);
            let served = test_served(fixture.state.clone(), repository);

            let root_listing =
                Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
                    .await
                    .expect("root build must succeed");

            let dir_index = (0..root_listing.len())
                .find(|&i| root_listing.name(i) == b"dir")
                .expect("dir must still be listed even though the view excludes it");
            let dir_entry = root_listing.entry(dir_index);
            assert_ne!(
                dir_entry.flags & entry_flags::VIEW_EXCLUDED,
                0,
                "dir itself must be flagged view-excluded"
            );

            // Threads the parent's packed filter_state back into FilterStates
            // for the nested build, exactly as a real lookup chain would from
            // a cached entry.
            let dir_filter_state = filter_states_from_u8(dir_entry.filter_state);
            let dir_node_id = root_listing.node_ids[dir_index];
            let dir_path = RelativePath::new().join("dir");

            let nested_listing = Listing::build(&served, dir_node_id, dir_filter_state, &dir_path)
                .await
                .expect("nested build must succeed under an excluded parent");

            assert_eq!(
                nested_listing.len(),
                2,
                "both children must still be listed"
            );
            for i in 0..nested_listing.len() {
                assert_ne!(
                    nested_listing.entry(i).flags & entry_flags::VIEW_EXCLUDED,
                    0,
                    "a child of an excluded directory must inherit the exclusion with no rule \
                     of its own"
                );
            }
        })
    )
    .await
    .expect("task failed");
}

/// A listing below an excluded directory, built from the directory's entry as a lookup chain
/// builds one, takes no line before the one that excluded the directory: a re-inclusion authored
/// before it lost there and re-includes nothing below, as an ordinary clone's walk leaves it.
#[tokio::test]
async fn a_nested_listing_resumes_from_the_line_that_excluded_its_directory() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture = fuse_fixture::committed(&[
                ("assets/keep.txt", b"k"),
                ("assets/plain/p1.txt", b"p"),
            ])
            .await;
            let repository = view_repository(&fixture, &["**", "!assets/**", "assets/plain/"]);
            let served = test_served(fixture.state.clone(), repository);

            let mut listing =
                Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
                    .await
                    .expect("the root's listing");
            let mut path = RelativePath::new();
            for name in ["assets", "plain"] {
                let index = (0..listing.len())
                    .find(|&i| listing.name(i) == name.as_bytes())
                    .unwrap_or_else(|| panic!("{name} is listed"));
                let entry = listing.entry(index);
                let states = filter_states_from_packed(entry.filter_state, entry.view_line);
                path = path.join(name);
                listing = Listing::build(&served, listing.node_ids[index], states, &path)
                    .await
                    .unwrap_or_else(|error| panic!("{name}'s listing: {error}"));
            }
            let p1 = (0..listing.len())
                .find(|&i| listing.name(i) == b"p1.txt")
                .expect("p1.txt is listed");
            assert_ne!(
                listing.entry(p1).flags & entry_flags::VIEW_EXCLUDED,
                0,
                "the view's `assets/plain/` excludes p1.txt, whatever `!assets/**` above it says"
            );
        })
    )
    .await
    .expect("task failed");
}

#[tokio::test]
async fn view_change_yields_new_listing_cache() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture = fuse_fixture::committed(&[("secret.txt", b"s")]).await;

            let repository_a = view_repository(&fixture, &["secret.txt"]);
            let repository_b = view_repository(&fixture, &[]);

            assert!(
                !same_view(&repository_a, &repository_b),
                "two distinct Filter instances must not count as the same view, even over one \
                 fixture"
            );

            let cache_a = Arc::new(ListingCache::new(LISTING_CACHE_BYTES, LISTING_BLOCK_BYTES));
            let served_a =
                Served::new(fixture.state.clone(), repository_a.clone(), cache_a.clone());
            let listing_a = Listing::build(
                &served_a,
                ROOT_NODE,
                FilterStates::ROOT,
                &RelativePath::new(),
            )
            .await
            .expect("build under view A must succeed");
            cache_a.insert(ROOT_NODE, listing_a.clone());

            // A remount whose view changed must not carry the old cache
            // forward: a hit for the same directory would otherwise hand back
            // view A's exclusion bits under view B's mount. `same_view` is
            // what a real caller would gate this decision on.
            let cache_b = if same_view(&repository_a, &repository_b) {
                cache_a.clone()
            } else {
                Arc::new(ListingCache::new(LISTING_CACHE_BYTES, LISTING_BLOCK_BYTES))
            };
            assert!(
                cache_b.is_empty(),
                "a genuinely new view must start from an empty cache"
            );

            let served_b =
                Served::new(fixture.state.clone(), repository_b.clone(), cache_b.clone());
            let listing_b = Listing::build(
                &served_b,
                ROOT_NODE,
                FilterStates::ROOT,
                &RelativePath::new(),
            )
            .await
            .expect("build under view B must succeed");
            cache_b.insert(ROOT_NODE, listing_b.clone());

            let secret_a = (0..listing_a.len())
                .find(|&i| listing_a.name(i) == b"secret.txt")
                .expect("secret.txt listed under view A");
            let secret_b = (0..listing_b.len())
                .find(|&i| listing_b.name(i) == b"secret.txt")
                .expect("secret.txt listed under view B");

            assert_ne!(
                listing_a.entry(secret_a).flags & entry_flags::VIEW_EXCLUDED,
                0,
                "view A excludes secret.txt"
            );
            assert_eq!(
                listing_b.entry(secret_b).flags & entry_flags::VIEW_EXCLUDED,
                0,
                "view B does not exclude secret.txt"
            );

            assert!(
                Arc::ptr_eq(
                    &cache_a.get(ROOT_NODE).expect("view A cache hit"),
                    &listing_a
                ),
                "view A's cache must hand back view A's listing"
            );
            assert!(
                Arc::ptr_eq(
                    &cache_b.get(ROOT_NODE).expect("view B cache hit"),
                    &listing_b
                ),
                "view B's cache must hand back view B's listing, independent of cache A"
            );
        })
    )
    .await
    .expect("task failed");
}

#[tokio::test]
async fn listing_build_skips_discarded_nodes() {
    let (_immutable, mutable, execution) = fuse_fixture::test_store_create()
        .await
        .expect("test store creation must succeed");
    lore_spawn!(LORE_CONTEXT.scope(execution, async move {
        let repository = in_memory_repository(mutable).await;
        let state = State::new();

        let keep = Node {
            flags: NodeFlags::File.bits(),
            mode: 0o644,
            size: 1,
            address: placeholder_address(1),
            name_hash: hash_string("keep.txt"),
            ..Default::default()
        };
        add(&state, repository.clone(), ROOT_NODE, keep, "keep.txt").await;

        let gone = Node {
            flags: NodeFlags::File.bits(),
            mode: 0o644,
            size: 2,
            address: placeholder_address(2),
            name_hash: hash_string("gone.txt"),
            ..Default::default()
        };
        let gone_id = add(&state, repository.clone(), ROOT_NODE, gone, "gone.txt").await;

        // Discarded but still in the chain: what a walk that read the node's predecessor
        // before the detach meets.
        let block = state
            .block(repository.clone(), NodeBlock::index(gone_id))
            .await
            .expect("the node's block must load");
        block.write_for_tests().node(Node::index(gone_id)).flags |= NodeFlags::Discarded.bits();
        drop(block);

        let served = test_served(state, repository);
        let listing = Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
            .await
            .expect("build must succeed with a discarded node still in the chain");

        assert_eq!(listing.len(), 1, "the discarded node must not be listed");
        assert_eq!(listing.name(0), b"keep.txt");
    }))
    .await
    .expect("task failed");
}

/// The example view of a virtual instance: `a/b` named, `a/c/file.txt` named, `.bat` files below
/// `a` kept.
const EXAMPLE_VIEW: &[&str] = &["**", "!/a/**/*.bat", "!/a/b/", "!/a/c/file.txt"];

/// The files of the tree the example view lists: `a/d` holds only what the view excludes.
const EXAMPLE_FILES: &[(&str, &[u8])] = &[
    ("a/b/x.txt", b"x"),
    ("a/c/file.txt", b"f"),
    ("a/c/other.txt", b"o"),
    ("a/d/some.thing", b"s"),
    ("a/e/f/deep.bat", b"d"),
    ("top.txt", b"t"),
];

/// Whether the view can leave a directory to what lies below it: not under a view that excludes
/// nothing, such as none or one of re-inclusions alone, and so under them no listing of the
/// example tree, at any depth, flags a row to decide; and under every view that excludes
/// something, whose kept directories can hold only what it excludes, as under the example view.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_view_that_excludes_something_leaves_rows_to_decide() {
    const EXCLUDING_NOTHING: &[&[&str]] = &[&[], &["!x.txt"], &["!/a/b/"]];
    for view in EXCLUDING_NOTHING {
        assert!(
            !crate::helper::test_filter(&[], view).view_leaves_below(),
            "{view:?}"
        );
    }
    for view in [
        EXAMPLE_VIEW,
        &["/a/*", "!/a/**/*.txt"][..],
        &["*.c001", "*.h", "*.thing", "/t3/d1/", "/a/e/"],
        &["/a/", "*.bat"],
        &["**"],
        &["/a/", "!some.thing"],
        &["**", "!*.thing", "!x.txt"],
    ] {
        assert!(
            crate::helper::test_filter(&[], view).view_leaves_below(),
            "{view:?}"
        );
    }
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture = fuse_fixture::committed(EXAMPLE_FILES).await;
            for view in EXCLUDING_NOTHING {
                let served = test_served(fixture.state.clone(), view_repository(&fixture, view));
                let root =
                    Listing::build(&served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
                        .await
                        .expect("the root's listing");
                let mut listings = vec![(root, RelativePath::new())];
                while let Some((listing, path)) = listings.pop() {
                    assert!(
                        flagged(&listing, entry_flags::UNDECIDED).is_empty(),
                        "{view:?} /{path}"
                    );
                    for index in 0..listing.len() {
                        let entry = listing.entry(index);
                        if entry.flags & entry_flags::IS_DIR == 0
                            || entry.flags & entry_flags::VIEW_EXCLUDED != 0
                        {
                            continue;
                        }
                        let name = std::str::from_utf8(listing.name(index)).expect("a name");
                        let child_path = path.join(name);
                        let states = filter_states_from_packed(entry.filter_state, entry.view_line);
                        let child =
                            Listing::build(&served, listing.node_ids[index], states, &child_path)
                                .await
                                .expect("a directory's listing");
                        listings.push((child, child_path));
                    }
                }
            }
        })
    )
    .await
    .expect("task failed");
}

/// The listing of the directory at `path` under `served`, built from its parent's entries as a
/// lookup chain builds it.
async fn listing_at(served: &Served, path: &str) -> Arc<Listing> {
    let mut listing = Listing::build(served, ROOT_NODE, FilterStates::ROOT, &RelativePath::new())
        .await
        .expect("the root's listing");
    let mut walked = RelativePath::new();
    for name in path.split('/').filter(|name| !name.is_empty()) {
        let index = listing
            .find(name.as_bytes())
            .expect("the directory is listed");
        let entry = listing.entry(index);
        let states = filter_states_from_packed(entry.filter_state, entry.view_line);
        walked = walked.join(name);
        listing = Listing::build(served, listing.node_ids[index], states, &walked)
            .await
            .expect("the directory's listing");
    }
    listing
}

/// The names `listing` flags with `flag`, sorted.
fn flagged(listing: &Listing, flag: u8) -> Vec<String> {
    let mut names: Vec<String> = (0..listing.len())
        .filter(|&index| listing.entry(index).flags & flag != 0)
        .map(|index| String::from_utf8_lossy(listing.name(index)).into_owned())
        .collect();
    names.sort();
    names
}

/// The names of the rows of `listing` that `rows` leaves out.
fn left_out_names(listing: &Listing, rows: LeftOut) -> Vec<String> {
    (0..listing.len())
        .filter(|&index| rows.holds(listing, index))
        .map(|index| String::from_utf8_lossy(listing.name(index)).into_owned())
        .collect()
}

/// The names READDIR leaves out of `listing`, the listing of the directory at `path`, as a plain
/// instance doesn't create them, deciding each directory the view leaves to what lies below it
/// and recording the answers where `unchanged` holds; with whether every answer decided was
/// recorded.
async fn deciding(
    served: &Served,
    listing: &Listing,
    path: &str,
    unchanged: &(dyn Fn() -> bool + Send + Sync),
) -> (Vec<String>, bool) {
    let path = RelativePath::new_from_initial_path(path).expect("a valid path");
    let (rows, recorded) = listing
        .left_out_deciding(served, &path, unchanged)
        .await
        .expect("the decisions read the tree");
    (left_out_names(listing, rows), recorded)
}

/// [`deciding`] where nothing changes, so every answer is recorded and READDIR leaves out the
/// same names again from the answers alone.
async fn unlisted(served: &Served, listing: &Listing, path: &str) -> Vec<String> {
    let (names, recorded) = deciding(served, listing, path, &|| true).await;
    assert!(recorded, "every answer decided is recorded");
    let recorded = listing.left_out().expect("every answer is recorded");
    assert_eq!(left_out_names(listing, recorded), names);
    names
}

/// Under the example view, the listing of `a` flags the directories the view leaves to what lies
/// below them, which READDIR alone reads: `a/d`, which holds only what the view excludes, is left
/// out of READDIR once decided, read from the answers recorded with no set of its own, and LOOKUP
/// finds it, as no child is flagged view-excluded.
#[tokio::test]
async fn the_example_view_leaves_out_of_readdir_what_a_plain_instance_does_not_create() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture = fuse_fixture::committed(EXAMPLE_FILES).await;
            let served = test_served(
                fixture.state.clone(),
                view_repository(&fixture, EXAMPLE_VIEW),
            );

            let root = listing_at(&served, "").await;
            assert_eq!(flagged(&root, entry_flags::UNDECIDED), ["a"]);
            assert!(unlisted(&served, &root, "").await.is_empty());

            let a = listing_at(&served, "a").await;
            assert_eq!(flagged(&a, entry_flags::UNDECIDED), ["c", "d", "e"]);
            assert!(flagged(&a, entry_flags::VIEW_EXCLUDED).is_empty());
            assert_eq!(unlisted(&served, &a, "a").await, ["d"]);
            assert!(
                a.left_out().is_ok_and(|left| left.is_recorded()),
                "READDIR reads the rows left out from the answers recorded"
            );
            assert!(a.find(b"d").is_some(), "LOOKUP finds a/d");
        })
    )
    .await
    .expect("task failed");
}

/// A listing of a linked state, which a link serves, leaves no row to what lies below it, as a
/// decision reads the filesystem State: under the example view, the listing of `a` read as linked
/// state 1 flags none of the rows its listing in the filesystem State leaves to decide.
#[tokio::test]
async fn a_listing_of_a_linked_state_leaves_nothing_to_decide() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture = fuse_fixture::committed(EXAMPLE_FILES).await;
            let served = test_served(
                fixture.state.clone(),
                view_repository(&fixture, EXAMPLE_VIEW),
            );
            let root = listing_at(&served, "").await;
            let index = root.find(b"a").expect("a is listed");
            let entry = root.entry(index);
            let states = filter_states_from_packed(entry.filter_state, entry.view_line);
            let a_path = RelativePath::new_from_initial_path("a").expect("a path");
            for (source, undecided) in [(0, &["c", "d", "e"][..]), (1, &[][..])] {
                let a = Listing::build_in(
                    (&served.state, &served.repository, source),
                    &served,
                    root.node_ids[index],
                    states,
                    &a_path,
                    None,
                )
                .await
                .expect("a's listing");
                assert_eq!(
                    flagged(&a, entry_flags::UNDECIDED),
                    undecided,
                    "state {source}"
                );
                assert_eq!(a.leaves_any_below(), source == 0, "state {source}");
            }
        })
    )
    .await
    .expect("task failed");
}

/// With no view, and under a view whose rules lie elsewhere, a listing flags no directory to be
/// decided, so READDIR reads nothing more than the listing.
#[tokio::test]
async fn a_view_excluding_nothing_below_a_directory_leaves_nothing_to_decide() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture = fuse_fixture::committed(EXAMPLE_FILES).await;
            for view in [&[][..], &["/elsewhere/"][..]] {
                let served = test_served(fixture.state.clone(), view_repository(&fixture, view));
                for path in ["", "a", "a/e"] {
                    let listing = listing_at(&served, path).await;
                    assert!(
                        flagged(&listing, entry_flags::UNDECIDED).is_empty(),
                        "{view:?} {path}"
                    );
                    assert!(!listing.leaves_any_below());
                    assert!(listing.left_out().is_ok_and(|left| {
                        left.is_recorded()
                            && (0..listing.len()).all(|row| !left.holds(&listing, row))
                    }));
                }
            }
        })
    )
    .await
    .expect("task failed");
}

/// A decision that finds the State changed records nothing, though READDIR leaves out what it
/// decided, and a forgotten answer is decided again: the row of `a/d` holds its answer between
/// the two, and only once forgotten.
#[tokio::test]
async fn an_answer_is_recorded_only_while_unchanged_and_kept_until_forgotten() {
    lore_spawn!(
        LORE_CONTEXT.scope(fuse_fixture::setup_test_execution(), async move {
            let fixture = fuse_fixture::committed(EXAMPLE_FILES).await;
            let served = test_served(
                fixture.state.clone(),
                view_repository(&fixture, EXAMPLE_VIEW),
            );
            let a = listing_at(&served, "a").await;
            let d = a.find(b"d").expect("a/d is listed");
            let (d_node, d_hash) = (a.node_ids[d], a.entry(d).name_hash);

            let (names, recorded) = deciding(&served, &a, "a", &|| false).await;
            assert_eq!(names, ["d"]);
            assert!(!recorded, "the decision says it recorded nothing");
            assert!(a.left_out().is_err(), "nothing is recorded");

            assert_eq!(unlisted(&served, &a, "a").await, ["d"]);
            assert!(a.forget(d_node, d_hash), "a/d's answer is forgotten");
            assert!(!a.forget(d_node, d_hash), "once");
            assert_eq!(a.left_out().err(), Some(Undecided::Unanswered));
        })
    )
    .await
    .expect("task failed");
}

/// A listing served while the default warm-up of a cloned instance loads every node block, one of
/// which the remote holds back, is already exact, and the warm-up ending changes none of what it
/// records: `a/d` stays left out, with no answer outdated or left to decide.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_served_during_the_warm_up_is_exact_and_stays_so() {
    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::immutable::serving::until;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::viewing_client_on_storage;

    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                .await
                .expect("in-memory stores");
            let source = in_memory::repository(immutable, mutable);
            let state = State::new();
            for (path, _) in EXAMPLE_FILES {
                let mut parent = ROOT_NODE;
                let names: Vec<&str> = path.split('/').collect();
                for (depth, name) in names.iter().enumerate() {
                    parent = match state
                        .find_subnode(source.clone(), parent, hash_string(name))
                        .await
                    {
                        Ok(found) => found,
                        Err(_) if depth + 1 == names.len() => {
                            let file = in_memory::file(name);
                            in_memory::add(&state, source.clone(), parent, file, name).await
                        }
                        Err(_) => {
                            let directory = in_memory::directory(name);
                            in_memory::add(&state, source.clone(), parent, directory, name).await
                        }
                    };
                }
            }
            let filler = in_memory::add(
                &state,
                source.clone(),
                ROOT_NODE,
                in_memory::directory("z"),
                "z",
            )
            .await;
            for index in 0..NodeBlock::index(ROOT_NODE + 600) * 512 + 600 {
                let name = format!("f{index}.bin");
                in_memory::add(
                    &state,
                    source.clone(),
                    filler,
                    in_memory::file(&name),
                    &name,
                )
                .await;
            }
            let branch = in_memory::branch_id();
            let revision = in_memory::commit(&source, &state, Hash::default(), branch).await;
            let blocks = in_memory::revision_state(&source, revision)
                .await
                .node_block_address_list(source.clone())
                .await
                .expect("the block address list");
            let blocks = zerocopy::FromBytes::ref_from_bytes(&blocks[..])
                .map(|hashes: &[Hash]| hashes.to_vec())
                .expect("a list of hashes");
            let held = *blocks.last().expect("more than one block");

            let released = Arc::new(tokio::sync::Notify::new());
            let remote = serving_remote(&source, Serving::holding(held, released.clone()));
            let client = viewing_client_on_storage(
                &client_stores().await,
                Arc::new(PagedRemote::new(branch, revision)),
                vec![remote.clone()],
                Arc::new(crate::helper::test_filter(&[], EXAMPLE_VIEW)),
            );
            let state = State::deserialize(client.clone(), revision)
                .await
                .expect("the client reads the revision");
            let warm_up = lore_spawn!(lore_revision::repository::prefetch::warm_blocks(
                client.clone(),
                state.clone(),
                None,
                Arc::new(|| false),
            ));
            tokio::time::timeout(
                std::time::Duration::from_secs(10),
                until(|| remote.asked().contains(&Address::zero_context_hash(held))),
            )
            .await
            .expect("the warm-up asks for the held block");

            let served = test_served(state, client);
            let a =
                tokio::time::timeout(std::time::Duration::from_secs(10), listing_at(&served, "a"))
                    .await
                    .expect("the listing waits on no held block");
            assert!(
                !warm_up.is_finished(),
                "the warm-up waits on the held block"
            );
            assert_eq!(unlisted(&served, &a, "a").await, ["d"]);

            released.notify_one();
            warm_up
                .await
                .expect("the warm-up task")
                .expect("the warm-up loads every block");
            assert!(
                a.left_out().is_ok(),
                "no answer is outdated or left to decide"
            );
            assert_eq!(unlisted(&served, &a, "a").await, ["d"]);
        })
        .await;
}

/// The view of the tests of a remote that cannot answer: what the root holds excluded, but for
/// the `.txt` files below it, and `z` excluded with everything below it.
const UNREACHABLE_VIEW: &[&str] = &["/*", "!/*/**/*.txt", "/z/"];

/// A served cold instance under [`UNREACHABLE_VIEW`] whose root lists `a`, holding a kept file,
/// and `t3`, whose only content lies in a block after 600 files of `z`, with the root's block
/// alone read, from a remote that answers every get `error` once `stopped` is on, at `paths`
/// where given; with the instance's client stores, for an offline client over them.
async fn unreachable_instance(
    stopped: Arc<std::sync::atomic::AtomicBool>,
    error: lore_transport::ProtocolError,
    paths: Option<lore_revision::repository::RepositoryPaths>,
) -> (Served, crate::paged_remote::ClientStores) {
    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::viewing_client_at;

    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores");
    let source = in_memory::repository(immutable, mutable);
    let state = State::new();
    let add = async |parent, node, name: &str| {
        in_memory::add(&state, source.clone(), parent, node, name).await
    };
    let a = add(ROOT_NODE, in_memory::directory("a"), "a").await;
    add(a, in_memory::file("x.txt"), "x.txt").await;
    let t3 = add(ROOT_NODE, in_memory::directory("t3"), "t3").await;
    let z = add(ROOT_NODE, in_memory::directory("z"), "z").await;
    for index in 0..600 {
        let name = format!("f{index}.bin");
        add(z, in_memory::file(&name), &name).await;
    }
    let d = add(t3, in_memory::directory("d"), "d").await;
    add(d, in_memory::file("y.thing"), "y.thing").await;
    assert_ne!(
        NodeBlock::index(d),
        NodeBlock::index(t3),
        "t3/d is in a later block"
    );
    let branch = in_memory::branch_id();
    let revision = in_memory::commit(&source, &state, Hash::default(), branch).await;

    let remote = serving_remote(&source, Serving::stopping(stopped.clone(), error));
    let stores = client_stores().await;
    let client = viewing_client_at(
        &stores,
        Arc::new(PagedRemote::new(branch, revision)),
        vec![remote],
        (
            Arc::new(crate::helper::test_filter(&[], UNREACHABLE_VIEW)),
            paths,
        ),
    );
    let state = State::deserialize(client.clone(), revision)
        .await
        .expect("the client reads the revision");
    state
        .block_with_nametable(client.clone(), NodeBlock::index(ROOT_NODE))
        .await
        .expect("the root's block");
    stopped.store(true, std::sync::atomic::Ordering::SeqCst);
    (test_served(state, client), stores)
}

/// Lists the root of `served`, from [`unreachable_instance`], twice while its remote cannot
/// answer, checking that each READDIR lists `t3`, as with no view, and records no answer for it.
async fn lists_t3_while_unreachable(served: &Served) -> Arc<Listing> {
    let root = listing_at(served, "").await;
    assert_eq!(flagged(&root, entry_flags::UNDECIDED), ["a", "t3"]);
    for _ in 0..2 {
        let (names, recorded) = deciding(served, &root, "", &|| true).await;
        assert!(
            names.is_empty(),
            "t3 is listed while the remote cannot answer"
        );
        assert!(!recorded, "the decision says it recorded nothing for t3");
        assert!(root.left_out().is_err(), "t3 has no answer recorded");
    }
    root
}

/// A cold instance whose remote stopped, answering every get `Disconnected`, lists `t3`, whose
/// decision needs a block the remote did not give, as with no view, and records no answer for
/// it; once the remote answers again, the next READDIR decides `t3` and leaves it out.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_the_stopped_remote_cannot_decide_is_listed_and_decided_again() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let disconnected = lore_transport::ProtocolError::from(lore_base::error::Disconnected);
            let (served, _) = unreachable_instance(stopped.clone(), disconnected, None).await;
            let root = lists_t3_while_unreachable(&served).await;

            stopped.store(false, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(unlisted(&served, &root, "").await, ["t3"]);
        })
        .await;
}

/// A cold instance whose remote fails every get, which the read takes as a connection that
/// failed (`NotConnected`), lists `t3` as with no view, and decides it at the first READDIR after
/// the remote answers again.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_a_failed_connection_cannot_decide_is_listed_and_decided_again() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let failing = lore_transport::ProtocolError::from(lore_base::error::Maintenance);
            let (served, _) = unreachable_instance(stopped.clone(), failing, None).await;
            let root = lists_t3_while_unreachable(&served).await;

            stopped.store(false, std::sync::atomic::Ordering::SeqCst);
            assert_eq!(unlisted(&served, &root, "").await, ["t3"]);
        })
        .await;
}

/// The same instance read offline, over the stores holding what it read online, lists `t3` as
/// with no view at every READDIR, recording no answer for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_an_offline_instance_cannot_decide_is_listed() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let disconnected = lore_transport::ProtocolError::from(lore_base::error::Disconnected);
            let (online, stores) = unreachable_instance(stopped, disconnected, None).await;
            let offline = crate::paged_remote::viewing_offline_client(
                &stores,
                Arc::new(crate::helper::test_filter(&[], UNREACHABLE_VIEW)),
            );
            let state = State::deserialize(offline.clone(), online.state.revision())
                .await
                .expect("the offline client reads the revision it holds");
            lists_t3_while_unreachable(&test_served(state, offline)).await;
        })
        .await;
}

/// The names one `ls` of directory inode `ino` of `fs` lists past `.` and `..`, with whether its
/// OPENDIR lets the kernel keep what it cached of the directory's listing.
async fn ls(
    fs: &lore_revision::fs::fuse::filesystem::FuseFilesystem,
    ino: u64,
) -> (Vec<String>, bool) {
    use lore_fuse::filesystem::Filesystem as _;

    let request = crate::fs::fuse::fuse_test_util::req();
    let open = fs.opendir(&request, ino).expect("opendir");
    let mut buffer = vec![0u8; 64 * 1024];
    let mut writer = lore_fuse::codec::dirent::DirentWriter::new(&mut buffer);
    fs.readdir(&request, ino, open.fh, 0, &mut writer)
        .await
        .expect("readdir");
    let used = writer.finish();
    fs.releasedir(ino, open.fh);
    let names = crate::fs::fuse::fuse_test_util::dirents(&buffer[..used], false)
        .map(|entry| String::from_utf8_lossy(entry.name).into_owned())
        .filter(|name| name != "." && name != "..")
        .collect();
    (
        names,
        open.flags & lore_fuse::abi::file::open_flags::KEEP_CACHE != 0,
    )
}

/// [`ls`] of the root of `fs`.
async fn ls_root(fs: &lore_revision::fs::fuse::filesystem::FuseFilesystem) -> (Vec<String>, bool) {
    ls(fs, lore_revision::fs::fuse::inode::ROOT_INO).await
}

/// A FUSE instance over [`unreachable_instance`], in an instance directory with no
/// configuration, so its provider's remote is offline, with its remote stopped.
async fn unreachable_provider(
    stopped: Arc<std::sync::atomic::AtomicBool>,
) -> (
    Served,
    Arc<lore_revision::fs::fuse::filesystem::FuseFilesystem>,
    lore_base::test_util::TempDir,
) {
    let disconnected = lore_transport::ProtocolError::from(lore_base::error::Disconnected);
    let instance = lore_base::test_util::TempDir::new("lore-unrecorded-answer-");
    std::fs::create_dir_all(instance.path().join(".lore")).expect("lore directory");
    let paths = lore_revision::repository::RepositoryPaths::new(
        instance.path().to_path_buf(),
        instance.path().join(".lore"),
    );
    let (served, _) = unreachable_instance(stopped, disconnected, Some(paths)).await;
    let fs = lore_revision::fs::fuse::filesystem::FuseFilesystem::new(
        served.repository.clone(),
        served.state.clone(),
        lore_revision::fs::fuse::attr::AttrContext::for_mounting_user(1 << 17, 1_700_000_000_000),
    )
    .await
    .expect("provider");
    (served, fs, instance)
}

/// A FUSE instance whose provider's remote is offline, from [`unreachable_provider`], lists `t3`
/// with no answer recorded, and OPENDIR of the root then lets the kernel keep no listing of it;
/// once `t3`'s answer is recorded, decided through a client that reaches the remote, the next
/// READDIR leaves `t3` out, and OPENDIR lets the kernel keep that listing.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_with_an_unrecorded_answer_is_listed_again() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (served, fs, _instance) = unreachable_provider(stopped.clone()).await;
            let (names, _) = ls_root(&fs).await;
            assert!(names.iter().any(|name| name == "t3"), "{names:?}");
            assert!(!ls_root(&fs).await.1, "the kernel lists the root again");

            stopped.store(false, std::sync::atomic::Ordering::SeqCst);
            let root = fs
                .served()
                .listings
                .get(ROOT_NODE)
                .expect("the root's listing");
            assert_eq!(unlisted(&served, &root, "").await, ["t3"]);
            let (names, kept) = ls_root(&fs).await;
            assert!(!kept, "the kernel lists the root again");
            assert!(!names.iter().any(|name| name == "t3"), "{names:?}");
            assert!(ls_root(&fs).await.1, "every answer is recorded");
        })
        .await;
}

/// A FUSE instance whose provider reaches the remote through the connection a command gave it
/// (`provider_repository`), as on a mount, lists `t3` while that remote is stopped, and OPENDIR
/// of the root then lets the kernel keep no listing of it; once the remote answers again, the
/// provider's next READDIR decides `t3` and leaves it out, and OPENDIR lets the kernel keep that
/// listing.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_the_stopped_remote_cannot_decide_is_decided_at_the_next_listing() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (served, fs, _instance) = unreachable_provider(stopped.clone()).await;
            fs.provider_repository(&served.repository);
            let (names, _) = ls_root(&fs).await;
            assert!(names.iter().any(|name| name == "t3"), "{names:?}");
            assert!(!ls_root(&fs).await.1, "the kernel lists the root again");

            stopped.store(false, std::sync::atomic::Ordering::SeqCst);
            let (names, kept) = ls_root(&fs).await;
            assert!(!kept, "the kernel lists the root again");
            assert!(!names.iter().any(|name| name == "t3"), "{names:?}");
            assert!(ls_root(&fs).await.1, "every answer is recorded");
        })
        .await;
}

/// Under the example view, a READDIR of `a` whose listing is built with `a/d` left to decide, and
/// whose `a/d` then moves to another address before the READDIR decides it, lists `a/d` with no
/// answer recorded: the inode of `a` holds [`listed::UNRECORDED`], and OPENDIR then lets the
/// kernel keep no listing of `a`.
///
/// [`listed::UNRECORDED`]: lore_revision::fs::fuse::inode::listed::UNRECORDED
#[tokio::test(flavor = "multi_thread")]
async fn a_row_whose_address_moves_before_its_decision_is_served_unrecorded() {
    use lore_revision::fs::fuse::inode::ROOT_INO;
    use lore_revision::fs::fuse::inode::listed;

    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let fixture = fuse_fixture::committed(EXAMPLE_FILES).await;
            let repository = view_repository(&fixture, EXAMPLE_VIEW);
            let fs = lore_revision::fs::fuse::filesystem::FuseFilesystem::new(
                repository.clone(),
                fixture.state.clone(),
                lore_revision::fs::fuse::attr::AttrContext::for_mounting_user(
                    1 << 17,
                    1_700_000_000_000,
                ),
            )
            .await
            .expect("provider");
            let a = fs
                .lookup_at(&fs.served(), ROOT_INO, b"a")
                .await
                .expect("a")
                .ino;
            let state = fs.served().state.clone();
            let a_node = state
                .find_subnode(repository.clone(), ROOT_NODE, hash_string("a"))
                .await
                .expect("a");
            let d = state
                .find_subnode(repository.clone(), a_node, hash_string("d"))
                .await
                .expect("a/d");
            let block = state
                .block(repository, NodeBlock::index(d))
                .await
                .expect("a/d's block");
            let moved = Arc::new(std::sync::atomic::AtomicBool::new(false));
            fs.set_listing_hook({
                let moved = moved.clone();
                Arc::new(move |node| {
                    if node == a_node && !moved.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        state.node_edit_for_tests(&block, d, |record| {
                            record.address = placeholder_address(7);
                        });
                    }
                    Box::pin(async {})
                })
            });

            let (names, _) = ls(&fs, a).await;
            assert!(moved.load(std::sync::atomic::Ordering::SeqCst), "a/d moved");
            assert!(names.iter().any(|name| name == "d"), "{names:?}");
            let bits = fs
                .inodes()
                .get(a)
                .expect("a's inode")
                .listed
                .load(std::sync::atomic::Ordering::Acquire);
            assert_ne!(bits & listed::UNRECORDED, 0, "{bits:#b}");
            assert!(!ls(&fs, a).await.1, "the kernel lists a again");
        })
        .await;
}

/// A cold instance whose root lists more directories to decide than run at once, each holding
/// only what the view excludes in a block of its own, which the remote answers after a delay:
/// READDIR decides at most [`DECISIONS_AT_ONCE`] of them at a time, more than one, and leaves
/// every one out.
///
/// [`DECISIONS_AT_ONCE`]: lore_revision::fs::fuse::listing::DECISIONS_AT_ONCE
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_decides_at_most_the_bound_of_its_rows_at_once() {
    use lore_revision::fs::fuse::listing::DECISIONS_AT_ONCE;

    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::viewing_client_on_storage;

    const ROWS: usize = 40;
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                .await
                .expect("in-memory stores");
            let source = in_memory::repository(immutable, mutable);
            let state = State::new();
            let add = async |parent, node, name: &str| {
                in_memory::add(&state, source.clone(), parent, node, name).await
            };
            let mut rows = Vec::with_capacity(ROWS);
            for index in 0..ROWS {
                let name = format!("r{index:02}");
                rows.push(add(ROOT_NODE, in_memory::directory(&name), &name).await);
            }
            let z = add(ROOT_NODE, in_memory::directory("z"), "z").await;
            let mut filler = 0;
            for row in rows {
                for _ in 0..511 {
                    let name = format!("f{filler}.bin");
                    filler += 1;
                    add(z, in_memory::file(&name), &name).await;
                }
                let d = add(row, in_memory::directory("d"), "d").await;
                add(d, in_memory::file("y.thing"), "y.thing").await;
                assert_ne!(NodeBlock::index(d), NodeBlock::index(ROOT_NODE));
            }
            let branch = in_memory::branch_id();
            let revision = in_memory::commit(&source, &state, Hash::default(), branch).await;

            let remote = serving_remote(
                &source,
                Serving::delaying(std::time::Duration::from_millis(20)),
            );
            let client = viewing_client_on_storage(
                &client_stores().await,
                Arc::new(PagedRemote::new(branch, revision)),
                vec![remote.clone()],
                Arc::new(crate::helper::test_filter(&[], UNREACHABLE_VIEW)),
            );
            let state = State::deserialize(client.clone(), revision)
                .await
                .expect("the client reads the revision");
            state
                .block_with_nametable(client.clone(), NodeBlock::index(ROOT_NODE))
                .await
                .expect("the root's block");
            let served = test_served(state, client);
            let root = listing_at(&served, "").await;
            assert_eq!(flagged(&root, entry_flags::UNDECIDED).len(), ROWS);
            let peak_before = remote.peak();

            assert_eq!(unlisted(&served, &root, "").await.len(), ROWS);
            let peak = remote.peak().max(peak_before);
            assert!(
                (2..=DECISIONS_AT_ONCE).contains(&peak),
                "{peak} gets at once"
            );
        })
        .await;
}

/// A cold instance whose root lists `t3`, whose directory first on its chain holds a kept file in
/// a block the local store holds, and whose other directories each hold what the view excludes in
/// a block of its own, which the remote answers after a delay: the decision of `t3` stops at the kept file
/// with fetches ahead still running, and READDIR returns only once none is.
#[tokio::test(flavor = "multi_thread")]
async fn a_listing_returns_with_no_fetch_ahead_running() {
    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::viewing_client_on_storage;

    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                .await
                .expect("in-memory stores");
            let source = in_memory::repository(immutable, mutable);
            let state = State::new();
            let add = async |parent, node, name: &str| {
                in_memory::add(&state, source.clone(), parent, node, name).await
            };
            let t3 = add(ROOT_NODE, in_memory::directory("t3"), "t3").await;
            let z = add(ROOT_NODE, in_memory::directory("z"), "z").await;
            let mut directories = Vec::new();
            for index in 0..9 {
                let name = format!("d{index}");
                directories.push(add(t3, in_memory::directory(&name), &name).await);
            }
            let mut filler = 0;
            let mut kept = None;
            for (index, directory) in directories.into_iter().enumerate() {
                for _ in 0..511 {
                    let name = format!("f{filler}.bin");
                    filler += 1;
                    add(z, in_memory::file(&name), &name).await;
                }
                if index == 8 {
                    kept = Some(add(directory, in_memory::file("k.txt"), "k.txt").await);
                } else {
                    add(directory, in_memory::file("y.thing"), "y.thing").await;
                }
            }
            let kept = kept.expect("d8 holds a kept file");
            let branch = in_memory::branch_id();
            let revision = in_memory::commit(&source, &state, Hash::default(), branch).await;

            let remote = serving_remote(
                &source,
                Serving::delaying(std::time::Duration::from_millis(20)),
            );
            let client = viewing_client_on_storage(
                &client_stores().await,
                Arc::new(PagedRemote::new(branch, revision)),
                vec![remote.clone()],
                Arc::new(crate::helper::test_filter(&[], UNREACHABLE_VIEW)),
            );
            let state = State::deserialize(client.clone(), revision)
                .await
                .expect("the client reads the revision");
            for block in [NodeBlock::index(ROOT_NODE), NodeBlock::index(kept)] {
                state
                    .block_with_nametable(client.clone(), block)
                    .await
                    .expect("a block the local store holds");
            }
            let served = test_served(state, client);
            let root = listing_at(&served, "").await;
            assert_eq!(flagged(&root, entry_flags::UNDECIDED), ["t3"]);

            assert!(
                unlisted(&served, &root, "").await.is_empty(),
                "t3 holds k.txt"
            );
            assert!(remote.peak() > 1, "the decision fetched ahead");
            assert_eq!(remote.in_flight(), 0, "no fetch ahead is left running");
        })
        .await;
}

/// A remote that lacks a block the decision of `t3` needs is a failure other than an unreachable
/// remote, which READDIR answers: the decision fails.
#[tokio::test(flavor = "multi_thread")]
async fn a_row_the_remote_lacks_a_block_of_fails_its_decision() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let missing = lore_transport::ProtocolError::from(lore_base::error::NotFound);
            let (served, _) = unreachable_instance(stopped, missing, None).await;
            let root = listing_at(&served, "").await;
            assert!(
                root.left_out_deciding(&served, &RelativePath::new(), &|| true)
                    .await
                    .is_err()
            );
        })
        .await;
}

/// What [`decided_across_a_move`] does to the chain of `t3` while its decision waits: given the
/// client and its State, `t3`, `h` and `m.bin`, and `z/o`.
type ChainMove = fn(
    Arc<RepositoryContext>,
    Arc<State>,
    [NodeID; 3],
    NodeID,
) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>>;

/// A cold instance under [`UNREACHABLE_VIEW`] whose root lists `t3`, whose chain holds `a.bin`, `h`,
/// `m.bin`, `r.bin` and `k.txt`, which the view keeps, with `h/h2/y.thing` below `h`, each
/// directory's content in a block of its own, the last of which the remote holds back: `change`
/// moves a node of `t3`'s chain while the decision of `t3` waits on that block, and the decision,
/// once the block lands, answers that a plain instance creates `t3`, which READDIR lists.
async fn decided_across_a_move(change: ChainMove) {
    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::immutable::serving::until;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::viewing_client_on_storage;

    let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
        .await
        .expect("in-memory stores");
    let source = in_memory::repository(immutable, mutable);
    let state = State::new();
    let add = async |parent, node, name: &str| {
        in_memory::add(&state, source.clone(), parent, node, name).await
    };
    let t3 = add(ROOT_NODE, in_memory::directory("t3"), "t3").await;
    let z = add(ROOT_NODE, in_memory::directory("z"), "z").await;
    let o = add(z, in_memory::directory("o"), "o").await;
    add(t3, in_memory::file("k.txt"), "k.txt").await;
    add(t3, in_memory::file("r.bin"), "r.bin").await;
    let m = add(t3, in_memory::file("m.bin"), "m.bin").await;
    let h = add(t3, in_memory::directory("h"), "h").await;
    add(t3, in_memory::file("a.bin"), "a.bin").await;
    let mut filler = 0;
    let mut fill = async || {
        for _ in 0..600 {
            let name = format!("f{filler}.bin");
            filler += 1;
            add(z, in_memory::file(&name), &name).await;
        }
    };
    fill().await;
    let h2 = add(h, in_memory::directory("h2"), "h2").await;
    fill().await;
    let y = add(h2, in_memory::file("y.thing"), "y.thing").await;
    assert!(
        NodeBlock::index(h) < NodeBlock::index(h2) && NodeBlock::index(h2) < NodeBlock::index(y),
        "h, h2 and y.thing are each in a later block"
    );
    let branch = in_memory::branch_id();
    let revision = in_memory::commit(&source, &state, Hash::default(), branch).await;
    let blocks = in_memory::revision_state(&source, revision)
        .await
        .node_block_address_list(source.clone())
        .await
        .expect("the block address list");
    let blocks = zerocopy::FromBytes::ref_from_bytes(&blocks[..])
        .map(|hashes: &[Hash]| hashes.to_vec())
        .expect("a list of hashes");
    let held = blocks[NodeBlock::index(y)];

    let released = Arc::new(tokio::sync::Notify::new());
    let remote = serving_remote(&source, Serving::holding(held, released.clone()));
    let client = viewing_client_on_storage(
        &client_stores().await,
        Arc::new(PagedRemote::new(branch, revision)),
        vec![remote.clone()],
        Arc::new(crate::helper::test_filter(&[], UNREACHABLE_VIEW)),
    );
    let state = State::deserialize(client.clone(), revision)
        .await
        .expect("the client reads the revision");
    state
        .block_with_nametable(client.clone(), NodeBlock::index(ROOT_NODE))
        .await
        .expect("the root's block");
    let served = test_served(state.clone(), client.clone());
    let root = listing_at(&served, "").await;
    assert_eq!(flagged(&root, entry_flags::UNDECIDED), ["t3"]);

    let at_root = RelativePath::new();
    let (decided, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(root.left_out_deciding(&served, &at_root, &|| true), async {
            until(|| remote.asked().contains(&Address::zero_context_hash(held))).await;
            change(client.clone(), state.clone(), [t3, h, m], o).await;
            released.notify_one();
        })
    })
    .await
    .expect("the decision ends");
    let (rows, _) = decided.expect("the decision reads t3's chain as it moves");
    assert!(
        left_out_names(&root, rows).is_empty(),
        "t3 holds k.txt, which a plain instance creates"
    );
}

/// A move of the node next on `t3`'s chain to another directory, while the decision of `t3` waits
/// below `h`, the node before it, leaves the decision to read on from `t3`'s chain as it stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_reads_on_past_a_node_moved_to_another_directory() {
    LORE_CONTEXT
        .scope(
            fuse_fixture::setup_test_execution(),
            decided_across_a_move(|client, state, [_, _, m], o| {
                Box::pin(async move {
                    state
                        .node_reattach(client, m, o, "m.bin")
                        .await
                        .expect("m.bin moves to z/o");
                })
            }),
        )
        .await;
}

/// Renames within `t3` of `h` and then of the node next on `t3`'s chain, while the decision of
/// `t3` waits below `h`, which move each to the chain's head: the walk meets `h` again right after
/// the renamed node, and the decision reads on from `t3`'s chain as it stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_decision_reads_on_past_nodes_renamed_to_the_head_of_its_chain() {
    LORE_CONTEXT
        .scope(
            fuse_fixture::setup_test_execution(),
            decided_across_a_move(|client, state, [t3, h, m], _| {
                Box::pin(async move {
                    for (node, name) in [(h, "g"), (m, "n.bin")] {
                        state
                            .node_reattach(client.clone(), node, t3, name)
                            .await
                            .expect("the rename within t3");
                    }
                    let block = state
                        .block(client, NodeBlock::index(t3))
                        .await
                        .expect("t3's block");
                    assert_eq!(block.node(Node::index(t3)).child(), Some(m));
                    assert_eq!(block.node(Node::index(m)).sibling(), Some(h));
                })
            }),
        )
        .await;
}

/// A writable FUSE instance under [`UNREACHABLE_VIEW`] over a cold client, the instance's
/// provider reaching its remote: the root lists `t3`, holding the directory `h`, and `t4`,
/// holding `d1` and then `d0` on its chain; `d1` holds `k.txt`, which the view keeps, and `d0` and
/// `h` each hold a `y.thing`. `d1`'s, `d0`'s and `h`'s content are each in a block of their own,
/// in that order. The client's State holds the root's block and those of `resident`, by their
/// directory's name, and the remote holds back the first get of the block of `held`.
struct HeldWritable {
    fs: Arc<lore_revision::fs::fuse::filesystem::FuseFilesystem>,
    remote: Arc<crate::immutable::serving::ServingStorage>,
    released: Arc<tokio::sync::Notify>,
    held: Hash,
    _dirs: (lore_base::test_util::TempDir, lore_base::test_util::TempDir),
}

impl HeldWritable {
    async fn new(resident: &[&str], held: &str) -> Self {
        use crate::helper::in_memory;
        use crate::immutable::serving::Serving;
        use crate::immutable::serving::serving_remote;
        use crate::paged_remote::PagedRemote;
        use crate::paged_remote::client_stores;
        use crate::paged_remote::viewing_client_at;

        let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
            .await
            .expect("in-memory stores");
        let source = in_memory::repository(immutable, mutable);
        let state = State::new();
        let add = async |parent, node, name: &str| {
            in_memory::add(&state, source.clone(), parent, node, name).await
        };
        let t3 = add(ROOT_NODE, in_memory::directory("t3"), "t3").await;
        let t4 = add(ROOT_NODE, in_memory::directory("t4"), "t4").await;
        let z = add(ROOT_NODE, in_memory::directory("z"), "z").await;
        let h = add(t3, in_memory::directory("h"), "h").await;
        let d0 = add(t4, in_memory::directory("d0"), "d0").await;
        let d1 = add(t4, in_memory::directory("d1"), "d1").await;
        let mut filler = 0;
        let mut content = Vec::new();
        for (name, directory, file) in [
            ("d1", d1, "k.txt"),
            ("d0", d0, "y.thing"),
            ("h", h, "y.thing"),
        ] {
            for _ in 0..600 {
                let filled = format!("f{filler}.bin");
                filler += 1;
                add(z, in_memory::file(&filled), &filled).await;
            }
            let node = add(directory, in_memory::file(file), file).await;
            content.push((name, NodeBlock::index(node)));
        }
        let blocks_apart = content.windows(2).all(|pair| pair[0].1 < pair[1].1);
        assert!(
            blocks_apart,
            "each directory's content is in a block of its own"
        );
        let block_of = |name: &str| {
            content
                .iter()
                .find(|(named, _)| *named == name)
                .expect("a directory of the tree")
                .1
        };
        let branch = in_memory::branch_id();
        let revision = in_memory::commit(&source, &state, Hash::default(), branch).await;
        let hashes = in_memory::revision_state(&source, revision)
            .await
            .node_block_address_list(source.clone())
            .await
            .expect("the block address list");
        let hashes: Vec<Hash> = zerocopy::FromBytes::ref_from_bytes(&hashes[..])
            .map(|hashes: &[Hash]| hashes.to_vec())
            .expect("a list of hashes");
        let held = hashes[block_of(held)];

        let instance = lore_base::test_util::TempDir::new("lore-held-writable-");
        let external = lore_base::test_util::TempDir::new("lore-held-writable-external-");
        std::fs::create_dir_all(instance.path().join(".lore")).expect("lore directory");
        let paths = lore_revision::repository::RepositoryPaths::new(
            instance.path().to_path_buf(),
            instance.path().join(".lore"),
        );
        let released = Arc::new(tokio::sync::Notify::new());
        let remote = serving_remote(&source, Serving::holding(held, released.clone()));
        let client = viewing_client_at(
            &client_stores().await,
            Arc::new(PagedRemote::new(branch, revision)),
            vec![remote.clone()],
            (
                Arc::new(crate::helper::test_filter(&[], UNREACHABLE_VIEW)),
                Some(paths),
            ),
        );
        let state = State::deserialize(client.clone(), revision)
            .await
            .expect("the client reads the revision");
        let blocks = resident.iter().map(|name| block_of(name));
        for block in std::iter::once(NodeBlock::index(ROOT_NODE)).chain(blocks) {
            state
                .block_with_nametable(client.clone(), block)
                .await
                .expect("a block the local store holds");
        }
        let fs = lore_revision::fs::fuse::filesystem::FuseFilesystem::new_writable(
            client.clone(),
            state,
            lore_revision::fs::fuse::attr::AttrContext::for_mounting_user(
                1 << 17,
                1_700_000_000_000,
            ),
            external.path(),
        )
        .await
        .expect("writable provider");
        fs.provider_repository(&client);
        Self {
            fs,
            remote,
            released,
            held,
            _dirs: (instance, external),
        }
    }

    /// An `ls` of the root, from another task, once the remote holds back the block it holds and
    /// `ready` holds: `during` runs then, before the block is released.
    async fn ls_root_while_held(
        &self,
        ready: impl Fn(&Self) -> bool,
        during: impl AsyncFnOnce(&Self),
    ) -> Vec<String> {
        use crate::immutable::serving::until;

        let fs = self.fs.clone();
        let ls = lore_spawn!(async move { ls_root(&fs).await.0 });
        let held = Address::zero_context_hash(self.held);
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            until(|| self.remote.asked().contains(&held) && ready(self)),
        )
        .await
        .expect("the READDIR waits on the held block");
        during(self).await;
        self.released.notify_one();
        tokio::time::timeout(std::time::Duration::from_secs(10), ls)
            .await
            .expect("the READDIR ends")
            .expect("the READDIR task")
    }

    /// A MKDIR of `made` in `t3`.
    async fn mkdir_in_t3(&self) {
        use lore_fuse::filesystem::Filesystem as _;
        use lore_revision::fs::fuse::inode::ROOT_INO;

        let request = crate::fs::fuse::fuse_test_util::req();
        let t3 = self
            .fs
            .lookup(&request, ROOT_INO, b"t3")
            .await
            .expect("t3")
            .ino;
        self.fs
            .mkdir(&request, t3, b"made", libc::S_IFDIR | 0o755, 0o022)
            .await
            .expect("mkdir t3/made");
    }

    /// The answer the root's cached listing records for `name`.
    fn recorded(&self, name: &str) -> Option<bool> {
        let root = self.fs.served().listings.get(ROOT_NODE)?;
        root.recorded(root.find(name.as_bytes())?)
    }
}

/// A MKDIR in `t3` while the decision of `t3` waits on the block holding `h/y.thing`: the
/// decision, which read `t3`'s chain before the MKDIR, answers that a plain instance doesn't
/// create `t3`, but READDIR lists `t3`, which holds a local change, records no answer for it, and
/// OPENDIR then lets the kernel keep no listing of the root.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_below_a_row_during_its_decision_records_nothing() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let held = HeldWritable::new(&["d1"], "h").await;
            let names = held
                .ls_root_while_held(|_| true, async |held| held.mkdir_in_t3().await)
                .await;
            assert!(names.iter().any(|name| name == "t3"), "{names:?}");
            assert_eq!(held.recorded("t3"), None, "t3's answer is not recorded");
            assert!(
                !ls_root(&held.fs).await.1,
                "the kernel lists the root again"
            );
        })
        .await;
}

/// A MKDIR in `t3` once the READDIR of the root recorded `t3`'s answer, while it waits on the
/// fetch ahead the decision of `t4` left running: OPENDIR then lets the kernel keep no listing of
/// the root.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_after_an_answer_is_recorded_keeps_opendir_from_keeping_the_listing() {
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let held = HeldWritable::new(&["d1", "h"], "d0").await;
            held.ls_root_while_held(
                |held| held.recorded("t3") == Some(false),
                async |held| held.mkdir_in_t3().await,
            )
            .await;
            assert!(
                !ls_root(&held.fs).await.1,
                "the kernel lists the root again"
            );
        })
        .await;
}

/// Five READDIRs at once of directories each listing [`DECISIONS_AT_ONCE`] directories to decide,
/// each holding only what the view excludes in a block of its own, which the remote answers after
/// a delay: more decisions than the provider's limit lets run, so at most [`PROVIDER_DECISIONS`]
/// of them run at once, more than three READDIRs at full width, and each READDIR leaves out every
/// one of its rows.
///
/// [`DECISIONS_AT_ONCE`]: lore_revision::fs::fuse::listing::DECISIONS_AT_ONCE
/// [`PROVIDER_DECISIONS`]: lore_revision::fs::fuse::listing::PROVIDER_DECISIONS
#[tokio::test(flavor = "multi_thread")]
async fn readdirs_at_once_decide_at_most_the_provider_limit_at_once() {
    use lore_revision::fs::fuse::listing::DECISIONS_AT_ONCE;
    use lore_revision::fs::fuse::listing::PROVIDER_DECISIONS;

    use crate::helper::in_memory;
    use crate::immutable::serving::Serving;
    use crate::immutable::serving::serving_remote;
    use crate::paged_remote::PagedRemote;
    use crate::paged_remote::client_stores;
    use crate::paged_remote::viewing_client_on_storage;

    const PARENTS: usize = 5;
    LORE_CONTEXT
        .scope(fuse_fixture::setup_test_execution(), async {
            let (immutable, mutable) = lore_revision::repository::create_client_memory_stores()
                .await
                .expect("in-memory stores");
            let source = in_memory::repository(immutable, mutable);
            let state = State::new();
            let add = async |parent, node, name: &str| {
                in_memory::add(&state, source.clone(), parent, node, name).await
            };
            let z = add(ROOT_NODE, in_memory::directory("z"), "z").await;
            let mut rows = Vec::new();
            for parent in 0..PARENTS {
                let name = format!("p{parent}");
                let p = add(ROOT_NODE, in_memory::directory(&name), &name).await;
                for index in 0..DECISIONS_AT_ONCE {
                    let name = format!("r{index:02}");
                    rows.push(add(p, in_memory::directory(&name), &name).await);
                }
            }
            let mut filler = 0;
            for row in rows {
                for _ in 0..511 {
                    let name = format!("f{filler}.bin");
                    filler += 1;
                    add(z, in_memory::file(&name), &name).await;
                }
                let d = add(row, in_memory::directory("d"), "d").await;
                add(d, in_memory::file("y.thing"), "y.thing").await;
            }
            let branch = in_memory::branch_id();
            let revision = in_memory::commit(&source, &state, Hash::default(), branch).await;

            let remote = serving_remote(
                &source,
                Serving::delaying(std::time::Duration::from_millis(20)),
            );
            let client = viewing_client_on_storage(
                &client_stores().await,
                Arc::new(PagedRemote::new(branch, revision)),
                vec![remote.clone()],
                Arc::new(crate::helper::test_filter(
                    &[],
                    &["/*/*", "!/*/**/*.txt", "/z/"],
                )),
            );
            let state = State::deserialize(client.clone(), revision)
                .await
                .expect("the client reads the revision");
            state
                .block_with_nametable(client.clone(), NodeBlock::index(ROOT_NODE))
                .await
                .expect("the root's block");
            let served = test_served(state, client);
            let mut listings = Vec::new();
            for parent in 0..PARENTS {
                let listing = listing_at(&served, &format!("p{parent}")).await;
                assert_eq!(
                    flagged(&listing, entry_flags::UNDECIDED).len(),
                    DECISIONS_AT_ONCE
                );
                listings.push(listing);
            }
            let paths: Vec<String> = (0..PARENTS).map(|parent| format!("p{parent}")).collect();
            let peak_before = remote.peak();

            let decided = futures::future::join_all(
                listings
                    .iter()
                    .zip(&paths)
                    .map(|(listing, path)| deciding(&served, listing, path, &|| true)),
            )
            .await;
            for (names, _) in decided {
                assert_eq!(names.len(), DECISIONS_AT_ONCE);
            }
            let peak = remote.peak().max(peak_before);
            assert!(
                (3 * DECISIONS_AT_ONCE + 1..=PROVIDER_DECISIONS).contains(&peak),
                "{peak} gets at once"
            );
        })
        .await;
}
