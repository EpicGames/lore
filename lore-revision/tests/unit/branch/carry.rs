// SPDX-FileCopyrightText: 2026 Epic Games, Inc.
// SPDX-License-Identifier: MIT
//! Where the links that replaced folders with links to one repository land, so that the merge
//! carries the folders' changes there, and why a folder stays in conflict where they land nowhere.

use lore_base::runtime::LORE_CONTEXT;
use lore_base::types::Address;
use lore_base::types::Context;
use lore_base::types::Hash;
use lore_revision::branch::merge::carry_test_util::BroughtIn;
use lore_revision::branch::merge::carry_test_util::Kept;
use lore_revision::branch::merge::carry_test_util::Landed;
use lore_revision::branch::merge::carry_test_util::Reach;
use lore_revision::branch::merge::carry_test_util::can_conflict;
use lore_revision::branch::merge::carry_test_util::group_landing;
use lore_revision::branch::merge::carry_test_util::pin_kept;
use lore_revision::link::LinkFlags;
use lore_revision::lore::RepositoryId;
use lore_revision::node::Node;
use lore_revision::state::LinkReference;

use super::commit_line;
use crate::helper::in_memory;

const LINKED: u8 = 1;
const OTHER: u8 = 2;

fn hash(seed: u8) -> Hash {
    Hash::from([seed; 32])
}

/// A row of a following link at node `node` to repository `repository`, pinning `pin`.
fn row(repository: u8, node: u32, pin: Hash) -> LinkReference {
    LinkReference {
        repository: RepositoryId::from([repository; 16]),
        signature: pin,
        local_node: node,
        ..LinkReference::default()
    }
}

/// The current side's link at node `node` pinning `pin`, which the carry lands at that pin.
fn current(node: u32, pin: Hash) -> (LinkReference, bool) {
    (row(LINKED, node, pin), false)
}

/// The merged side's link at node `node` pinning `pin`, which lands where the merge brings the
/// repository in.
fn merged(node: u32, pin: Hash) -> (LinkReference, bool) {
    (row(LINKED, node, pin), true)
}

#[test]
fn a_link_of_the_current_side_lands_at_its_pin() {
    let link = current(1, hash(1));

    let landed = group_landing(&[link], (&[link.0], &[]), None, None);

    assert_eq!(landed, Ok(Landed::At(hash(1))));
}

#[test]
fn a_link_not_following_its_parent_lands_nowhere() {
    let pinned_branch = LinkReference {
        branch: Context::from(uuid::Uuid::from_u128(9)),
        ..row(LINKED, 1, hash(1))
    };
    let not_following = LinkReference {
        flags: LinkFlags::DisableAutoFollow.bits(),
        ..row(LINKED, 1, hash(1))
    };

    for link in [pinned_branch, not_following] {
        let landed = group_landing(&[(link, false)], (&[link], &[]), None, None);

        assert_eq!(landed, Err(Kept::NotFollowing));
    }
}

#[test]
fn a_link_of_the_current_side_to_a_repository_the_merge_merges_apart_lands_nowhere() {
    let link = current(1, hash(1));
    let reach = Reach {
        signature: hash(1),
        merged: true,
    };

    let landed = group_landing(&[link], (&[link.0], &[]), None, Some(reach));

    assert_eq!(landed, Err(Kept::MergedApart));
}

#[test]
fn a_link_of_the_merged_side_lands_where_the_merge_brings_its_repository_in() {
    let link = merged(1, hash(1));
    let cases = [
        (BroughtIn::Latest(hash(2)), Landed::At(hash(2))),
        (BroughtIn::MissingBranch(hash(3)), Landed::At(hash(3))),
        (BroughtIn::Merge, Landed::Merge),
    ];

    for (brought_in, expected) in cases {
        let landed = group_landing(
            &[link],
            (&[], &[link.0]),
            Some((brought_in, &[link.0])),
            None,
        );

        assert_eq!(landed, Ok(expected));
    }
}

#[test]
fn a_link_of_the_merged_side_the_merge_brings_no_repository_in_for_lands_nowhere() {
    let link = merged(1, hash(1));

    let landed = group_landing(&[link], (&[], &[link.0]), None, None);

    assert_eq!(landed, Err(Kept::NoLanding));
}

#[test]
fn a_link_joining_an_earlier_link_lands_at_the_earlier_pin_or_nowhere_where_that_merges_or_is_unreached()
 {
    let link = merged(1, hash(1));
    let joins = Some((BroughtIn::Joins, std::slice::from_ref(&link.0)));
    let landing = |reach| group_landing(&[link], (&[], &[link.0]), joins, reach);

    let pinned = landing(Some(Reach {
        signature: hash(4),
        merged: false,
    }));
    let merged_apart = landing(Some(Reach {
        signature: hash(4),
        merged: true,
    }));
    let unreached = landing(None);

    assert_eq!(
        (pinned, merged_apart, unreached),
        (
            Ok(Landed::At(hash(4))),
            Err(Kept::MergedApart),
            Err(Kept::NoLanding),
        )
    );
}

#[test]
fn links_of_both_sides_land_together_where_the_merge_brings_the_repository_in_at_the_current_pin() {
    let (pinned, added) = (current(1, hash(1)), merged(2, hash(3)));
    let landing = |latest| {
        group_landing(
            &[pinned, added],
            (&[pinned.0], &[added.0]),
            Some((BroughtIn::Latest(latest), std::slice::from_ref(&added.0))),
            None,
        )
    };

    assert_eq!(
        (landing(hash(1)), landing(hash(2))),
        (Ok(Landed::At(hash(1))), Err(Kept::LandingsDiffer))
    );
}

#[test]
fn links_landing_at_different_revisions_land_nowhere_together() {
    let (first, second) = (current(1, hash(1)), current(2, hash(2)));

    let landed = group_landing(&[first, second], (&[first.0, second.0], &[]), None, None);

    assert_eq!(landed, Err(Kept::LandingsDiffer));
}

#[test]
fn one_link_landing_nowhere_keeps_the_whole_group_from_landing() {
    let lands = current(1, hash(1));
    let not_following = (
        LinkReference {
            flags: LinkFlags::DisableAutoFollow.bits(),
            ..row(LINKED, 2, hash(1))
        },
        false,
    );

    let landed = group_landing(
        &[lands, not_following],
        (&[lands.0, not_following.0], &[]),
        None,
        None,
    );

    assert_eq!(landed, Err(Kept::NotFollowing));
}

#[test]
fn another_link_to_the_repository_at_another_revision_keeps_the_links_from_landing() {
    let link = current(1, hash(1));
    let elsewhere = row(LINKED, 2, hash(2));

    for rows in [
        (vec![link.0, elsewhere], vec![]),
        (vec![link.0], vec![elsewhere]),
    ] {
        let landed = group_landing(&[link], (&rows.0, &rows.1), None, None);

        assert_eq!(landed, Err(Kept::LandingsDiffer));
    }
}

#[test]
fn links_to_other_repositories_and_links_the_merge_brings_in_leave_the_landing_alone() {
    let link = merged(1, hash(1));
    let brought_in = row(LINKED, 2, hash(5));
    let other = row(OTHER, 3, hash(6));

    let landed = group_landing(
        &[link],
        (&[other], &[link.0, brought_in, other]),
        Some((BroughtIn::Merge, &[link.0, brought_in])),
        None,
    );

    assert_eq!(landed, Ok(Landed::Merge));
}

#[test]
fn a_link_landing_at_a_merge_lands_nowhere_beside_a_link_the_current_side_pins() {
    let link = merged(1, hash(1));
    let pinned = row(LINKED, 2, hash(1));

    let landed = group_landing(
        &[link],
        (&[pinned], &[link.0]),
        Some((BroughtIn::Merge, &[link.0])),
        None,
    );

    assert_eq!(landed, Err(Kept::LandingsDiffer));
}

/// A file holding the content `content`, or none where it is 0.
fn file(content: u64) -> Option<Node> {
    (content != 0).then(|| Node {
        address: Address {
            hash: Hash::from_u64(content),
            ..Address::default()
        },
        ..Node::default()
    })
}

#[test]
fn a_file_can_conflict_where_the_folder_and_the_link_changed_it_apart() {
    let cases = [
        ((1, 1, 1), false),
        ((1, 2, 1), false),
        ((1, 1, 2), false),
        ((1, 2, 2), false),
        ((1, 2, 3), true),
        ((1, 0, 2), true),
        ((0, 1, 2), true),
    ];

    for ((base, folder, link), expected) in cases {
        let (base, folder, link) = (file(base), file(folder), file(link));
        let conflicts = can_conflict(base.as_ref(), folder.as_ref(), link.as_ref());

        assert_eq!(conflicts, expected, "{base:?} {folder:?} {link:?}");
    }
}

#[tokio::test]
async fn a_link_pinning_a_missing_revision_carries_nothing() {
    let (immutable, mutable, execution) = crate::helper::test_store_create()
        .await
        .expect("creating the stores");
    LORE_CONTEXT
        .scope(execution, async move {
            let repository = in_memory::repository(immutable, mutable);
            let pin = commit_line(&repository, "pin", Hash::default(), 1).await[0].0;

            let present = pin_kept(&repository, pin).await.expect("reading the pin");
            let missing = pin_kept(&repository, hash(7))
                .await
                .expect("reading a missing pin");

            assert_eq!((present, missing), (None, Some(Kept::PinMissing)));
        })
        .await;
}
