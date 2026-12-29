# Node ID change stress suite

A stress suite for revisions whose nodes have other node IDs than in the revisions before them,
run by hand, not in CI. It runs on Linux.

A node ID is a node's slot in its revision tree's node blocks. Lore keeps a node's ID from the
revision that adds it until one deletes it, so code that reads a node in two trees can find it in
the second by its ID. A commit that moves nodes to other slots would break that: a merge, a diff, a
commit, the history weave, the delta and file history must then tie a node to its counterpart by
its file ID. The suite builds such revisions through a test point of the commit, which renumbers
the nodes it is told to, after the history weave and before the save, and checks every reader
against a model that tracks files by an identity of its own and never by node ID.

It looks for:

- **Wrong trees.** A committed or merged revision, or the working tree a merge leaves, holding
  other files, paths, contents or file IDs than the model, a revision holding two nodes with one
  file ID, or a file holding a file ID another file of the run took in an earlier revision, such as
  a re-added file given a deleted file's ID.
- **Wrong deltas.** A change recorded under the wrong node ID or with the wrong action, missing, or
  beside another entry for the same node, a deletion's node being the first parent's: a deletion
  under another ID than the first parent's, a move recorded as an add and a delete, a directory's
  move, add or deletion left out.
- **Wrong history.** A history pointer naming, in its revision, a node of another file ID or no
  node, or another revision than the last that changed the file on its line: on the first-parent
  line, the last before the revision; on a merge's second-parent line, for a file the merge or the
  merged branch's latest revision changed and that revision holds, the last on the merged
  branch's line, that revision included. A file the revision added pointing to a revision on
  either line, but a file a merge added from its second parent only on the first-parent line. A
  file history listing other revisions, paths or actions than the model.
- **Wrong diffs and merges.** A diff pairing moves wrongly, a merge reporting other conflicts than
  the model or losing an edit that should follow a rename.
- **Broken structure.** A revision tree breaking the node contract: chains, parents, names, free
  slots, the unused chain of blocks, a node a walk of the tree from its root meets twice, as a
  directory below itself.

## Parts

- `lore-revision/examples/renumber_stress/` is the harness, an example built with lore-revision's
  dev-dependencies, which turn on `test-util` and so the renumbering operation
  (`State::node_renumber`) and the commit's test point (`commit::test_util`). It has no feature of
  its own, so `cargo test` and `cargo clippy --all-targets` compile it, and only a run by hand
  runs it.
  - Each case lives in a directory of its own: a subject, a file or a directory holding two
    files, beside a neighbor file and a second directory. A step does one action to the subject
    (keep, add, delete, modify, move in its directory, move to the other directory, move and
    modify with the move staged first, and for a file, move and modify with the move marked dirty
    and not staged) and puts its node in one slot: the one it holds, another slot of its block, a
    slot of another block, or a slot of a block the commit adds; or, for a directory, puts its
    first file in another slot of its block, a slot of another block or a slot of a block the
    commit adds, so a file its directory's move carries takes a new ID, or puts the directory and
    then its first file each in a slot of another block in one commit. A step may also have the
    neighbor take the slot the subject's last renumbered node leaves, or after the subject's
    deletion a slot of its block the commit freed, a deleted subject's unless a neighbor
    renumbered before it left that block, so one ID names another file in the next revision.
  - `matrix` runs every case of the finite matrices, each batch of cases in one repository on a
    working tree, driven through the library's stage, commit, branch, merge and resolve:
    - **line**: every sequence of two steps of each subject, from a subject present and absent,
      on one branch. Each revision is checked as it is committed: its tree, its structure, its
      delta, its history pointers, its diff from its first parent, the staged tree's diff before
      it, directory changes included, and the history of every path it moved a file away from or
      deleted a file at. At the end, the diffs between every pair of revisions, and the history of
      every file of the cases: the subject's, the neighbor and the other directory's file. A diff
      that gives one change more than once is a `diff` violation.
    - **merge**: every pair of steps on two branches from one merge base, apart and, where both
      steps move the subject or both edit it, alike: to one path, or to one content. A pair the
      model merges with conflicts is resolved each way, as mine, as theirs, and by a plain
      resolve after a hand edit at the path the merge staged the conflict at; a pair with none,
      once. Each pair is merged into the target branch, into the source branch, and, for the pairs
      the model merges with no conflict, onto the target as the server's fast-forward merge does;
      and every pair of steps that renumber nothing is merged by a commit that renumbers the
      subject each way a step does. Each way of merging runs its cases twice: in its narrow run,
      cut into as few repositories as hold at most a thousand cases each, their sizes differing by
      one at most, so the merged branch's changes from the merge base number fewer than
      `SOURCE_FILTER_THRESHOLD` and no repository is a small remainder whose tree has too few
      blocks for a renumbering into another block; in its wide run, all of them in one repository
      with the merged branch adding `SOURCE_FILTER_THRESHOLD` files beside them, so its changes
      number that many or more. Each merge is counted by the merged branch's changes from the
      merge base in the harness's own diff, against `SOURCE_FILTER_THRESHOLD`, and each run
      promises its counter. Each merge is checked for its conflicts, the staged revision each
      resolve leaves, its revision, the working tree it leaves, the history of every file of its
      cases it holds and of every path it moved a file away from or deleted a file at. A merge
      that renumbered is followed by a revision that edits every file of the case, whose history
      is read through the merge's renumbered nodes. The fast-forward merge is stored without the
      commit, so its test point doesn't reach it and it renumbers nothing.
  - `scenarios` runs batches of random cases on fixed seeds; `campaign` runs batches on seeds
    drawn from its own until its time is up; `batch --seed S` runs one batch again; `self-check`
    checks that four of the harness's checks fire ([below](#the-harnesss-output)). A batch runs
    its cases on one line, and its pairs merged one way, drawn from its seed, with no files added
    beside them.
  - `--no-renumbering` runs only the cases whose steps change no node ID, which checks the model
    against what Lore does with none.
- `stress.py` builds the harness and runs its modes.

The model resolves a conflict as `lore branch merge resolve` does. A resolve to a side takes that
side's path and content, or deletes the file where that side deleted it. A plain resolve after a
hand edit at the path the merge staged the conflict at, the merged branch's path where that branch
holds the file and the current branch's where only it does, keeps the file at that path with the
edited content. Where both branches hold the same file, a resolve keeps that file's ID; where they
hold different files at the path, as two adds of one path, the current branch's file stays there,
with the content the resolve takes, and the merged branch's file ID is in no node of the revision;
and no resolve leaves two nodes with one file ID. A conflict any resolve leaves unresolved is a
`merge` violation, and is then resolved as the working tree holds it so the merge commits. After
each resolve call the suite checks the invariant every revision of Lore keeps, one node per file ID,
on the staged revision the resolve left, the conflicts not resolved yet left out. Of two files the
branches added at one path, the file that stays may point on the second-parent line to the merged
branch's file at that path, which the history weave pairs with it by path. A merge may record as
kept, with the modification flag or without it, a file whose state is the first parent's that both
branches moved to one path or edited to one content, or whose conflict it resolved to that state,
and that file's history may then list the merge once, as a keep at the file's path with no path
moved from. A merge records each directory it adds as added, and may record as added a directory it
brings in that neither the base nor the first parent holds: one a change it makes puts a file below,
or one at or below a directory a branch moved in; it may record a directory both branches moved
alike as kept, with the modification flag or without it, never as moved; any other directory above a
change it records at most as a commit does, as kept and unflagged. It may record a file whose
conflict a plain resolve settled with the modification flag or without it. It records a move a
resolve as theirs makes, of a file the current branch holds at another path than the merged branch,
with the modification flag where the merged branch's content differs from the current branch's: the
resolve moves the current branch's node of the file to the merged branch's path and stages that
content on it.

A commit records a file moved and edited as moved, without the modification flag where the harness
stages the move before the edit, as a staged move carries the edit, and with it where the harness
marks the move dirty without staging it and edits the file (`State::staged_edit_flags`).

Merges that reconcile divergent history need a remote, so the suite doesn't build one; the unit
tests cover the weave of a tree built on another revision than its first parent.

## Running

From the repository root, with `TMPDIR` on a volume Lore accepts as local and durable where the
system's temporary directory isn't one:

```sh
python3 scripts/renumber-stress/stress.py build
python3 scripts/renumber-stress/stress.py self-check             # the harness's self-checks
python3 scripts/renumber-stress/stress.py matrix                 # every case of both matrices
python3 scripts/renumber-stress/stress.py scenarios              # the fixed seeds
python3 scripts/renumber-stress/stress.py campaign --minutes 30
python3 scripts/renumber-stress/stress.py all --minutes 30       # matrix, scenarios and campaign
```

Useful options: `--jobs` (campaign processes at once, by default an eighth of `RUST_TEST_THREADS`, or
of the CPUs of the runner's affinity where that isn't set to a positive number, and at least one),
`--chunk` (seconds each campaign process runs), `--seed` (replays a campaign's draws of seeds; the
summary names it), `--no-renumbering` (passed on to every process, and refused with `build` and
`self-check`, which run no cases), `--process-timeout` (seconds a matrix or scenarios process, or a
campaign process past its chunk, may run: by default 4 hours, and 12 hours for the matrix's merge
part, which took over five hours on a shared 44-core machine) and `--results`.

`build` builds the harness in the `dev` profile, which unwinds on a panic, with plain cargo rather
than through `scripts/lore-crate-flags/cargo.py`, whose builds run CPU-bound code slower
([ADR-00077](../../docs/developing/decisions/00077-release-builds-for-development-compile-lore-s-crates-through-compiler-wrapper.md)).
The harness and the results are in the target directory `cargo metadata` reports. `build` writes no
results, and neither does `self-check`, which runs the harness's self-checks in the foreground;
every other mode's results go to `renumber-stress/results/<mode>-<time>-<pid>/` there: one log per
process with its command line, and `summary.txt` with every violation class and up to five of the
logs that found it, the count of shortfalls, the processes that failed, and the coverage counters
summed over the run. A process failed where it was killed past its time, exited with a code other
than 0 and 1, or exited 1 with no violation printed. `stress.py` exits non-zero when any process
found a violation or failed. Interrupted (Ctrl-C, or SIGTERM or SIGHUP), it kills every harness
process it started and exits; a killed harness process leaves its repositories in the temporary
directory.

## The harness's output

On stdout: `NOTE` lines naming each matrix part with its case count and each repository it starts,
and each batch's seed and way of merging, `RUN batch seed <seed> ok` or `failed` after each batch,
`SHORTFALL <finding> [<case>] (<run>)` for each renumbering the commit left out because no block
could give it a slot, as below, and `COVERAGE <name> <count>` at the end, counting the renumberings
each kind of slot took, of the branches' steps and of the merges', those left out where a block
could give up no slot (`skipped <slot>`), the merges' renumberings left out as the merge holds no
node of the subject (`merge skipped absent`), the slots the neighbor took over, the neighbor's
renumberings left out where the block could give up no slot (`reuse skipped`) and those that took
another slot (`reuse missed`), and the merges by the merged branch's changes from the merge base
against `SOURCE_FILTER_THRESHOLD`: `merged branch changes reach threshold` and `merged branch
changes below threshold`, and `merged branch changes may reach threshold` where the count reaches
it only with the changes of a file's ID alone, which a merge leaves out where an earlier merge kept
them. On stderr, as each is found: `VIOLATION <class>: <finding> [<case>] (<run>)`, its class one
of `tree`, `file-id`, `content`, `structure`, `delta`, `weave`, `diff`, `history`, `merge`,
`merge-conflicts`, `working-tree`, `coverage` and `harness`, its case the case's subject and steps.

A renumbering of the subject the commit's test point reports as made counts as made only where the
report names the path the harness armed and, as the node's ID before, the ID the harness read there
in the staged tree before the commit, where the stored revision holds the node at that path under
the ID the test point reports, another than that one, and where that ID is in a slot of the kind the
step asked; the neighbor's only where the first three hold. The report of a renumbering left out
must name the path and the ID armed too, and the stored revision must hold the node there under that
ID. A renumbering into a fresh block is never left out, as the commit takes a slot of the block it
added last while that has room, else adds a block, so a report of one left out is a failure too. Any
failure is a `harness` violation and no shortfall; the renumbering then counts as not made, and a
neighbor whose reuse depended on it counts as no reuse with no shortfall of its own.

A `SHORTFALL` line is printed only for a renumbering the commit left out because no block could
give it a slot: the block it asked for, or, for a renumbering into another block, every other
block. A block gives up a slot only with two free, or with one as the head of the unused chain, so
what the rest of the commit adds or renumbers can leave it none. Each other shortfall, a neighbor
that took another slot than the one named for it or a merge's renumbering of a node the merge
doesn't hold, is a `coverage` violation in every mode. In `matrix`, so is each of the following:

- a kind of renumbering, or a reuse, that no case of a part or of a merge run got;
- a renumbering a kind of step asked that no case of a part or of a merge run got, a kind being the
  subject, the step and the node the renumbering moves, the neighbor's renumbering a kind apart,
  which a case got only where the neighbor took the slot it asked for, and a merge's own steps kinds
  apart from the branches' steps;
- a merge run that counted no merge under the counter it promises: `merged branch changes below
  threshold` for a narrow run, `merged branch changes reach threshold` for a wide run.

Exit codes: 0 clean, 1 violations, 2 usage, 3 a runtime the harness couldn't build. A panic, as
where a repository can't be created or another call of the library the harness expects to succeed
fails, ends the process with Rust's code, 101.

`--steps` sets the line part's length, 2 by default, and is refused with `--part merge`. A batch
by hand:

```sh
B=target/debug/examples/renumber_stress
$B batch --seed 7
$B matrix --part line --steps 1
$B matrix --part merge --no-renumbering
$B self-check
```

`self-check` feeds four of the harness's checks a case each must report and a case each must pass: a
neighbor's shortfall in another slot than the one named for it, which every mode reports as a
`coverage` violation, and one for want of a free slot, which every mode reports as a shortfall and
none as a violation; a walk of a tree with a directory below itself, which ends and reports a
`structure` violation, and of the same tree without the loop; the history of a file a merge records
though it keeps it as its first parent holds it, listing the merge once as a keep at the file's
path, and twice, as a move, as a keep from another path or at another path, a `history` violation;
and a file the revision added pointing to no revision, and to one on either line, a `weave`
violation, and, in `weave merge`, a file a merge added from its second parent pointing to no
revision on the first-parent line, and to one, a `weave` violation. It prints
`SELF-CHECK <name> ok` or `SELF-CHECK <name> failed: <why>` for each, and exits 1 where one failed.
