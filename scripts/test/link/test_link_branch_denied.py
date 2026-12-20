# SPDX-FileCopyrightText: 2026 Epic Games, Inc.
# SPDX-License-Identifier: MIT
"""Smoke tests for a branch made by a caller that some linked repositories refuse.

The branch is not made in a repository that refuses its creator. Every link keeps following the
parent's branch all the same, with no revision of the create's own, so the branch is the same
whoever made it. Where a linked repository lacks the branch, a link to it reads its pin, and the
branch is made there from that pin by the first commit through the link, from a caller the
repository grants. `link update`, and a merge of the branch the link reads where its pin is on that
branch's history, move such a link without making the branch there, since they commit nothing there.
A merge of any other branch merges the link as any other, and its commit makes the branch.

The caller is the parent's own instance, run with a token that grants the parent and the
repositories a test lets it read, as an exchange mints for a user without access to the others.
Everything else runs with the instance's login, which the stub grants every repository.
"""

from dataclasses import dataclass
from pathlib import Path

import pytest
from error_types import (
    INVALID_ARGUMENTS,
    NOT_AUTHENTICATED,
    NOT_AUTHORIZED,
    BranchAlreadyExistsError,
    BranchDivergedError,
    ImproperArgumentsError,
    LoreException,
)
from link_helpers import (
    LINKS_TO_ONE_REPOSITORY,
    MOUNTED_TWICE,
    MOUNTED_TWICE_ON_MAIN,
    MountedTwice,
    assert_link_holds,
    assert_mounted_twice_merged,
    assert_nothing_staged,
    assert_pinned_alike,
    assert_refused_as_not_linked,
    commit_through_mount,
    files_and_links,
    link_entry,
    link_pin_at,
    link_tracks,
    names_path,
    push_revision,
    remote_branch_ids,
    remote_branches_by_name,
    remount,
    remove_link,
    repositories_mounted_twice,
    update_link,
)
from lore_parsers import parse_complete_json, parse_jsonl, parse_status_json
from oidc_exchange import (
    GRANTED,
    assert_names_none_of,
    client_with_own_token_store,
    clone_with_own_token_store,
    commit_a_file,
    created_repository,
    exchange_server,
    exchanges,
    granting_token,
    repository_maker,
    seed_commit_and_push,
)
from test_utils import (
    current_revision,
    has_pending_merge,
    link_entries,
    registered_links,
    view_file,
    working_tree_files,
)

from lore import Lore

pytestmark = [
    pytest.mark.xdist_group("link_branch_denied"),
    pytest.mark.own_vfs("links a repository, which a virtual clone does not hold"),
]

READABLE = "vendor/readable"
RESTRICTED = "vendor/restricted"
OUTSIDE = "vendor/outside"
SEED = {"seed.txt": "seed\n"}


@pytest.fixture(scope="module")
def exchange_env(request, tmp_path_factory, lore_server_executable_path):
    with exchange_server(
        request, tmp_path_factory, lore_server_executable_path, "resource"
    ) as env:
        yield env


@pytest.fixture(autouse=True)
def _reset_provider(exchange_env):
    exchange_env.provider.reset()


@pytest.fixture
def make_repo(exchange_env, new_lore_repo, scratch_dir):
    return repository_maker(exchange_env, new_lore_repo, scratch_dir)


@dataclass
class Caller:
    """An instance, and the token it runs a command with to be refused what the token doesn't
    grant."""

    instance: Lore
    token: str

    def run(self, command, *args, **kwargs):
        return command(
            *args, identity_token=self.token, access_token=self.token, **kwargs
        )


@dataclass
class BranchWithoutAccess:
    """`feature` made and pushed by `caller` from `parent`'s main, which links `readable` at
    `READABLE` and `restricted` at `RESTRICTED`, and the create's JSON output."""

    caller: Caller
    readable: Lore
    restricted: Lore
    main_latest: str
    restricted_pin: str
    created: str

    @property
    def parent(self) -> Lore:
        return self.caller.instance

    def clone_with_access(self, branch: str | None = "feature") -> Lore:
        """A fresh instance of the parent, cloned on `branch`, logged in with every grant."""
        return self.parent.clone(branch=branch)


def links_by_a_caller_refused(
    exchange_env, make_repo, readable: bool = True, commit: bool = True
) -> tuple[Caller, Lore, Lore]:
    """A caller, from a parent linking `readable` at `READABLE` and `restricted` at `RESTRICTED`,
    refused the repository linked at `RESTRICTED`, and, unless `readable`, the one linked at
    `READABLE`. The links are committed and pushed, or only staged by `link add` where `commit`
    is false. Returns the caller and the two linked repositories."""
    parent, parent_id = created_repository(exchange_env, make_repo)
    granted, granted_id = created_repository(exchange_env, make_repo)
    restricted, restricted_id = created_repository(exchange_env, make_repo)
    for repo in (parent, granted, restricted):
        seed_commit_and_push(repo)
    parent.link_add(READABLE, granted_id, "/")
    parent.link_add(RESTRICTED, restricted_id, "/")
    if commit:
        parent.commit("Link two repositories")
        parent.push()
    caller = Caller(
        parent,
        granting_token(
            exchange_env.provider, [parent_id, granted_id] if readable else [parent_id]
        ),
    )
    return caller, granted, restricted


def branch_made_without_access(
    exchange_env, make_repo, readable: bool = True
) -> BranchWithoutAccess:
    """`feature` made and pushed by a caller refused the repository linked at `RESTRICTED`, and,
    unless `readable`, the one linked at `READABLE`."""
    caller, granted, restricted = links_by_a_caller_refused(
        exchange_env, make_repo, readable
    )
    parent = caller.instance
    main_latest = parent.branch_info().local_latest

    created = caller.run(parent.branch_create, "feature", json=True)
    caller.run(parent.push)

    return BranchWithoutAccess(
        caller=caller,
        readable=granted,
        restricted=restricted,
        main_latest=main_latest,
        restricted_pin=restricted.branch_info().local_latest,
        created=created,
    )


def links_by_path(repo: Lore) -> dict[str, tuple[bool, str]]:
    """Whether each link of `repo` follows its parent's branch, and its pin, by link path."""
    return {
        entry["linkPath"]: (bool(entry["tracking"]), entry["revision"])
        for entry in link_entries(repo)
    }


def latest_of(repo: Lore, branch: str) -> str | None:
    """The remote latest of `branch` of `repo`, or None where the remote lacks it."""
    entry = remote_branches_by_name(repo).get(branch)
    return entry["latest"] if entry else None


# Branch create


@pytest.mark.smoke
def test_a_branch_create_refused_a_linked_repository_keeps_links_following(
    exchange_env, make_repo
):
    """A branch create refused one linked repository makes the branch in the other and in the
    parent at main's latest, with no revision of its own, leaves both links following it, the
    refused one at its pin, and reports the branched link alone."""
    made = branch_made_without_access(exchange_env, make_repo)
    feature = made.parent.branch_info()

    assert feature.local_latest == made.main_latest
    assert feature.remote_latest == made.main_latest
    assert parse_jsonl(made.created, "branchCreate")[0]["isCommit"] is False
    assert remote_branch_ids(made.readable, "feature") == [feature.id]
    assert remote_branch_ids(made.restricted, "feature") == []
    links = links_by_path(made.clone_with_access())
    assert links[RESTRICTED] == (True, made.restricted_pin)
    assert links[READABLE][0] is True
    assert [
        (e["linkPath"], e["linkRepository"])
        for e in parse_jsonl(made.created, "linkBranchCreate")
    ] == [(READABLE, made.readable.get_id())], made.created


@pytest.mark.smoke
def test_a_branch_create_refused_every_linked_repository_stores_no_revision(
    exchange_env, make_repo
):
    """A branch create refused every linked repository makes the branch in the parent alone, with
    no revision of its own, and leaves both links following it at their pins."""
    made = branch_made_without_access(exchange_env, make_repo, readable=False)

    assert made.parent.branch_info().local_latest == made.main_latest
    assert parse_jsonl(made.created, "linkBranchCreate") == []
    for linked in (made.readable, made.restricted):
        assert remote_branch_ids(linked, "feature") == []
    assert all(
        tracking for tracking, _ in links_by_path(made.clone_with_access()).values()
    )


@pytest.mark.smoke
def test_a_branch_create_refused_a_linked_repository_keeps_links_to_it_that_name_a_branch(
    exchange_env, make_repo
):
    """A branch create refused the linked repositories leaves a link that names another branch, and
    one that doesn't follow branches, as they were, and stores no revision."""
    provider = exchange_env.provider
    parent, parent_id = created_repository(exchange_env, make_repo)
    released, released_id = created_repository(exchange_env, make_repo)
    fixed, fixed_id = created_repository(exchange_env, make_repo)
    for repo in (parent, released, fixed):
        seed_commit_and_push(repo)
    released.branch_create("release")
    push_revision(released, "Release", {"release.txt": "release\n"})
    parent.link_add("vendor/release", released_id, "/")
    parent.link_add(
        "vendor/fixed",
        fixed_id,
        "/",
        pin=fixed.branch_info().local_latest,
        disable_branching=True,
    )
    parent.commit("Link two repositories")
    update_link(parent, "vendor/release", pin="release@LATEST")
    before = {
        path: link_entry(parent, path) for path in ("vendor/release", "vendor/fixed")
    }
    assert not before["vendor/release"]["tracking"], "the link must name release"
    main_latest = parent.branch_info().local_latest
    caller = Caller(parent, granting_token(provider, [parent_id]))

    caller.run(parent.branch_create, "feature")
    caller.run(parent.push)

    assert parent.branch_info().local_latest == main_latest
    after = parent.clone(branch="feature")
    assert {path: link_entry(after, path) for path in before} == before


@pytest.mark.smoke
@pytest.mark.parametrize("reach", ["clone", "switch"])
def test_a_branch_made_without_access_holds_the_linked_content_at_its_pin(
    exchange_env, make_repo, reach
):
    """An instance cloned on the branch, or switched to it, with access to the refused repository
    holds that repository's content at the pin the branch was made at, with the link following
    it."""
    made = branch_made_without_access(exchange_env, make_repo)
    if reach == "clone":
        owner = made.clone_with_access()
    else:
        owner = made.clone_with_access(branch=None)
        owner.branch_switch("feature")

    assert_link_holds(owner, RESTRICTED, SEED)
    assert link_pin_at(owner, RESTRICTED) == made.restricted_pin
    assert link_tracks(owner, RESTRICTED)


# Commits through the link


@pytest.mark.smoke
def test_a_commit_through_a_link_on_a_branch_made_without_access_makes_it_there_at_the_pin(
    exchange_env, make_repo
):
    """A commit through the link to the refused repository, after its main moved on from the pin,
    makes the branch there from the pin, under the parent's branch id, and commits onto it, which
    a push publishes, leaving main there where it was and the link following the branch."""
    made = branch_made_without_access(exchange_env, make_repo)
    moved = push_revision(made.restricted, "Move main", {"main.txt": "on main\n"})
    owner = made.clone_with_access()

    commit_through_mount(owner, {"feature.txt": "on feature\n"}, RESTRICTED)
    owner.push()

    branches = remote_branches_by_name(made.restricted)
    assert branches["feature"]["id"] == owner.branch_info().id
    assert branches["feature"]["latest"] == link_pin_at(owner, RESTRICTED)
    assert branches["main"]["latest"] == moved
    assert link_tracks(owner, RESTRICTED)
    assert made.restricted.clone(branch="feature").read_files() == {
        **SEED,
        "feature.txt": "on feature\n",
    }


@pytest.mark.smoke
def test_commits_and_syncs_outside_the_link_on_a_branch_made_without_access_keep_it_at_its_pin(
    exchange_env, make_repo
):
    """After the refused repository's main moved on, a commit outside the link pushed by the
    caller, a sync taking it into an instance with access, and a commit outside the link pushed from
    there leave the link at its pin, following the branch, and make no branch in that
    repository."""
    made = branch_made_without_access(exchange_env, make_repo)
    owner = made.clone_with_access()
    push_revision(made.restricted, "Move main", {"main.txt": "on main\n"})
    made.caller.run(commit_a_file, made.parent, "caller.txt", "caller\n")
    made.caller.run(made.parent.push)

    owner.sync()
    assert owner.read_files()["caller.txt"] == "caller\n"
    assert links_by_path(owner)[RESTRICTED] == (True, made.restricted_pin)
    assert_link_holds(owner, RESTRICTED, SEED)
    commit_a_file(owner, "owner.txt", "owner\n")
    owner.push()

    assert remote_branch_ids(made.restricted, "feature") == []
    fresh = made.clone_with_access()
    assert links_by_path(fresh)[RESTRICTED] == (True, made.restricted_pin)
    assert fresh.read_files()["owner.txt"] == "owner\n"


@pytest.mark.smoke
def test_a_second_instance_commits_through_the_link_onto_the_branch_the_first_made_there(
    exchange_env, make_repo
):
    """Once one instance's commit through the link made the branch in the refused repository,
    another instance that syncs commits through the link on top of it."""
    made = branch_made_without_access(exchange_env, make_repo)
    first = made.clone_with_access()
    second = made.clone_with_access()
    commit_through_mount(first, {"first.txt": "first\n"}, RESTRICTED)
    first.push()

    second.sync()
    commit_through_mount(second, {"second.txt": "second\n"}, RESTRICTED)
    second.push()

    assert made.restricted.clone(branch="feature").read_files() == {
        **SEED,
        "first.txt": "first\n",
        "second.txt": "second\n",
    }
    assert latest_of(made.restricted, "main") == made.restricted_pin


@pytest.mark.smoke
def test_a_commit_through_the_link_behind_the_branch_another_instance_made_there_is_refused(
    exchange_env, make_repo
):
    """An instance that commits through the link without syncing, after another instance's commit
    made the branch in the refused repository, is refused at the push as diverged, and that branch
    and main stay where they were."""
    made = branch_made_without_access(exchange_env, make_repo)
    first = made.clone_with_access()
    second = made.clone_with_access()
    commit_through_mount(first, {"first.txt": "first\n"}, RESTRICTED)
    first.push()
    first_pin = link_pin_at(first, RESTRICTED)

    commit_through_mount(second, {"second.txt": "second\n"}, RESTRICTED)
    with pytest.raises(BranchDivergedError):
        second.push()

    assert latest_of(made.restricted, "feature") == first_pin
    assert latest_of(made.restricted, "main") == made.restricted_pin


@pytest.mark.smoke
def test_a_commit_through_the_link_is_refused_where_another_branch_holds_the_name_there(
    exchange_env, make_repo
):
    """A commit through the link, where the refused repository holds a branch of the same name
    under another id, is refused, and leaves that branch and main where they were."""
    made = branch_made_without_access(exchange_env, make_repo)
    made.restricted.branch_create("feature")
    theirs = push_revision(made.restricted, "Their feature", {"theirs.txt": "theirs\n"})
    owner = made.clone_with_access()

    with pytest.raises(BranchAlreadyExistsError):
        commit_through_mount(owner, {"feature.txt": "on feature\n"}, RESTRICTED)

    assert latest_of(made.restricted, "feature") == theirs
    assert latest_of(made.restricted, "main") == made.restricted_pin


# Link update


@pytest.mark.smoke
def test_a_branch_two_levels_from_the_linked_repositorys_branch_updates_and_commits_there(
    exchange_env, make_repo
):
    """On a branch the caller made from the branch it made without access, `link info` of the
    link to the refused repository reports the latest of main there as its remote revision, the
    nearest branch the branch came from that the repository holds, `link update` takes it, keeps the
    link following and makes no branch there, and a commit through the link makes that branch alone
    there."""
    made = branch_made_without_access(exchange_env, make_repo)
    made.caller.run(made.parent.branch_create, "feature2")
    made.caller.run(made.parent.push)
    moved = push_revision(made.restricted, "Move main", {"main.txt": "on main\n"})
    owner = made.clone_with_access(branch="feature2")

    assert f"Remote revision: {moved}" in owner.link_info(RESTRICTED)
    update_link(owner, RESTRICTED)
    assert links_by_path(owner)[RESTRICTED] == (True, moved)
    assert_link_holds(owner, RESTRICTED, {**SEED, "main.txt": "on main\n"})
    assert sorted(remote_branches_by_name(made.restricted)) == ["main"]
    commit_through_mount(owner, {"feature2.txt": "on feature2\n"}, RESTRICTED)
    owner.push()

    branches = remote_branches_by_name(made.restricted)
    assert sorted(branches) == ["feature2", "main"]
    assert branches["feature2"]["id"] == owner.branch_info().id
    assert branches["main"]["latest"] == moved


@pytest.mark.smoke
def test_a_branch_create_with_access_from_a_branch_made_without_it_branches_the_link_at_its_pin(
    exchange_env, make_repo
):
    """A branch create with access to every linked repository, from the branch made without
    access, makes the new branch in the refused repository at the link's pin, with no revision
    of its own, and makes no branch there for the branch it came from."""
    made = branch_made_without_access(exchange_env, make_repo)
    owner = made.clone_with_access()

    owner.branch_create("feature2")
    owner.push()

    assert owner.branch_info().local_latest == made.main_latest
    branches = remote_branches_by_name(made.restricted)
    assert sorted(branches) == ["feature2", "main"]
    assert branches["feature2"]["id"] == owner.branch_info().id
    assert branches["feature2"]["latest"] == made.restricted_pin
    assert links_by_path(owner)[RESTRICTED] == (True, made.restricted_pin)


# Merges


@pytest.mark.smoke
def test_merging_a_branch_made_without_access_back_keeps_the_targets_newer_pin(
    exchange_env, make_repo
):
    """Merging the branch, which never moved the link, into main, which moved it on through a
    commit through the link, keeps main's pin, following main, and takes the branch's own work."""
    made = branch_made_without_access(exchange_env, make_repo)
    feature = made.clone_with_access()
    commit_a_file(feature, "feature.txt", "on feature\n")
    feature.push()
    owner = made.clone_with_access(branch="main")
    commit_through_mount(owner, {"main.txt": "on main\n"}, RESTRICTED)
    owner.push()
    main_pin = link_pin_at(owner, RESTRICTED)

    owner.branch_merge("feature", message="Merge feature")
    owner.push()

    assert links_by_path(owner)[RESTRICTED] == (True, main_pin)
    assert owner.read_files()["feature.txt"] == "on feature\n"
    assert latest_of(made.restricted, "main") == main_pin


@pytest.mark.smoke
def test_merging_back_a_branch_that_made_its_branch_in_the_linked_repository_merges_it_there(
    exchange_env, make_repo
):
    """Merging into main the branch whose commit through the link made the branch in the refused
    repository merges that branch into main there, with the link following main."""
    made = branch_made_without_access(exchange_env, make_repo)
    feature = made.clone_with_access()
    commit_through_mount(feature, {"feature.txt": "on feature\n"}, RESTRICTED)
    feature.push()
    owner = made.clone_with_access(branch="main")

    owner.branch_merge("feature", message="Merge feature")
    owner.push()

    assert_link_holds(owner, RESTRICTED, {**SEED, "feature.txt": "on feature\n"})
    assert links_by_path(owner)[RESTRICTED] == (
        True,
        latest_of(made.restricted, "main"),
    )


@pytest.mark.smoke
def test_merging_main_into_a_branch_the_linked_repository_lacks_moves_the_link_without_a_branch(
    exchange_env, make_repo
):
    """Merging main, which moved the link on, into the branch moves the branch's link to main's
    pin, following the branch, and makes no branch in the refused repository."""
    made = branch_made_without_access(exchange_env, make_repo)
    owner = made.clone_with_access(branch="main")
    commit_through_mount(owner, {"main.txt": "on main\n"}, RESTRICTED)
    owner.push()
    main_pin = link_pin_at(owner, RESTRICTED)
    feature = made.clone_with_access()

    feature.branch_merge("main", message="Merge main")
    feature.push()

    assert links_by_path(feature)[RESTRICTED] == (True, main_pin)
    assert remote_branch_ids(made.restricted, "feature") == []


@pytest.mark.smoke
def test_merging_another_branch_into_a_branch_the_linked_repository_lacks_leaves_main_there(
    exchange_env, make_repo
):
    """Merging into the branch another branch whose commit through the link moved the refused
    repository's `other` branch on brings that work into the link, and the push leaves main
    there where it was."""
    made = branch_made_without_access(exchange_env, make_repo)
    other = made.clone_with_access(branch="main")
    other.branch_create("other")
    commit_through_mount(other, {"other.txt": "on other\n"}, RESTRICTED)
    other.push()
    feature = made.clone_with_access()

    feature.branch_merge("other", message="Merge other")
    feature.push()

    assert_link_holds(feature, RESTRICTED, {**SEED, "other.txt": "on other\n"})
    assert latest_of(made.restricted, "main") == made.restricted_pin


@pytest.mark.smoke
def test_a_merge_refused_one_of_three_repositories_mounted_twice_merges_the_other_two(
    exchange_env, make_repo, new_lore_repo, scratch_dir
):
    """A merge of main into a branch, by a clone refused one of three repositories each mounted
    twice, which moved on the branch alone, leaves the refused one's pins and mounts as they were
    and merges the other two at both mounts: the one holding a nested link merged, and the one
    lacking the branch moved to main's latest without it. It asks for the refused repository once."""
    provider = exchange_env.provider
    urc, urc_id = created_repository(exchange_env, make_repo)
    seed_commit_and_push(urc)

    def make(files: dict[str, str]) -> Lore:
        repo, _ = created_repository(exchange_env, make_repo)
        repo.write_commit_push("Initial linked content", files)
        return repo

    def create_feature_refused_main_only(shape: MountedTwice):
        granted = [shape.nested, *(shape.linked[n] for n in MOUNTED_TWICE[:2])]
        caller = Caller(
            urc,
            granting_token(provider, [urc_id, *(repo.get_id() for repo in granted)]),
        )
        caller.run(urc.branch_create, "feature")
        caller.run(urc.push)

    shape = repositories_mounted_twice(
        make,
        urc,
        create_feature_refused_main_only,
        {
            path: content
            for path, content in MOUNTED_TWICE_ON_MAIN.items()
            if not path.startswith("conflicting/")
        },
    )
    refused = shape.linked["conflicting"]
    main_only = shape.linked["main-only"]
    before = shape.pins(urc)
    del provider.grants[refused.get_id()]
    denied = client_with_own_token_store(
        exchange_env, new_lore_repo, scratch_dir, "denied-auth-store"
    )
    Path(denied.path).mkdir()
    denied.run(
        ["repository", "clone", urc.remote_path, denied.path, "--branch", "feature"]
    )
    refused_partition = exchange_env.template.replace("{id}", refused.get_id())
    provider.reset_requests()

    denied.branch_merge_start("main", message="Merge main")

    asked = sum(
        request.form[exchange_env.carrier] == refused_partition
        for request in exchanges(provider)
    )
    assert asked == 1
    denied.push()
    provider.grants[refused.get_id()] = GRANTED
    merged = urc.clone(branch="feature")
    pins = shape.pins(merged)
    assert pins["conflicting"] == before["conflicting"]
    assert pins["one-mount"] != before["one-mount"]
    assert len(pins["one-mount"]) == 1
    assert pins["main-only"] == {main_only.branch_info("main").remote_latest}
    assert remote_branch_ids(main_only, "feature") == []
    assert_mounted_twice_merged(merged, ("one-mount", "main-only"))
    assert_link_holds(merged, "conflicting/a", {"d.txt": "feature\n"})
    assert_link_holds(
        merged, "conflicting/b", {"d.txt": "base\n", "feature.txt": "feature\n"}
    )


# Archive


@pytest.mark.smoke
def test_archiving_a_branch_made_without_access_with_its_links_skips_the_repository_without_it(
    exchange_env, make_repo
):
    """Archiving the branch with its links archives it in the linked repository that holds it, and
    succeeds where the refused repository never got it."""
    made = branch_made_without_access(exchange_env, make_repo)
    owner = made.clone_with_access(branch="main")

    output = owner.branch_archive("feature", include_links=True, json=True)

    complete = parse_complete_json(output)
    assert complete is not None and complete["status"] == 0, output
    assert "feature" not in remote_branches_by_name(made.readable)
    assert sorted(remote_branches_by_name(made.restricted)) == ["main"]


# Nested links

NESTED = "vendor/outer/inner"


def nested_branch_made_without_access(
    exchange_env, make_repo, refuse: str
) -> tuple[Caller, Lore, Lore, str]:
    """`feature` made and pushed by a caller from a parent linking `outer` at `vendor/outer`,
    which links `inner` at `inner`, refused the repository `refuse` names, "outer" or "inner".
    Returns the caller, outer, inner and the parent's main latest."""
    parent, parent_id = created_repository(exchange_env, make_repo)
    outer, outer_id = created_repository(exchange_env, make_repo)
    inner, inner_id = created_repository(exchange_env, make_repo)
    for repo in (parent, outer, inner):
        seed_commit_and_push(repo)
    outer.link_add("inner", inner_id, "/")
    outer.commit("Link inner")
    outer.push()
    parent.link_add("vendor/outer", outer_id, "/")
    parent.commit("Link outer")
    parent.push()
    granted = inner_id if refuse == "outer" else outer_id
    caller = Caller(parent, granting_token(exchange_env.provider, [parent_id, granted]))
    main_latest = parent.branch_info().local_latest

    caller.run(parent.branch_create, "feature")
    caller.run(parent.push)

    return caller, outer, inner, main_latest


@pytest.mark.smoke
@pytest.mark.parametrize("scoped", [False, True], ids=["commit", "commit-link"])
@pytest.mark.parametrize("refuse", ["outer", "inner"])
def test_a_commit_through_a_nested_link_on_a_branch_made_without_access_lands_on_it_at_each_level(
    exchange_env, make_repo, refuse, scoped
):
    """On a branch made by a caller refused the outer or the inner linked repository, which stores
    no revision in the parent, a commit through the nested link, of the whole parent or of the link
    alone, lands on the branch in both linked repositories, under the parent's branch id, and
    leaves main there where it was."""
    caller, outer, inner, main_latest = nested_branch_made_without_access(
        exchange_env, make_repo, refuse
    )
    assert caller.instance.branch_info().local_latest == main_latest
    mains = {repo.get_id(): latest_of(repo, "main") for repo in (outer, inner)}
    owner = caller.instance.clone(branch="feature")

    if scoped:
        owner.write_files({f"{NESTED}/feature.txt": "on feature\n"})
        owner.stage(f"{NESTED}/feature.txt")
        owner.commit("Edit through the nested link", link=NESTED)
    else:
        commit_through_mount(owner, {"feature.txt": "on feature\n"}, NESTED)
    owner.push()

    feature_id = owner.branch_info().id
    for repo in (outer, inner):
        branches = remote_branches_by_name(repo)
        assert branches["feature"]["id"] == feature_id
        assert branches["main"]["latest"] == mains[repo.get_id()]
    assert inner.clone(branch="feature").read_files()["feature.txt"] == "on feature\n"


@pytest.mark.smoke
def test_a_branch_create_refused_a_nested_repository_stores_no_revision_in_the_outer_one(
    exchange_env, make_repo
):
    """A branch create refused the repository linked inside a readable one makes the branch in the
    readable one at its pin, with no revision repinning the nested link there or in the
    parent."""
    caller, outer, inner, main_latest = nested_branch_made_without_access(
        exchange_env, make_repo, "inner"
    )

    assert caller.instance.branch_info().local_latest == main_latest
    assert latest_of(outer, "feature") == latest_of(outer, "main")
    assert remote_branch_ids(inner, "feature") == []


@pytest.mark.smoke
def test_link_update_of_a_nested_link_whose_holder_lacks_the_branch_takes_main_there(
    exchange_env, make_repo
):
    """On a branch made by a caller refused the outer repository, which neither linked repository
    holds, `link update` of the nested link takes the latest of main in the inner one, keeps the
    link following, and its commit makes the branch in the outer repository alone."""
    caller, outer, inner, _ = nested_branch_made_without_access(
        exchange_env, make_repo, "outer"
    )
    moved = push_revision(inner, "Move main", {"main.txt": "on main\n"})
    owner = caller.instance.clone(branch="feature")

    update_link(owner, NESTED)

    assert links_by_path(owner)[NESTED] == (True, moved)
    assert_link_holds(owner, NESTED, {**SEED, "main.txt": "on main\n"})
    assert sorted(remote_branches_by_name(outer)) == ["feature", "main"]
    assert sorted(remote_branches_by_name(inner)) == ["main"]


# A pin of another repository


@pytest.mark.smoke
def test_link_update_refuses_a_pin_of_a_repository_the_caller_is_refused(
    exchange_env, make_repo
):
    """A caller refused one linked repository, pinning another link to a revision of it, is
    refused as for any revision that is not the linked repository's, and nothing changes."""
    caller, _readable, restricted = links_by_a_caller_refused(exchange_env, make_repo)
    before = files_and_links(caller.instance)

    with pytest.raises(LoreException) as refused:
        caller.run(
            caller.instance.link_update,
            READABLE,
            pin=restricted.branch_info().local_latest,
        )

    assert_refused_as_not_linked(caller.instance, refused, before)


@pytest.mark.smoke
def test_link_update_to_its_own_pin_by_a_caller_refused_is_refused_as_unauthorized(
    exchange_env, make_repo
):
    """A caller refused the linked repository, pinning the link at the revision it pins already,
    is refused as unauthorized, and nothing changes."""
    caller, _readable, _restricted = links_by_a_caller_refused(exchange_env, make_repo)
    before = files_and_links(caller.instance)

    with pytest.raises(LoreException) as refused:
        caller.run(
            caller.instance.link_update,
            RESTRICTED,
            pin=link_pin_at(caller.instance, RESTRICTED),
        )

    assert refused.value.returncode in (NOT_AUTHENTICATED, NOT_AUTHORIZED), (
        refused.value
    )
    assert files_and_links(caller.instance) == before
    assert_nothing_staged(caller.instance)


@pytest.mark.smoke
def test_unstage_of_link_adds_by_a_caller_refused_one_discards_both(exchange_env, make_repo):
    """A caller refused one of two linked repositories, unstaging links added in a new folder,
    discards both: the parent holds only its own file, and a link can be added again."""
    caller, readable, _restricted = links_by_a_caller_refused(
        exchange_env, make_repo, commit=False
    )
    parent = caller.instance

    caller.run(parent.unstage, ".")

    assert working_tree_files(parent, directories=True) == ["seed.txt"]
    caller.run(parent.link_add, READABLE, readable.get_id(), "/")
    assert registered_links(parent) == {READABLE: readable.get_id()}


# Merges by a caller the linked repository refuses

# The tests below are an xdist group of their own, `link_branch_denied` and `merges` joined, so
# that xdist can run them on another worker beside the tests above; they depend on no state the
# tests above leave.
MERGES = pytest.mark.xdist_group("merges")

MOUNTS = LINKS_TO_ONE_REPOSITORY["subtrees"]
FIRST, SECOND = MOUNTS


@dataclass
class RefusedMerge:
    """`parent`, linking `linked`, with `feature` and main pushed with every grant, and the pin
    each branch moved the mounts to, by branch."""

    exchange_env: object
    parent: Lore
    linked: Lore
    linked_id: str
    pins: dict[str, str]
    readable: bool = False

    def refuse(self, new_lore_repo, scratch_dir, view: list[str] | None = None) -> Lore:
        """A fresh clone of the parent's main, by a login the linked repository refuses from then
        on, narrowed to `view` where given."""
        del self.exchange_env.provider.grants[self.linked_id]
        denied = clone_with_own_token_store(
            self.exchange_env,
            new_lore_repo,
            scratch_dir,
            f"denied-auth-store-{self.linked_id}",
            self.parent,
        )
        if view:
            denied.sync(view=view_file(scratch_dir, "narrow", view))
        return denied

    def grant(self):
        self.exchange_env.provider.grants[self.linked_id] = GRANTED

    @property
    def hidden(self) -> tuple[str, ...]:
        """What a refusal must not name: the repository and its mounts."""
        return (self.linked_id, *MOUNTS)

    def pinned_with_access(self) -> str:
        """The pin both mounts hold in a fresh clone of the parent's main with every grant."""
        self.grant()
        return assert_pinned_alike(self.parent.clone(branch="main"))


def move_the_pin(merge: RefusedMerge, how: str, content: str):
    """Moves the pin of every mount of the linked repository on the parent's branch to a new
    revision holding `<content>.txt`, `how` says: `work` commits through the mount, `pin` and
    `fixed` pin the link to a revision pushed to the linked repository. Pushes, and records the pin
    under the branch's name."""
    if how == "work":
        for mount in (FIRST, "readable") if merge.readable else (FIRST,):
            commit_through_mount(
                merge.parent, {f"{content}.txt": f"{content}\n"}, mount
            )
        merge.parent.push()
    else:
        pin = push_revision(merge.linked, content, {f"a/{content}.txt": f"{content}\n"})
        update_link(merge.parent, FIRST, pin=pin)
    merge.pins[merge.parent.branch_info().name] = link_pin_at(merge.parent, FIRST)


def refused_merge(
    exchange_env,
    make_repo,
    how: str,
    moved: tuple[str, ...] = ("feature", "main"),
    mounts: tuple[str, ...] = MOUNTS,
    readable_id: str | None = None,
) -> RefusedMerge:
    """The parent linking `mounts`, with branching disabled where `how` is `fixed`, and `readable`
    to `readable_id` where given, with a file added on `feature`, the pin moved `how` on each branch
    `moved` names, and a file added on main where main leaves the pin."""
    linked, linked_id = created_repository(exchange_env, make_repo)
    linked.write_commit_push("seed", {"a/d.txt": "one\n", "b/d.txt": "one\n"})
    parent, _ = created_repository(exchange_env, make_repo)
    seed_commit_and_push(parent)
    for mount in mounts:
        parent.link_add(
            mount, linked_id, mount.rsplit("/", 1)[1], disable_branching=how == "fixed"
        )
    if readable_id:
        parent.link_add("readable", readable_id, "/")
    parent.commit("Link the mounts")
    parent.push()
    merge = RefusedMerge(
        exchange_env,
        parent,
        linked,
        linked_id,
        {"base": link_pin_at(parent, mounts[0])},
        readable=readable_id is not None,
    )
    parent.branch_create("feature")
    commit_a_file(parent, "feature.txt", "feature\n")
    parent.push()
    if "feature" in moved:
        move_the_pin(merge, how, "feature")
    parent.branch_switch("main")
    if "main" in moved:
        move_the_pin(merge, how, "main")
    else:
        commit_a_file(parent, "main.txt", "main\n")
        parent.push()
    return merge


def landed_row(repo: Lore, link_path: str) -> tuple:
    """The repository, pin, flags, mounted subtree and following of the link at `link_path`."""
    entry = link_entry(repo, link_path)
    return tuple(
        entry[key] for key in ("link", "revision", "flags", "sourcePath", "tracking")
    )


def assert_refused_unnamed(repo: Lore, hidden: tuple[str, ...], merge=None):
    """Merging `feature` into `repo`, through `merge` where given, is refused for its permissions,
    naming none of `hidden`, and leaves `repo` as it was, with no merge pending."""
    files, revision = repo.read_files(), current_revision(repo)

    with pytest.raises(LoreException) as refused:
        (
            merge
            or (lambda: repo.branch_merge_start("feature", message="Merge feature"))
        )()

    assert refused.value.returncode == NOT_AUTHORIZED
    shown = str(refused.value)
    assert [name for name in hidden if name in shown] == []
    assert not has_pending_merge(repo)
    assert (repo.read_files(), current_revision(repo)) == (files, revision)


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("how", ["work", "pin", "fixed"])
def test_a_merge_refused_a_repository_both_branches_moved_is_refused_unnamed_and_merges_with_access(
    exchange_env, make_repo, new_lore_repo, scratch_dir, how
):
    """A merge by a caller the linked repository refuses, where both branches moved the pin of its
    two mounts, is refused before anything is staged, naming nothing. Where both moved it by work, a
    merge by a caller who reads the repository then merges both branches' work there."""
    merge = refused_merge(exchange_env, make_repo, how)
    denied = merge.refuse(new_lore_repo, scratch_dir)

    assert_refused_unnamed(denied, merge.hidden)

    if how == "work":
        merge.grant()
        merge.parent.branch_merge_start("feature", message="Merge feature")
        merge.parent.push()
        files = merge.parent.clone(branch="main").read_files()
        assert [files[f"{FIRST}/{side}.txt"] for side in ("feature", "main")] == [
            "feature\n",
            "main\n",
        ]


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("mounts", [(FIRST,), MOUNTS], ids=["one-mount", "two-mounts"])
@pytest.mark.parametrize("how", ["work", "fixed"])
def test_a_merge_refused_a_repository_only_the_merged_branch_moved_takes_its_pin(
    exchange_env, make_repo, new_lore_repo, scratch_dir, how, mounts
):
    """A merge by a caller the linked repository refuses, where only the merged branch moved its
    pin, takes that pin at every mount."""
    merge = refused_merge(
        exchange_env, make_repo, how, moved=("feature",), mounts=mounts
    )
    denied = merge.refuse(new_lore_repo, scratch_dir)

    denied.branch_merge_start("feature", message="Merge feature")
    denied.push()

    merge.grant()
    clone = merge.parent.clone(branch="main")
    assert {link_pin_at(clone, mount) for mount in mounts} == {merge.pins["feature"]}
    assert clone.read_files()["feature.txt"] == "feature\n"


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("how", ["work", "fixed"])
def test_a_merge_refused_a_repository_only_the_current_branch_moved_keeps_its_pin(
    exchange_env, make_repo, new_lore_repo, scratch_dir, how
):
    """A merge by a caller the linked repository refuses, where only the current branch moved its
    pin, keeps that pin."""
    merge = refused_merge(exchange_env, make_repo, how, moved=("main",))
    denied = merge.refuse(new_lore_repo, scratch_dir)

    denied.branch_merge_start("feature", message="Merge feature")
    denied.push()

    assert merge.pinned_with_access() == merge.pins["main"]
    assert merge.parent.clone(branch="main").read_files()["feature.txt"] == "feature\n"


@MERGES
@pytest.mark.smoke
def test_a_merge_refused_a_repository_it_moves_away_from_a_mount_only_this_branch_has_is_refused(
    exchange_env, make_repo, new_lore_repo, scratch_dir
):
    """A merge by a caller the linked repository refuses, of a branch that moved the pin of the
    repository, is refused where this branch added a mount of it the merged branch lacks, as moving
    that mount reads the repository."""
    merge = refused_merge(
        exchange_env, make_repo, "fixed", moved=("feature",), mounts=(FIRST,)
    )
    merge.parent.link_add(SECOND, merge.linked_id, "b", disable_branching=True)
    merge.parent.commit("Link the second mount")
    merge.parent.push()
    denied = merge.refuse(new_lore_repo, scratch_dir)

    assert_refused_unnamed(denied, merge.hidden)


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("moved", [(), ("feature",)], ids=["pin-kept", "pin-moved"])
def test_a_merge_refused_a_repository_takes_a_link_to_it_the_merged_branch_adds(
    exchange_env, make_repo, new_lore_repo, scratch_dir, moved
):
    """A merge by a caller the linked repository refuses, of a branch that adds a link to it, takes
    the link's row and pin as the merged branch holds them, beside the pin it moved the repository's
    other link to, which the commit records."""
    merge = refused_merge(exchange_env, make_repo, "work", moved=moved, mounts=(FIRST,))
    merge.parent.branch_switch("feature")
    merge.parent.link_add(SECOND, merge.linked_id, "b")
    merge.parent.commit("Link the second mount")
    merge.parent.push()
    added = landed_row(merge.parent, SECOND)
    merge.parent.branch_switch("main")
    denied = merge.refuse(new_lore_repo, scratch_dir)

    denied.branch_merge_start("feature", message="Merge feature")
    denied.push()

    merge.grant()
    clone = merge.parent.clone(branch="main")
    assert landed_row(clone, SECOND) == added
    assert assert_pinned_alike(clone) == added[1]


@MERGES
@pytest.mark.smoke
def test_a_merge_refused_one_repository_both_branches_moved_stages_no_readable_link_either(
    exchange_env, make_repo, new_lore_repo, scratch_dir
):
    """A merge by a caller one of two linked repositories refuses, where both branches moved both
    links, is refused, naming nothing, and stages the readable link's merge no more than the rest."""
    readable, readable_id = created_repository(exchange_env, make_repo)
    readable.write_commit_push("seed", {"r.txt": "one\n"})
    merge = refused_merge(
        exchange_env, make_repo, "work", mounts=(FIRST,), readable_id=readable_id
    )
    denied = merge.refuse(new_lore_repo, scratch_dir)

    assert_refused_unnamed(denied, merge.hidden)


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("remover", ["main", "feature"])
def test_a_merge_refused_a_repository_one_branch_unlinks_and_the_other_moved_is_refused(
    exchange_env, make_repo, new_lore_repo, scratch_dir, remover
):
    """A merge by a caller the linked repository refuses, where one branch removed the link to it
    and the other moved its pin, is refused before anything is staged, naming nothing."""
    mover = "feature" if remover == "main" else "main"
    merge = refused_merge(
        exchange_env, make_repo, "work", moved=(mover,), mounts=(FIRST,)
    )
    merge.parent.branch_switch(remover)
    remove_link(merge.parent, FIRST)
    merge.parent.branch_switch("main")
    denied = merge.refuse(new_lore_repo, scratch_dir)

    assert_refused_unnamed(denied, merge.hidden)


@MERGES
@pytest.mark.smoke
def test_a_merge_refused_a_repository_it_moved_is_refused_where_the_merged_branch_adds_a_link_at_the_old_pin(
    exchange_env, make_repo, new_lore_repo, scratch_dir
):
    """A merge by a caller the linked repository refuses, of a branch that adds a link to it at the
    pin this branch moved away from, is refused, as landing it at this branch's pin reads the
    repository."""
    merge = refused_merge(
        exchange_env, make_repo, "work", moved=("main",), mounts=(FIRST,)
    )
    merge.parent.branch_switch("feature")
    merge.parent.link_add(SECOND, merge.linked_id, "b")
    merge.parent.commit("Link the second mount")
    merge.parent.push()
    merge.parent.branch_switch("main")
    denied = merge.refuse(new_lore_repo, scratch_dir)

    assert_refused_unnamed(denied, merge.hidden)


@MERGES
@pytest.mark.smoke
def test_a_merge_refused_a_repository_takes_the_mount_only_the_merged_branch_moved(
    exchange_env, make_repo, new_lore_repo, scratch_dir
):
    """A merge by a caller the linked repository refuses, where only the merged branch mounted
    another folder of it at the same pin, takes that mount."""
    merge = refused_merge(exchange_env, make_repo, "fixed", moved=(), mounts=(FIRST,))
    merge.parent.branch_switch("feature")
    remount(
        merge.parent,
        FIRST,
        merge.linked_id,
        "b",
        pin=merge.pins["base"],
        disable_branching=True,
    )
    remounted = landed_row(merge.parent, FIRST)
    merge.parent.branch_switch("main")
    denied = merge.refuse(new_lore_repo, scratch_dir)

    denied.branch_merge_start("feature", message="Merge feature")
    denied.push()

    merge.grant()
    assert landed_row(merge.parent.clone(branch="main"), FIRST) == remounted


@MERGES
@pytest.mark.smoke
def test_a_merge_into_by_a_caller_the_repository_refuses_takes_the_pin_the_branch_moved(
    exchange_env, make_repo, new_lore_repo, scratch_dir
):
    """`merge into` main, by a caller the linked repository refuses, of a branch that moved the pin
    and holds main merged in, takes that pin."""
    merge = refused_merge(
        exchange_env, make_repo, "work", moved=("feature",), mounts=(FIRST,)
    )
    merge.parent.branch_switch("feature")
    merge.parent.branch_merge_start("main", message="Merge main")
    merge.parent.push()
    merge.parent.branch_switch("main")
    denied = merge.refuse(new_lore_repo, scratch_dir)
    denied.branch_switch("feature")

    denied.branch_merge_into("main", message="Merge feature into main")
    denied.branch_switch("main")
    denied.push()

    merge.grant()
    clone = merge.parent.clone(branch="main")
    assert link_pin_at(clone, FIRST) == merge.pins["feature"]
    assert clone.read_files()["feature.txt"] == "feature\n"


@MERGES
@pytest.mark.smoke
def test_a_merge_refused_a_nested_repository_both_branches_moved_is_refused_before_the_outer_merge(
    exchange_env, make_repo
):
    """A merge by a caller the inner of two nested linked repositories refuses, where both branches
    committed through the nested link, is refused naming nothing, before it merges the outer
    repository or stages anything."""
    caller, outer, inner, _ = nested_branch_made_without_access(
        exchange_env, make_repo, "inner"
    )
    parent = caller.instance
    feature = parent.clone(branch="feature")
    commit_through_mount(feature, {"feature.txt": "feature\n"}, NESTED)
    feature.push()
    parent.branch_switch("main")
    commit_through_mount(parent, {"main.txt": "main\n"}, NESTED)
    parent.push()
    outer_main = latest_of(outer, "main")

    assert_refused_unnamed(
        parent,
        (inner.get_id(), NESTED),
        lambda: caller.run(
            parent.branch_merge_start, "feature", message="Merge feature"
        ),
    )
    assert latest_of(outer, "main") == outer_main


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("inner_granted", [True, False], ids=["granted", "refused"])
def test_a_mount_conflict_inside_a_linked_repository_holds_where_the_caller_reads_the_link(
    exchange_env, make_repo, new_lore_repo, scratch_dir, inner_granted
):
    """A merge that conflicts inside the linked repository at `vendor/outer`, where `feature`
    replaced its folder `shared/` with a fixed link to `inner` and `main` changed the folder,
    holds the conflict at the mount where the caller reads `inner`, and is refused naming
    nothing, before anything is staged, where it cannot."""
    parent, parent_id = created_repository(exchange_env, make_repo)
    outer, outer_id = created_repository(exchange_env, make_repo)
    inner, inner_id = created_repository(exchange_env, make_repo)
    seed_commit_and_push(parent)
    seed_commit_and_push(inner)
    outer.write_commit_push("seed", {"shared/a.txt": "a\n"})
    parent.link_add("vendor/outer", outer_id, "/")
    parent.commit("Link outer")
    parent.push()
    parent.branch_create("feature")
    mount = "vendor/outer/shared"
    parent.rmtree(mount)
    parent.stage(mount, scan=True)
    parent.link_add(mount, inner_id, "/", disable_branching=True)
    parent.commit("Link shared/ in outer")
    parent.push()
    parent.branch_switch("main")
    parent.write_commit_push(
        "Change shared/ in outer", {f"{mount}/a.txt": "a changed\n"}
    )
    if not inner_granted:
        del exchange_env.provider.grants[inner_id]
    caller = clone_with_own_token_store(
        exchange_env, new_lore_repo, scratch_dir, "caller-auth-store", parent
    )

    if inner_granted:
        caller.branch_merge_start("feature", message="Merge feature", check=False)
        assert caller.unresolved_paths() == {mount}
    else:
        assert_refused_unnamed(caller, (inner_id, mount))


# Commit after a sync


@MERGES
@pytest.mark.smoke
def test_a_caller_refused_other_links_commits_through_a_readable_link_after_a_sync_moved_its_pin(
    exchange_env, make_repo, scratch_dir
):
    """A caller refused two of three linked repositories, one of them outside its view, commits
    through the readable link after a sync moved its pin ahead of the caller's latest of the
    linked branch, which another instance pushed onto, and pushes, leaving the refused links and
    their repositories where they were."""
    parent, parent_id = created_repository(exchange_env, make_repo)
    readable, readable_id = created_repository(exchange_env, make_repo)
    restricted, restricted_id = created_repository(exchange_env, make_repo)
    outside, outside_id = created_repository(exchange_env, make_repo)
    for repo in (parent, readable, restricted, outside):
        seed_commit_and_push(repo)
    for mount, repo_id in (
        (READABLE, readable_id),
        (RESTRICTED, restricted_id),
        (OUTSIDE, outside_id),
    ):
        parent.link_add(mount, repo_id, "/")
    parent.commit("Link three repositories")
    parent.push()
    caller = Caller(
        parent, granting_token(exchange_env.provider, [parent_id, readable_id])
    )
    caller.run(parent.sync, view=view_file(scratch_dir, "caller", [f"/{OUTSIDE}/"]))
    refused_pins = {
        mount: links_by_path(parent)[mount][1] for mount in (RESTRICTED, OUTSIDE)
    }
    mains = {repo.get_id(): latest_of(repo, "main") for repo in (restricted, outside)}
    parent.write_files({f"{READABLE}/caller.txt": "caller\n"})
    caller.run(parent.stage, f"{READABLE}/caller.txt")
    caller.run(parent.commit, "Edit through the readable link")
    caller.run(parent.push)
    other = parent.clone()
    commit_through_mount(other, {"other.txt": "other\n"}, READABLE)
    other_rev = link_pin_at(other, READABLE)
    other.push()
    caller.run(parent.sync)

    parent.write_files({f"{READABLE}/after.txt": "after\n"})
    caller.run(parent.stage, f"{READABLE}/after.txt")
    caller.run(parent.commit, "Edit through the readable link again")
    caller.run(parent.push)

    readable.sync()
    assert readable.revision_history()[-2].signature == other_rev
    assert latest_of(readable, "main") == link_pin_at(parent, READABLE)
    links = links_by_path(parent)
    assert {mount: links[mount][1] for mount in refused_pins} == refused_pins
    assert {
        repo.get_id(): latest_of(repo, "main") for repo in (restricted, outside)
    } == mains


# Merges of deletes through links by a caller refused one of them


def deletes_through_links_beside_a_refused_one(
    exchange_env, make_repo, shape: str
) -> tuple[Caller, str, str, dict[str, str]]:
    """A parent holding `f00.txt` to `f11.txt`, with `feature` committing a file, and main
    deleting a file at the top of each mount: of `RESTRICTED` beside `READABLE` for `beside`, of
    `RESTRICTED` alone for `alone`, and for `nested`, of `vendor/outer`, linking the restricted
    repository at `inner`, and of `NESTED`. Returns the caller, refused the restricted repository
    and granted the rest, on `feature`, the restricted repository's ID and mount, and the files
    `feature` holds with main's deletes."""
    restricted, restricted_id = created_repository(exchange_env, make_repo)
    restricted.write_commit_push("seed", {"lib/x.txt": "x\n", "lib/y.txt": "y\n"})
    parent, parent_id = created_repository(exchange_env, make_repo)
    parent.write_commit_push("seed", {f"f{i:02}.txt": f"f{i:02}\n" for i in range(12)})
    granted = [parent_id]
    if shape == "nested":
        outer, outer_id = created_repository(exchange_env, make_repo)
        outer.write_commit_push("seed", {f"b{i:02}.txt": f"b{i:02}\n" for i in range(12)})
        outer.link_add("inner", restricted_id, "lib")
        outer.commit("Link inner")
        outer.push()
        parent.link_add("vendor/outer", outer_id, "/")
        granted.append(outer_id)
        refused_mount = NESTED
        deleted = ["vendor/outer/b05.txt", f"{NESTED}/y.txt"]
    else:
        if shape == "beside":
            readable, readable_id = created_repository(exchange_env, make_repo)
            readable.write_commit_push("seed", {"lib/a.txt": "a\n", "lib/b.txt": "b\n"})
            parent.link_add(READABLE, readable_id, "lib")
            granted.append(readable_id)
        parent.link_add(RESTRICTED, restricted_id, "lib")
        refused_mount = RESTRICTED
        deleted = [f"{RESTRICTED}/y.txt"]
        if shape == "beside":
            deleted.append(f"{READABLE}/b.txt")
    parent.commit("Link the repositories")
    parent.push()
    parent.branch_create("feature")
    commit_a_file(parent, "feature.txt", "feature\n")
    parent.push()
    parent.branch_switch("main")
    for path in deleted:
        parent.remove_file(path)
    parent.stage(deleted, scan=True)
    parent.commit("Delete through the links")
    parent.push()
    parent.branch_switch("feature")
    merged = {
        path: content
        for path, content in parent.read_files().items()
        if path not in deleted
    }
    caller = Caller(parent, granting_token(exchange_env.provider, granted))
    return caller, restricted_id, refused_mount, merged


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("shape", ["beside", "alone", "nested"])
def test_a_merge_by_a_caller_refused_a_link_takes_its_pin_and_the_readable_deletes_alone(
    exchange_env, make_repo, shape
):
    """A merge of main, which deleted a file at the top of each mount, by a caller refused one of
    the linked repositories, carries the refused link's pin, merges the readable links' deletes,
    keeps every parent file, and names neither the refused repository nor its mount."""
    caller, restricted_id, refused_mount, merged = deletes_through_links_beside_a_refused_one(
        exchange_env, make_repo, shape
    )
    parent = caller.instance
    main_pin = link_pin_at(parent.clone(branch="main"), refused_mount)

    shown = caller.run(parent.branch_merge_start, "main", message="Merge main")
    shown += caller.run(parent.push)

    assert [name for name in (restricted_id, refused_mount) if name in shown] == []
    fresh = parent.clone(branch="feature")
    assert link_pin_at(fresh, refused_mount) == main_pin
    assert fresh.read_files() == merged


# Merges where nothing reads the refused repository before the refusal

LIB = "vendor/lib"


def link_added_on_both(parent, branch, linked_id, pins):
    if branch != "base":
        pin = pins[0] if branch == "feature" else pins[1]
        parent.link_add(LIB, linked_id, "/", pin=pin, disable_branching=True)
        parent.commit("Link lib")
        parent.push()


def folder_replaced_by_a_fixed_link(main_deletes: bool):
    """A change where `feature` replaces the folder at `LIB` with a fixed link and main changes
    or deletes the folder."""

    def change(parent, branch, linked_id, pins):
        if branch == "base":
            parent.write_commit_push("Add lib/", {f"{LIB}/one.txt": "one\n"})
        elif branch == "feature":
            parent.rmtree(LIB)
            parent.stage(LIB, scan=True)
            parent.link_add(LIB, linked_id, "/", pin=pins[0], disable_branching=True)
            parent.commit("Link lib")
            parent.push()
        elif main_deletes:
            parent.rmtree(LIB)
            parent.stage(LIB, scan=True)
            parent.commit("Delete lib/")
            parent.push()
        else:
            parent.write_commit_push("Change lib/", {f"{LIB}/one.txt": "changed\n"})

    return change


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize(
    ("change", "merged_branch", "refuse_lib"),
    [
        (link_added_on_both, "feature", True),
        (folder_replaced_by_a_fixed_link(main_deletes=False), "feature", True),
        (folder_replaced_by_a_fixed_link(main_deletes=False), "main", True),
        (folder_replaced_by_a_fixed_link(main_deletes=True), "feature", True),
        (folder_replaced_by_a_fixed_link(main_deletes=True), "feature", False),
    ],
    ids=["added-on-both", "folder-changed", "folder-changed-into-link", "folder-deleted", "other-refused"],
)
def test_a_merge_of_a_link_both_branches_changed_is_refused_where_the_caller_cannot_read_it(
    exchange_env, make_repo, new_lore_repo, scratch_dir, change, merged_branch, refuse_lib
):
    """A merge where both branches changed what stands at `LIB`, a fixed link on at least one,
    is refused naming nothing by a caller the linked repository refuses, though nothing else in
    the merge reads it, and conflicts at `LIB` where the caller is refused only another one."""
    linked, linked_id = created_repository(exchange_env, make_repo)
    pins = [
        push_revision(linked, name, {f"{name}.txt": f"{name}\n"}) for name in ("one", "two")
    ]
    other, other_id = created_repository(exchange_env, make_repo)
    seed_commit_and_push(other)
    parent, _ = created_repository(exchange_env, make_repo)
    seed_commit_and_push(parent)
    parent.link_add("vendor/other", other_id, "/", disable_branching=True)
    parent.commit("Link other")
    parent.push()
    change(parent, "base", linked_id, pins)
    parent.branch_create("feature")
    change(parent, "feature", linked_id, pins)
    parent.branch_switch("main")
    change(parent, "main", linked_id, pins)
    del exchange_env.provider.grants[linked_id if refuse_lib else other_id]
    denied = clone_with_own_token_store(
        exchange_env, new_lore_repo, scratch_dir, "denied-auth-store", parent
    )
    if merged_branch == "main":
        denied.branch_switch("feature")

    def merge(check=True):
        return denied.branch_merge_start(merged_branch, message="Merge", check=check)

    if refuse_lib:
        assert_refused_unnamed(denied, (linked_id, LIB), merge)
    else:
        merge(check=False)
        assert denied.unresolved_paths() == {LIB}


# Reset


@MERGES
@pytest.mark.smoke
def test_a_reset_by_a_caller_refused_a_link_settles_the_readable_one_naming_nothing_it_cannot(
    exchange_env, make_repo
):
    """A reset of the root by a caller refused one of two linked repositories, over an edit staged
    in the readable link and a pin a merge carried into the refused one, refuses the edit, naming
    it alone, and once it is unstaged restores it and puts the committed pins back, counting the
    file, the root and the readable link, and naming neither the refused mount nor its
    repository."""
    caller, _, restricted = links_by_a_caller_refused(exchange_env, make_repo)
    parent = caller.instance
    links = link_entries(parent)
    owner = parent.clone()
    owner.branch_create("feature")
    commit_through_mount(owner, {"feature.txt": "feature\n"}, RESTRICTED)
    owner.push()
    carried = link_pin_at(owner, RESTRICTED)
    owner.branch_switch("main")
    caller.run(parent.branch_merge_start, "feature", no_commit=True)
    assert link_pin_at(parent, RESTRICTED) == carried
    files = parent.read_files()
    edited = f"{READABLE}/seed.txt"
    parent.write_files({edited: "edit\n"})
    caller.run(parent.stage, edited)
    hidden = (RESTRICTED, restricted.get_id())

    with pytest.raises(ImproperArgumentsError) as refused:
        caller.run(parent.reset, ".", level="debug")
    assert refused.value.returncode == INVALID_ARGUMENTS
    assert names_path(str(refused.value), edited), refused.value
    assert_names_none_of(str(refused.value), hidden)
    caller.run(parent.unstage, edited)
    output = caller.run(parent.reset, ".", json=True, level="debug")

    assert_names_none_of(output, hidden)
    assert parent.read_files() == files
    assert parse_status_json(caller.run(parent.status, json=True)) == []
    assert link_entries(parent) == links
    [end] = parse_jsonl(output, "fileResetEnd")
    assert end["count"] == {
        "directoryResetCount": 2,
        "fileResetCount": 1,
        "directoryDeleteCount": 0,
        "fileDeleteCount": 0,
    }


@MERGES
@pytest.mark.smoke
@pytest.mark.parametrize("refuse", ["outer", "inner"])
def test_a_reset_by_a_caller_refused_a_nested_repository_clears_what_it_reads(
    exchange_env, make_repo, refuse
):
    """A reset of the root by a caller refused the inner of two nested linked repositories
    restores and unmarks an edit in the outer one and in the parent, and one refused the outer
    repository leaves both links alone, keeping every pin and naming neither the refused mount
    nor its repository."""
    caller, outer, inner, _ = nested_branch_made_without_access(
        exchange_env, make_repo, refuse
    )
    parent = caller.instance
    files = parent.read_files()
    links = link_entries(parent)
    marked = ["seed.txt"] + (["vendor/outer/seed.txt"] if refuse == "inner" else [])
    parent.write_files({path: "edit\n" for path in marked})
    caller.run(parent.dirty, marked)

    output = caller.run(parent.reset, ".", json=True, level="debug")

    hidden = (
        (NESTED, inner.get_id())
        if refuse == "inner"
        else ("vendor/outer", outer.get_id(), inner.get_id())
    )
    assert_names_none_of(output, hidden)
    assert parent.read_files() == files
    assert parse_status_json(caller.run(parent.status, json=True)) == []
    assert link_entries(parent) == links
