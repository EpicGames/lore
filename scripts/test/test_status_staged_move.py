# SPDX-FileCopyrightText: 2026 Khalid
# SPDX-License-Identifier: MIT
"""`status` lists a staged move once, and keeps it when a sibling delete is staged."""

import pytest

from lore import Lore


def write(repo: Lore, path: str, content: str):
    with repo.open_file(path, "w") as f:
        f.write(content)


def status_lines(repo: Lore) -> list[str]:
    output = repo.status(offline=True)
    return [" ".join(line.split()) for line in output.splitlines()]


@pytest.mark.smoke
@pytest.mark.parametrize("folder", ["Interface", "Interface/Views"])
def test_staged_move_out_of_renamed_folder(new_lore_repo, folder):
    repo: Lore = new_lore_repo()
    repo.make_dirs("UI")
    write(repo, "UI/menu.cs", "menu\n")
    write(repo, "UI/old.cs", "old\n")
    repo.stage("UI", offline=True)
    repo.commit("base", offline=True)

    if "/" in folder:
        repo.make_dirs("Interface")
    repo.move("UI", folder)
    repo.remove_file(f"{folder}/old.cs")
    repo.status(scan=True, offline=True)
    repo.file_stage_move("UI/menu.cs", f"{folder}/menu.cs", offline=True)

    move = f"V UI/menu.cs -> {folder}/menu.cs"

    def assert_listed_once():
        lines = status_lines(repo)
        assert move in lines, lines
        assert f"A {folder}/menu.cs" not in lines, lines

    assert_listed_once()
    repo.stage("UI/old.cs", scan=True, offline=True)
    assert_listed_once()
    assert "D UI/old.cs" in status_lines(repo)


@pytest.mark.smoke
def test_staged_rename_leaves_no_delete_of_the_new_path(new_lore_repo):
    repo: Lore = new_lore_repo()
    repo.make_dirs("d")
    write(repo, "d/a.txt", "a\n")
    write(repo, "d/b.txt", "b\n")
    repo.stage("d", offline=True)
    repo.commit("base", offline=True)

    repo.move("d/a.txt", "d/renamed.txt")
    repo.remove_file("d/b.txt")
    repo.status(scan=True, offline=True)
    repo.file_stage_move("d/a.txt", "d/renamed.txt", offline=True)
    repo.stage("d/b.txt", scan=True, offline=True)

    lines = status_lines(repo)
    assert "V d/a.txt -> d/renamed.txt" in lines, lines
    assert "D d/b.txt" in lines, lines
    assert "D d/renamed.txt" not in lines, lines
