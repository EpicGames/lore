---
lep: 2026-11-11-versioned-symbolic-links
title: Versioned symbolic links
authors:
  - Mattias Jansson
status: Draft
created: 2026-11-11
updated: 2026-12-01
# discussion: <link to a public discussion of this proposal> (optional; public links only)
---

# Versioned symbolic links

## Summary

Lore doesn't version symbolic links today, so it can't store content built around them, such as macOS framework bundles and versioned shared libraries, faithfully. This proposal adds them to the revision tree as file nodes with a new flag in their mode, holding the symbolic link's relative target text as their content. Lore accepts only text that stays inside the repository, or inside the mount point of the link or layer that holds it, and never names its own directory. It checks the text when it stages, commits and materializes a symbolic link, and an upgraded server refuses invalid text on push. No working-tree operation, existing ones included, passes through a symbolic link or junction, and Lore reaches its own directory the same way. Where Lore can't or won't write a symbolic link node, it writes a small sentinel file in its place. The revision tree API builds and returns symbolic link nodes. The design works on Linux, macOS and Windows. This proposal says *symbolic link* in full throughout, because *[link](../glossary.md#link)* already means a reference to another repository.

## Motivation

**Lore drops symbolic links.** A scan skips every symbolic link it meets ([`file_list_item`](../../lore-revision/src/fs/os/mod.rs)), so a repository can't hold one. Naming a path does the opposite: [`list_path`](../../lore-revision/src/fs/os/mod.rs) lists a directory and describes a file with symbolic links followed, so `lore stage` on a symbolic link records what it points at as an ordinary file or directory. `lore status --scan` never shows a symbolic link, and naming one turns it into a copy of its target.

**Common content depends on them.**

- A macOS framework bundle keeps its content in `Versions/A` and exposes it through symbolic links: `Versions/Current -> A`, and top-level entries such as `Headers -> Versions/Current/Headers` ([Anatomy of Framework Bundles](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPFrameworks/Concepts/FrameworkAnatomy.html)). Code signing requires that layout: alongside `Versions`, a bundle may hold only symbolic links to files in `Versions/Current` ([TN2206](https://developer.apple.com/library/archive/technotes/tn2206/_index.html)).
- Linux finds shared libraries through chains such as `libfoo.so -> libfoo.so.1 -> libfoo.so.1.2.3`, whose soname links `ldconfig` sets up ([ldconfig(8)](https://man7.org/linux/man-pages/man8/ldconfig.8.html)).
- Perforce versions symbolic links as a file type of their own ([base file types](https://help.perforce.com/helix-core/server-apps/cmdref/current/Content/CmdRef/file.types.synopsis.base.html)), so content mirrored from a Perforce depot loses them in Lore.
- Pipelines that build revisions through the [low-level revision tree API](2026-05-14-low-level-revision-api.md) have no way to express a symbolic link at all.

**A versioned symbolic link is a path-traversal vector.** A crafted repository can carry a symbolic link that leads out of the working tree, and a materialization that writes through it writes outside. Git has shipped such vulnerabilities more than once, for example [CVE-2021-21300](https://nvd.nist.gov/vuln/detail/CVE-2021-21300) and [CVE-2024-32002](https://github.com/git/git/security/advisories/GHSA-8h77-4q3w-gfgv), both on case-insensitive file systems. Most of Lore's working-tree I/O passes whole path strings to the operating system ([`fs/os/mod.rs`](../../lore-revision/src/fs/os/mod.rs), [`commit.rs`](../../lore-revision/src/commit.rs)), which follows any symbolic link or junction in a parent directory. The check that refuses to write through one runs only in a [virtual clone](../release-notes/virtual-clones-on-linux.md) ([`unversioned_symlink_at_or_above`](../../lore-revision/src/fs/filesystem_provider.rs)), and only the copy-on-write instance clone, on Linux and macOS, opens entries through held directory handles without following symbolic links ([`clone/entry.rs`](../../lore-io/src/clone/entry.rs)). Containment has to be part of the design from the start.

## Goals / Non-Goals

### Goals

1. **Exact versioning.** Version a symbolic link whose target is inside the repository, including chains and symbolic links whose path passes through another symbolic link. Lore keeps the text as written, apart from the normalization [Staging](#staging) describes and the spelling of names, which follows the case the tree gives them.
2. **Three platforms.** Materialize symbolic links on Linux, macOS, and on Windows wherever the process may create them.
3. **Containment.** No symbolic link Lore writes to disk from the tree leads outside the repository, out of the link or layer that holds it, or into a Lore directory. An upgraded server refuses a push or fast-forward merge that adds or modifies a symbolic link node with text that could. No Lore operation reads, writes, moves or removes through a symbolic link or junction in the working tree, or reaches its Lore directory through one.
4. **Safe brokenness.** Lore never writes a symbolic link it can't resolve: one whose text is *invalid*, *broken* or *unresolved*, as [Resolution](#resolution) defines them, gets a [sentinel](#sentinels) and a warning instead. A broken symbolic link stays broken until it's removed, repointed, or a node appears where its text points. A symbolic link Lore writes can still *dangle* on disk: its target lies outside the view, its target changed after Lore wrote it, or a move carried it where its text names no node. Resolution reports text it can't follow rather than failing the operation, and the commit and an upgraded server refuse invalid text in the nodes they check.
5. **Consistent staging.** In an ordinary clone, and in the links and layers it holds, a symbolic link stages as a symbolic link whether a scan finds it or a command names it.
6. **API.** The revision tree API builds symbolic link nodes and returns them, with their text and what they resolve to.

### Non-Goals

- **Targets outside the repository.** Lore refuses absolute text that points outside the instance, and text that climbs above the repository root or a mount point, rather than storing it.
- **Tracking referrers.** Lore keeps no index of the symbolic links that point at a node. Removing, moving or renaming a target neither updates nor blocks on the symbolic links that point at it.
- **Keeping written symbolic links resolving.** Lore checks a symbolic link when it writes it, and again when a move carries it to a shallower depth. It doesn't revisit one already on disk when a later change removes, moves or renames its *target*, or when a move to the same depth or deeper leaves it naming no node.
- **Preventing older clients from converting symbolic links.** An older client turns a symbolic link into a regular file whenever it commits a change that stages one. The release notes cover this; nothing enforces it.
- **Virtual clones.** Presenting symbolic links in a virtual clone, on any platform, is a follow-up. Until then, a virtual clone presents a symbolic link node as a file holding its text, as an older client does, and a symbolic link a user creates in one stays local content that is never staged, as today ([`unversioned_symlink_at_or_above`](../../lore-revision/src/fs/filesystem_provider.rs)).
- **Hard links.** Lore keeps reading a hard link as the regular file it is.

## Proposed Design

Each part of the design states what Lore guarantees, what it refuses and what holds after a failure, and names the Goals it serves directly. Wherever a refusal or a warning names paths, it names up to a bounded number of them and counts the rest. The [appendix](#appendix-implementation-requirements) after the last section carries the implementation requirements that keep these guarantees, and the current code they rely on, into the specification and plan.

### The symbolic link node

A symbolic link is a file node with a new *symbolic link* flag in its mode, holding its target text as its content. (Goal 1.) Because the node is a file node, fetch, deduplication and obliteration handle it as they handle any file. The directory hash covers each child's name, mode, address and size ([`NodeHashData`](../../lore-revision/src/commit.rs)), so the flag and the text are part of the revision's identity.

A symbolic link never carries the executable bit, because the bit has no effect on one. On Linux a symbolic link's permissions are always 0777 and aren't used, and `chmod` follows the symbolic link and changes its target ([symlink(7)](https://man7.org/linux/man-pages/man7/symlink.7.html), [chmod(2)](https://man7.org/linux/man-pages/man2/chmod.2.html)); Windows has no executable bit. So `chmod +x` on a symbolic link to a script sets the bit on the script, and Lore records it on the script's node when it stages the script, as in Git, where a symbolic link's mode is `120000`. Lore ignores a symbolic link's own mode when it reads one from disk, since Linux reports 0777 for it.

Everywhere Lore compares two versions of a node — status, stage, commit, diff, merge and its graft reconcile, cherry-pick, revert, push validation, and the server's fast-forward merge — a node's identity is its flag together with its content, so a change of type is a change even when the bytes stay the same. The change that ships this design amends [ADR-00021](../developing/decisions/00021-view-independent-merges-and-subtree-grafting.md) to say so for the graft reconcile.

### Target text

Lore stores only *valid* text:

- relative and `/`-separated: either `.`, or one or more components where every `..` comes before every name, as in `../../a/b`, `a/b` or `..`;
- never more `..` than the symbolic link's *depth*, defined after [the root](#the-root);
- no empty or `.` components besides a lone `.`, and no trailing `/`;
- every name passes the checks a node name passes: never `.lore` or `.urc`, including their short names and stream suffixes ([`is_reserved_node_name`](../../lore-revision/src/repository.rs)), and nothing a file system on some platform resolves elsewhere, such as a drive letter, a `\`, a trailing dot or a `$` stream type ([`resolves_elsewhere`](../../lore-revision/src/util/path.rs));
- no name that Windows reserves for a device in every directory: `CON`, `PRN`, `AUX`, `NUL`, `COM1` to `COM9`, `COM¹` to `COM³`, `LPT1` to `LPT9` and `LPT¹` to `LPT³`, in any case and with or without an extension ([naming files](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)), on every platform. A tool that opens such a symbolic link on Windows could reach a device rather than a file. The rule applies to symbolic link text only; node names keep today's rules, so a symbolic link can't target a node named this way;
- no control characters, U+0000 to U+001F and U+007F: no platform can hold a NUL in a symbolic link, Windows refuses U+0001 to U+001F in names ([naming files](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)), a line break would split a [sentinel](#sentinels)'s text line, and U+007F, ASCII's one other control character, has no printable form in a status line, a warning or a sentinel;
- at most 1023 bytes of UTF-8.

Text that breaks any of these rules is *invalid*. Lore never reads more than 1023 bytes of a symbolic link node's content, whatever its address names: a node whose content is longer than 1023 bytes, or isn't exactly its stated size, is invalid. Keeping `..` at the start means it only ever climbs through the symbolic link's own parent directories, which are real directories in the tree and on disk. So in a working tree that matches the tree, the operating system resolves the text to the same place Lore does. Each symbolic link's text is relative to its own directory, so a chain whose every step stays inside its boundary stays inside overall. No text can name a Lore directory, and resolution never lands on one, since the Lore directory and a nested repository's directory are not tree nodes. (Goal 3.)

A symbolic link node at the path of the repository's root ignore file, `.loreignore` or `.urcignore` in any case, is invalid whatever its text. Stage, commit, push and the revision tree API refuse one, and materialization writes a sentinel there. While that path holds a symbolic link, or Lore's own form of a symbolic link node, an upgraded client's load of the repository's filters fails and names the path, as a load fails today on an ignore file Lore can't parse ([`load_filter`](../../lore-revision/src/repository.rs)). A regular file a user puts there loads as the ignore file, and committing it recovers. So no upgraded client reads a symbolic link's text, or a sentinel, as ignore rules.

### The root

The boundary that `..` may not climb past depends on where the symbolic link sits and where Lore evaluates the text:

- **In a working tree**, the boundary is the instance root, or, for a symbolic link inside a [link](../glossary.md#link) or a [layer](../glossary.md#layer), the mount point of that link or layer, never the outer repository's root. A link or a layer can mount a subtree of its repository at another path ([system design §22.2](../explanation/system-design.md#222-subset-selection-path-remapping-and-transparent-traversal), [§23.2](../explanation/system-design.md#232-subset-selection-path-remapping-and-traversal)), and text that climbed past the mount point would leave that subtree on disk. So a symbolic link inside a link or a layer may lead only to files and directories below its mount point. Stage refuses text that climbs past it, and materialization writes a sentinel for such text.
- **Commit and push** check text against the root of the repository being committed, since a revision doesn't record where a parent mounts it. So the commit and the server check a symbolic link stored in a linked or layered repository against that repository's own root.

So text that is valid in its own repository can be invalid where that repository is mounted, and materialization writes a sentinel there. A symbolic link's *depth* is the number of directories between its boundary and the symbolic link, so `a/b/x` below the boundary has depth 2 and a symbolic link directly at the boundary has depth 0.

### Resolution

Lore resolves a symbolic link whenever it needs the target, against the tree of the operation at hand:

1. It starts in the symbolic link's directory and applies the leading `..`.
2. It walks the remaining names in turn. When a name, the last one included, is a symbolic link node, Lore resolves that symbolic link's own text from that symbolic link's own directory, under its own boundary, and continues from where it leads.
3. Each symbolic link it follows counts as one hop, the one being resolved included, up to 16 in all.
4. The node it ends on decides the result, a file or a directory. A chain that passes through a symbolic link that is invalid or broken is broken, and one that passes through an unresolved symbolic link is unresolved.

An operation resolves each symbolic link node at most once, so the work of resolution is bounded by the symbolic links the operation touches, at most 16 hops of at most 1023 bytes each. Resolution descends into a link's mounted subtree, and in a working tree into a layer, as the working tree does. A symbolic link in the outer repository that points into a layer names no node in that repository's tree, since no revision holds a layer, so its commit takes it as broken. In a working tree that holds the layer, it resolves through the layer, and a machine without the layer writes a sentinel for it.

The result is a file, a directory, or one of three failures, none of them an error (Goal 4):

- *invalid*: the text breaks a rule in [Target text](#target-text) at the symbolic link's current depth, or the node sits at the root ignore file's path;
- *broken*: valid text names no node, needs more than 16 hops (a cycle does), passes through a symbolic link that is invalid or broken, or can never be read again after an obliteration;
- *unresolved*, which holds for one session only: the text isn't cached while offline, the target lies in a linked repository the session can't read, or the chain passes through a symbolic link that is unresolved.

In a framework bundle, `Headers -> Versions/Current/Headers` walks into `Versions`, meets `Current`, a symbolic link to `A`, resolves it from `Versions` to `Versions/A`, and finds `Headers` there: a directory, so `Headers` resolves to a directory, which on Windows decides its directory mark. Were `Current` invalid or broken, `Headers` would be broken. Lore stores the text as it is, so repointing `Current` repoints `Headers` with it. Because `..` only ever comes first, no `..` follows a name that might be a symbolic link, so the operating system resolves every chain to the same place on Linux, macOS and Windows.

### Case

Resolution matches each name to a child ignoring case, as every tree lookup does: lookups match children by name hash alone ([system design §10.2](../explanation/system-design.md#102-fixed-size-node-and-node-block-layout)). A case-sensitive file system resolves the text exactly, so the text Lore records and writes spells every name the way the tree does:

- **Commit** stores each name that resolves in the tree's spelling at commit time, including the names of symbolic links it passes through. The leading `..` and any names after the first one that resolves to nothing, or that the session can't resolve, stay as written.
- **Materialization** writes each name that resolves in the tree's spelling at the time of writing.

Because status and stage [compare by target](#reading-a-symbolic-link-from-disk), respelling never creates a change of its own: on-disk text that differs only in case names the same place. Diff and the API show the stored text. When a target is later renamed only in case, the stored text keeps its committed spelling and still resolves to the same node.

### Reading a symbolic link from disk

Stage, status and commit read an on-disk symbolic link or junction as a path, without following it: relative text from the symbolic link's own directory, and absolute text from the instance root, under any path that names that root. They resolve that path lexically, following nothing.

- **Same place as the node's text:** unchanged.
- **Another place inside the boundary:** a repoint. Lore turns the path into relative text from the symbolic link's directory and applies the [Case](#case) rule, and that relative text is what it stores. An absolute path inside the instance, which every junction holds, becomes relative this way.
- **Outside the boundary, text with `..` after a name**, which Lore can't normalize safely because that name may itself be a symbolic link, **or text otherwise invalid**: refused. Naming such a symbolic link fails the stage and names its path. A stage of a directory skips it and reports it. Status lists it as a local change that can't be staged, never as a deletion, and a sync protects it as it protects any local change.

On Windows a volume mounted in a folder carries a junction's reparse tag and reads the same way, as absolute text naming the root of a volume, outside the instance: a local change that can't be staged.

The type of the entry decides the type of the node. A symbolic link or junction at a path makes a symbolic link node. A regular file a user puts at a symbolic link node's path replaces the symbolic link, and the next commit stores a regular file with the file's bytes; a symbolic link put at a file node's path replaces the file. Two forms that Lore itself leaves at a symbolic link node's path are not replacements:

- a [sentinel](#sentinels) that matches the node;
- a regular file whose whole content equals the node's text, which is how an older client materializes the node, and which is always unchanged; Lore replaces it only when it writes the node.

Lore detects a changed symbolic link under the same marking and scan rules as a file: `lore file dirty` marks it, and a scan compares it, describing the entry itself rather than its target.

### Staging

A scan and a named path both stage an on-disk symbolic link as a symbolic link node. (Goal 5.) Lore drops `.` components, empty components and a trailing `/`, converts the text as [Reading a symbolic link from disk](#reading-a-symbolic-link-from-disk) describes, and requires the result to be valid. Lore accepts valid text that names no node, and the node is broken from the start. Inside a link or a layer, stage records the symbolic link in that repository, as it records any change there.

Lore decides brokenness against the staged tree, not the disk, so a symbolic link whose target is in the tree but not on disk stages and resolves. Every repository picks up symbolic links, with no setting to turn it off. [Ignore files](../glossary.md#ignore-file) exclude unwanted symbolic links like any other path.

### Commit

A commit checks each symbolic link node whose content it processes: one it adds, modifies, or moves or copies to a new path. It refuses the commit, naming the paths, if any is invalid at its path: text in the wrong form, text whose `..` climbs past its root, a reserved or device name, a control character, text over the length limit, or a symbolic link at the root ignore file's path. Valid text that names no node is broken, not invalid, and commits, and so does text that was obliterated, which every upgraded client treats as broken. A commit that needs text it doesn't hold, such as that of a merged node in the view whose sentinel holds only its address, fetches it or fails. A merge's commit adopts the nodes outside the view without reading them ([ADR-00021](../developing/decisions/00021-view-independent-merges-and-subtree-grafting.md)), and leaves them to an upgraded server's check on push and to every client's check before writing them. (Goal 3, Goal 4.)

Below a directory it moves to a shallower depth, the commit also checks the symbolic link nodes in the view, so a move the client can see that makes a symbolic link invalid never reaches the server. It leaves those outside the view to an upgraded server's check on [push](#push), and to every client's check before writing them. A push refused over a symbolic link out of view, or one some earlier client let into the tree, names the paths. The user recovers with `lore branch reset`, brings the symbolic link into view, or reaches it through the [revision tree API](#revision-tree-api), repoints it and commits again.

The commit reads a symbolic link as it is at commit time, since staging records intent, and takes the node's type from the entry as [Reading a symbolic link from disk](#reading-a-symbolic-link-from-disk) describes. Where the entry is one of the forms Lore leaves — a matching sentinel or an older client's text file — the commit takes the staged node's text rather than reading the disk. The commit stores the text in the tree's spelling, as [Case](#case) describes, and never rebuilds a symbolic link node's mode from a file's permission bits.

### Push

An upgraded server checks each revision a push offers as a branch's latest revision. It refuses the push, naming the paths, if that revision adds or modifies a symbolic link node that is invalid at its path, relative to the branch's latest revision on the server. (Goal 3.)

- **A change of type counts.** A change of flag at the same content is a modification.
- **Moves count as adds.** Every node below a directory that moved, or was renamed other than in case, counts as added, so the server checks each symbolic link there at its new depth. A directory renamed in place with its content unchanged is the exception: every symbolic link below it keeps its text and depth, so the server reads nothing there.
- **In a force push** the server checks against the branch's latest revision, not against the pushed revision's parent.
- **Obliterated text passes**, since every upgraded client treats it as broken.
- **Bounded reads.** The server reads at most 1023 bytes per symbolic link node, whatever its address names, and the number of symbolic link nodes a client pushes can't exhaust it.

This extends the end-to-end validation the server already runs on every push ([system design §16.3](../explanation/system-design.md#163-server-side-validation-and-client-trust)). When the server makes a revision itself, by a fast-forward merge, it refuses the push if that revision adds or modifies such a node. The server doesn't resolve symbolic links, so it accepts a broken one.

The server checks no revision that a push uploads without offering it as a branch's latest: a new branch's starting revision, which can hold work from its parent branch that no push has offered, and the revisions of a merge's other line ([appendix](#checking-a-push)). Every client checks those symbolic links before writing them, as it checks every symbolic link.

### Merge

Lore never merges target text. Two branches that repoint a symbolic link differently conflict, as do a change of type on one side and an edit or an executable-bit change on the other. A merge takes the executable bit from whichever side changed it ([`merged_mode`](../../lore-revision/src/change.rs)), but never the symbolic link flag: a change of type is part of the node's identity, not a mode change to merge. The user settles a conflict on a symbolic link per node: by `lore branch merge resolve mine`, by `lore branch merge resolve theirs`, or by repointing the symbolic link and resolving it; cherry-pick and revert settle theirs the same way. The copies a conflict leaves beside the path, `~mine`, `~theirs` and `~base`, are plain files holding each side's text or content, never symbolic links, and the path itself keeps mine's node, whether a symbolic link or a file. Cherry-pick, revert and the server's fast-forward merge follow the same identity rule, so none drops a change of type.

A merge can also make a symbolic link invalid that neither side made invalid, as when one side moves `a/b` to `b` and the other adds `a/b/s -> ../../x`. The merge writes a sentinel there, and the merge's commit, which processes the merged node, refuses it until the symbolic link is repointed.

### Materialization

Every code path that writes a symbolic link to disk MUST validate it first and MUST write it through the [no-follow rule](#no-follow-working-tree-access): clone, branch switch, sync, merge, cherry-pick, revert, reset, restore, view changes, link updates and layer updates. It resolves the symbolic link against the tree at that moment. (Goal 2, Goal 3, Goal 4.)

A [copy-on-write instance clone](2026-10-31-copy-on-write-instance-clone.md) copies the working tree rather than writing it from the tree, and needs no check of its own: Lore writes no absolute text from the tree, so every symbolic link Lore wrote stays valid at the same depth in the copy, and a sentinel stays a sentinel. The copy keeps symbolic links as that proposal describes, including a symbolic link or junction a user created, which the no-follow walk stops at in the copy as in the source. A user's junction holds an absolute path into the source instance, so in the copy it reads as a local change that can't be staged, and `lore reset` writes the node there where the tree holds one.

- **Lore writes a symbolic link that resolves with its stored text**, spelled as [Case](#case) describes and in the platform's separator.
- **A symbolic link Lore doesn't write gets a [sentinel](#sentinels)**, and the operation's warnings name it: one that is invalid, broken, or unresolved in this session, and one the file system or the process can't create.
- **A move to a shallower depth re-checks what it carries.** When Lore applies a move of a symbolic link node or a directory to a shallower depth, a move onto the root ignore file's path, or a change to a link's or a layer's mount, it checks every symbolic link node it moves that is in the view against the new tree, and replaces one that is now invalid with a sentinel. Without this, a revision that moves `a/b` to `b` would carry `a/b/s -> ../../.bashrc` to `b/s`, which points outside the instance. Validity depends only on a symbolic link's text, its depth and whether it sits at the root ignore file's path, so any other rename, or a move to the same depth or deeper, can't make one invalid. A symbolic link outside the view isn't on disk, and Lore checks it when the view takes it in, as it checks every write. The work is proportional to the part of the moved subtree in the view.
- **Other moves and changes to a target are best effort.** A later change that removes, moves or renames a target touches only the target's nodes, and a move of a symbolic link to the same depth or deeper keeps it valid, so Lore doesn't resolve the symbolic link on disk again. Such a symbolic link dangles if it now names no node, until Lore writes its node again, which `lore reset` does on request. Its text stays valid at its depth, and no Lore operation follows it.
- **A target outside the [view filter](../glossary.md#view-filter) still gets its symbolic link.** The target is in the tree, so the symbolic link resolves. On disk it dangles until the view includes the target.
- **A symbolic link to its own ancestor** (`usr/bin/X11 -> .`) has valid text and resolves. It forms a directory loop only for tools that follow symbolic links.
- **`lore reset` on a symbolic link node** writes it again whenever the entry on disk differs in any way from what Lore would write now: text, spelling, separator, the file or directory mark, a sentinel, or an older client's text file.
- **A symbolic link that holds a local change** gets the local-change check a file gets before a sync replaces or removes it.
- **A failure leaves one entry or the other, where the platform allows.** When Lore replaces one entry that isn't a directory with another — a file, a sentinel, or a symbolic link other than a directory symbolic link on Windows — a crash leaves the old entry or the new one at the path, never neither. Where a directory or a Windows directory symbolic link takes part, Lore makes the replacement in one step wherever the platform can. Elsewhere a crash between the two steps can leave the path empty, and status shows the node as missing until Lore writes it again, as [Risks and Assumptions](#risks-and-assumptions) records.

### Sentinels

Where Lore deliberately doesn't write a symbolic link node, it writes a small regular file at the path instead, so the working tree never holds a gap that commands would read as a deletion. (Goal 4.) The first line holds a format tag, a version and a reason. The second line identifies the node's text: the text itself when Lore holds it, it fits in 1023 bytes and it holds no control character, and otherwise the content address of the text. Any later lines explain the reason to a person:

```
lore-symbolic-link/1 broken
Versions/Current/Headers
Lore did not create this symbolic link: its target is not in the tree.
```

The reasons are `invalid` (the text is invalid at its depth, or the node sits at the root ignore file's path), `broken` (valid text names no node, needs more than 16 hops, passes through a symbolic link that is invalid or broken, or was obliterated), `unresolved` (it can't be resolved in this session, offline or without access to a linked repository) and `unsupported` (the file system or the process can't hold it, which on Windows names Developer Mode).

A sentinel *matches* a symbolic link node when its tag is Lore's and its second line holds that node's text or the content address of that text. Lore honors a sentinel only where it matches the node at its path. There it counts as the node's materialized form: status reports no change, a stage records nothing, and a commit takes the staged node's text. Every later version of the format keeps the tag on the first line and the text or address on the second. So a sentinel with a version Lore doesn't know, written by a newer Lore, counts the same way, and status lists it like any sentinel, so an upgraded Lore that knows only an earlier version never stages it as a regular file. Removing a sentinel and staging the path records a deletion, as removing any file does. A sentinel at any other path, or one that doesn't match its node, is an ordinary file, so a crafted repository can't use one to hide a change.

A sentinel stays until Lore writes its node again, when the node itself changes or a user runs `lore reset`, and Lore then replaces it with the symbolic link if the symbolic link now resolves. Nothing rewrites it when only its cause goes away, such as a target appearing, a session regaining access or Developer Mode being turned on, since Lore keeps no referrer index. `lore status --scan` reports for each sentinel the reason Lore wouldn't write the symbolic link now, or that it now would, from the tree rather than from the file, so a user knows which to reset. A scan reads no sentinel whose size and modified time are those Lore wrote it with, as for any file Lore writes.

### Status and diff

`lore status` marks a symbolic link node by writing `(symbolic link)` after its path, before any merge mark, and doesn't print its text, since `->` already joins the two paths of a move or a copy:

```
Changes staged for commit:
A Foo.framework/Headers (symbolic link)
M Foo.framework/Versions/Current (symbolic link)
V lib/libz.so -> lib64/libz.so (symbolic link)
Untracked files:
A sdk/lib (symbolic link)
```

A repoint is `M`, and so is a change of type in either direction; diff shows which. `lore status --scan` ends with two more sections, each listing a path and a reason, which the JSON output carries too:

- **Symbolic links that can't be staged:** an on-disk symbolic link or junction whose text leads outside its boundary, has `..` after a name, or is otherwise invalid. Each is a local change, so a sync protects it, but no stage can record it.
- **Symbolic links Lore did not write:** a symbolic link node whose path holds a sentinel or an older client's text file, with the reason Lore doesn't write it now, or a mark that it now would. These are unchanged, not changes; `lore reset` writes them.

`lore diff` names the type in a header where either side is a symbolic link, `(file)` or `(symbolic link)`, and shows a symbolic link's stored text as its content, one line. Other headers don't change. Diff never follows a symbolic link to diff what it points at.

```
--- tools/run@2346 (file)
+++ tools/run@2348 (symbolic link)
-#!/bin/sh
-exec ../bin/run "$@"
+../bin/run
```

### No-follow working-tree access

Every operation Lore performs in the working tree — open, read, describe, list, write, create a directory, rename, remove, set permissions — reaches its path from the instance root without passing through a symbolic link or junction at any component, the last one included unless the operation acts on the entry itself. The refusal holds at the moment of use, so a symbolic link or junction another process creates while the operation runs, under any case spelling, can't redirect it either. (Goal 3.)

Lore reaches its own Lore directory, `.lore` or `.urc`, from the instance root the same way, and refuses an instance whose Lore directory is a symbolic link or junction, naming it. Inside the Lore directory the rule doesn't apply, since the [threat model](#security-considerations) leaves a process that can write there out of scope.

The rule is part of this proposal because versioned symbolic links can't meet Goal 3 without it: a crafted revision would place symbolic links in every clone, and any operation that passed a whole path to the operating system beneath one would follow it. The rule has no format of its own, and its compatibility changes, listed under [Compatibility](#compatibility), are the refusals versioned symbolic links need anyway. It also closes the existing cases where Lore reads or writes through a symbolic link a user put in the working tree.

The rule binds every existing code path that reaches the working tree, on Linux, macOS and Windows alike, not only the code this proposal adds, and continuous integration rejects new code that reaches the working tree by a path string.

- **What stops the walk.** A symbolic link, a junction, and on Windows every other name-surrogate reparse point and every mount-point reparse point, a volume mounted in a folder included, since it carries a junction's tag and data that any process able to write the working tree can create. The operation stops there: it refuses a write, move or removal and reports a local change at that path, and a read reports the path as changed. Lore never acts through it.
- **What the walk crosses.** A mount point on Linux and macOS, as the operating system's own path resolution does. A mount there needs privilege ([mount(2)](https://man7.org/linux/man-pages/man2/mount.2.html)), and one a user makes without it, such as a FUSE mount, is reachable by default only by that user ([mount.fuse3(8)](https://man7.org/linux/man-pages/man8/mount.fuse3.8.html)). On Windows, any reparse point that names no other path, such as a deduplicated, compressed or cloud-placeholder file, opens as the file it presents.
- **Bounded resources.** What the walk holds open is bounded per process, across all its operations, below the open-file limit.
- **A directory renamed meanwhile.** Where the walk holds a directory open between steps of an operation, another process that renames or moves that directory takes the operation's later writes with it, into that same directory wherever it now is. Lore lets other processes rename such a directory on every platform, so a user's rename in Explorer or an IDE never fails because an operation runs. [Security](#security-considerations) records the residual risk.

### Windows

Lore creates a real symbolic link when the process may: with the symbolic-link privilege, `SeCreateSymbolicLinkPrivilege` ([privilege constants](https://learn.microsoft.com/en-us/windows/win32/secauthz/privilege-constants)), or under Developer Mode ([`CreateSymbolicLinkW`](https://learn.microsoft.com/en-us/windows/win32/api/winbase/nf-winbase-createsymboliclinkw)). It marks the symbolic link as a directory or a file by what the target resolves to when it writes the symbolic link; a target that later changes kind leaves the mark stale until Lore writes the symbolic link again. Creating the symbolic link follows the [no-follow rule](#no-follow-working-tree-access) like any other write, under an [assumption](#risks-and-assumptions) about Developer Mode. (Goal 2.)

When the process may not, every symbolic link node gets a sentinel with the reason `unsupported`, and a warning naming Developer Mode, whether its target is a file or a directory.

Lore never writes a junction from the tree, so nothing Lore writes from the tree holds an absolute path. A real symbolic link stores relative text, so registering an instance at a new path, by `lore repository update-path`, an [instance move](2026-10-19-instance-move-and-delete.md) or a [copy-on-write instance clone](2026-10-31-copy-on-write-instance-clone.md), leaves its symbolic links as they are, and neither of those proposals changes. Writing junctions for directory targets is an [alternative](#junctions-for-directory-targets-on-windows) a later proposal can take up. A junction a user creates is read as a path when staged, as [Reading a symbolic link from disk](#reading-a-symbolic-link-from-disk) describes, and stops the no-follow walk like a symbolic link, as a volume mounted in a folder does.

### File systems that can't hold symbolic links

Where the file system refuses to create a symbolic link, such as FAT, exFAT and some network shares, Lore writes a sentinel with the reason `unsupported`, and the operation warns once, naming the paths.

### Revision tree API

The revision tree API builds and returns symbolic link nodes in two ways. (Goal 6.)

- **Through the existing verbs and addresses.** The [revision tree API](2026-05-14-low-level-revision-api.md) passes content as addresses from the storage API, and a symbolic link's text is its content. `lore_revision_tree_add` accepts a new kind, `SYMBOLIC_LINK = 3`, whose `size` and `address` name the text a caller put with `lore_storage_put_async`, and ignores bits 0 to 12 of the `mode` passed with it. Lore reads that text at the call and fails the entry with `INVALID_ARGUMENTS` if it is invalid at the node's path. `lore_revision_tree_modify` repoints a symbolic link node with a new size and address, checked the same way. `lore_revision_tree_node_info` and `lore_revision_tree_list_children` report kind 3 with the address, which a caller reads with `lore_storage_get_async`.
- **Through two dedicated verbs.** `lore_revision_tree_symbolic_link_set` is a batch verb that creates or repoints symbolic link nodes from target text, validating it at the call and storing the fragment. `lore_revision_tree_symbolic_link_get` is a batch verb that returns each node's text and its resolution in that tree: file, directory, invalid, broken or unresolved. It resolves against the root of the repository whose tree it reads, as [Commit](#commit) does.

Today `lore_revision_tree_add` and `lore_revision_tree_modify` keep bits 0 to 12 of `mode` as the caller passes them, such as POSIX permission bits, and refuse a call whose entry sets any of bits 13 to 15, which Lore reserves, with `INVALID_ARGUMENTS`, naming the entry ([`NodeFileMode::RESERVED`](../../lore-revision/src/state/block.rs)). Every revision tree verb that reports `mode` reports only bits 0 to 12 ([`NodeFileMode::caller_bits`](../../lore-revision/src/state/block.rs)). Because no verb shows bits 13 to 15, kind 3 is what marks a symbolic link. The flag is set only through kind 3 or `lore_revision_tree_symbolic_link_set`, and a node's type changes only by a delete and an add: `symbolic_link_set` creates a symbolic link node or repoints one, and refuses a path that holds a file. A symbolic link node never takes the executable bit.

`lore_revision_tree_move` checks a moved symbolic link node at its destination, and fails the entry with `INVALID_ARGUMENTS` if it is invalid there. `lore_revision_tree_resolve_path` returns a symbolic link node that a path ends at, and fails a path that continues past one, as it fails a path that continues past any file. `lore_revision_tree_commit` checks each symbolic link node the tree adds, modifies, or moves or copies to a new path, as [Commit](#commit) does. Neither `move` nor `commit` checks the symbolic link nodes below a directory moved to a shallower depth, whose text may not be local; the push check covers them, as it covers those outside a commit's view.

### Vocabulary

A *link* in Lore mounts another repository's revision at a path. A *symbolic link* is the filesystem entry that refers to another path by its text. The two are unrelated, and the public API already confuses them (see [Compatibility](#compatibility)). The change that ships this design updates the [glossary](../glossary.md) so each term points at the other:

- **Symbolic link** (new entry): "A filesystem entry that refers to another path by its text. Lore versions a symbolic link as a file node whose content is the symbolic link's relative target text, and stores only text that stays inside the repository." followed by the line "Compare to: link."
- **Link** (existing entry): its *Compare to* line becomes "Compare to: layer, symbolic link."
- **Sentinel** (new entry): "A small file Lore writes at a symbolic link node's path when it doesn't write the symbolic link, holding the reason and the symbolic link's text or its address. Lore reads it as the node, unchanged, so the working tree never shows a gap that reads as a deletion."

Docs, messages and CLI output say *symbolic link* in full. Code identifiers may shorten it to `symlink`, as `symlink_stat` in the [file I/O engine](../developing/internals/file-io-engine.md) already does. None of them says *link* alone for the filesystem construct.

Four words describe a symbolic link that doesn't lead where it should, and docs and messages keep them apart. *Invalid*, *broken* and *unresolved* are what [Resolution](#resolution) finds in the tree, and each gets a sentinel instead of a symbolic link: invalid text breaks the rules, broken text is valid but leads to no node, and unresolved holds for one session only. *Dangling* is a property on disk, whatever the tree holds: nothing exists where a symbolic link on disk points, because its target is outside the view, its target changed after Lore wrote it, or a move carried it where its text names no node. *Valid* describes only text; a symbolic link whose target exists *resolves*.

## Compatibility

- **Wire format** — Node blocks and fragments are unchanged: a symbolic link node travels as an ordinary node block entry, and its text as an ordinary fragment. Between a client and the Lore service, `LoreNodeType` gains a value in the events it carries, such as status entries ([`status.rs`](../../lore-revision/src/repository/status.rs)). The version handshake of [ADR-00025](../developing/decisions/00025-service-version-compatibility.md) is proposed, not built: today the two check only the message protocol version ([`message.rs`](../../lore/src/remote/message.rs)), so an older peer can't decode an event carrying the new value, and a client and the service must come from the same build, as the [instance move](2026-10-19-instance-move-and-delete.md) proposal already requires.
- **Client/server protocols** — No new RPCs. An upgraded server refuses, with an invalid-argument status naming the paths, a push whose offered revision adds or modifies a symbolic link node that is invalid at its path, counting every node below a moved or renamed directory as added, or whose fast-forward merge would make one. It doesn't check a revision a push uploads without offering it. An older server accepts symbolic link nodes without checking their text, since every referenced fragment is present; upgraded clients still check the text at every commit and materialization. An older server's fast-forward merge also knows nothing of the flag: where one side sets a file's executable bit and the other turns the file into a symbolic link, it takes every bit of the mode but the unmergeability decision from the side that changed the executable bit ([`merged_mode`](../../lore-revision/src/change.rs)), so the result is a regular file holding the text.
- **Thin-client protocol** — `NodeType` in the thin-client protocol ([`model.proto`](../../lore-proto/proto/lore/thin_client/v1/model.proto)) gains `SYMBOLIC_LINK = 3`, and the comment on `LINK = 2`, which says "A symbolic link", changes to name a repository link. Tree and diff entries report a symbolic link node with that type. The server's three-way auto-resolve never merges symbolic link text, and reports a conflict as [Merge](#merge) describes. A thin client built against the older protocol sees an unknown type rather than a file. An older server's thin-client endpoints, which take the type from the node's flags ([`helpers.rs`](../../lore-server/src/grpc/thinclient/v1/helpers.rs)) and leave bits 13 to 15 out of every mode, report a symbolic link node as a regular file, so a thin client of an older server can't tell it from a file.
- **On-disk format** —
  - *The flag.* The node `mode` field gains bit 13 (`0x2000`), *symbolic link*, the bit [`NodeFileMode`](../../lore-revision/src/state/block.rs) reserves for it (`SYMBOLIC_LINK_RESERVED`). It sits beside bit 0, *executable*, and the unmergeability decision in bits 14 and 15. The node block format version doesn't change. The revision tree API stores bits 0 to 12 of the `mode` a caller passes as given and refuses bits 13 to 15 ([`add.rs`](../../lore/src/revision_tree/add.rs), [`modify.rs`](../../lore/src/revision_tree/modify.rs)), so the low twelve bits of existing nodes may hold any permission value: 0o644 sets bit 2 and 0o666 sets bit 1. Bit 13 lies above every permission value, and a regular file's or directory's full POSIX mode (`0o100644`, `0o040755`) doesn't set it. Existing nodes may hold a caller's whole `mode`, and a full mode of a symbolic link or a device sets bit 13, so this proposal assumes no existing node holds one (see [Risks and Assumptions](#risks-and-assumptions)).
  - *The text.* A symbolic link node's content is one fragment, stored as any file's is: its address is the text's hash with the node's file ID as context, and its size is the text's length in bytes. That is why an older client fetches it as an ordinary file.
  - *Format constants.* Resolution follows at most 16 symbolic links, and text is at most 1023 bytes of UTF-8, which fits macOS's `PATH_MAX` of 1024 bytes ([`syslimits.h`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/syslimits.h)). The length limit binds clients and servers alike; the hop limit binds resolution, which only clients run.
  - *Sentinels.* The sentinel file format, `lore-symbolic-link/1` with the reasons `invalid`, `broken`, `unresolved` and `unsupported`, is part of the working-tree contract. A later version changes the version number and keeps the tag on the first line and the text or its address on the second, so an upgraded Lore that doesn't know a version still treats a matching file at a symbolic link node's path as Lore's own form, as [Sentinels](#sentinels) describes.
  - *Older clients.* An older Lore sees a file whose content is the target text and writes it as a small text file. Whenever it commits a change that stages the node in its view — an edit, a merge, a move or a copy — it rebuilds the mode from the disk, keeping the executable bit and the unmergeability decision and dropping the flag ([`commit.rs`](../../lore-revision/src/commit.rs), [`mode_from_observed`](../../lore-revision/src/util/fs.rs)), and the next revision holds an ordinary file. An older client reads a sentinel as a modified text file.
- **CLI and public API** —
  - `lore_node_type_t` in [`lore-capi/lore.h`](../../lore-capi/lore.h) gains `LORE_NODE_TYPE_SYMBOLIC_LINK = 3`, and the JS bindings gain the same value. The existing `LORE_NODE_TYPE_LINK = 2` stands for a repository link, though its comment says "A symbolic link". This proposal corrects the comment in [`interface.rs`](../../lore-revision/src/interface.rs), from which the build generates `lore.h`. A consumer that switches exhaustively on the type must handle the new value.
  - The revision tree API gains kind 3 in `add`, `node_info` and `list_children`, a repoint through `modify`, and two batch verbs, `lore_revision_tree_symbolic_link_set` and `lore_revision_tree_symbolic_link_get`. `lore_event_t` gains one status event, carrying a path and a reason, for the two sections `lore status --scan` adds. No existing struct changes layout. `node_info`, `list_children` and the thin-client tree entries already report only bits 0 to 12 of a node's mode, so none of them shows the flag, while the tree hash still covers the stored value. Through the C API, stage, commit and the revision tree verbs report a refused symbolic link as `LORE_ERROR_CODE_INVALID_ARGUMENTS`.
  - `lore status` lists untracked symbolic links that it skipped before. It writes `(symbolic link)` after the path of a symbolic link node, and `lore status --scan` ends with two new sections, as [Status and diff](#status-and-diff) describes; a script that parses status lines sees the new suffix. `lore diff` names the type in a header where either side is a symbolic link. `lore stage` on a named symbolic link records the symbolic link rather than what it points at, and it fails on text that leads outside its boundary or that is otherwise invalid. A repository whose root ignore file is a symbolic link on disk fails to load, naming the path, where today Lore reads through it.
  - Under the no-follow rule, `lore sync`, `lore branch switch`, `lore reset` and every other command that writes the working tree refuse to write beneath a symbolic link or junction a user created inside it, where today they write through it, and report the path as a local change. Reads stop there too: status reports such a path as changed rather than describing what it leads to, and a stage records nothing beneath it. On Windows the walk also stops at other name-surrogate reparse points and at a volume mounted in a folder. Lore refuses an instance whose Lore directory is a symbolic link or junction, naming it, where today it follows one.
- **Supported platforms** — Every supported platform can provide the no-follow walk, from a single-call form on Linux 5.6 and later and on macOS releases that have one, to a walk one component at a time on older releases (see the [appendix](#the-no-follow-walk)), so no platform loses support.

## Non-Functional Considerations

- **Concurrency** — A symbolic link is file content to every concurrent operation, and resolution reads the tree the operation already holds. On disk, the no-follow refusal holds at the moment of use, so a symbolic link or junction that another process creates at the same moment, under any case spelling, can't redirect a Lore operation. The exception is a directory another process renames while the walk holds it open, which takes the operation's later writes with it, as [Security](#security-considerations) records.
- **Memory** — An operation resolves each symbolic link node at most once, through at most 16 hops of at most 1023 bytes each. A move's re-check visits only the part in the view of what moved to a shallower depth. Text fragments are small and fetched lazily like other content, and Lore reads at most 1023 bytes of one. What the no-follow walk holds open is bounded per process. The server's text reads in flight are bounded per push and per process, at most 1023 bytes each.
- **Statelessness** — Preserved. No referrer index and no record of written symbolic links: the sentinel at a path carries the only state, and it travels with the working tree. An operation's record of the symbolic links it resolved ends with the operation, and the per-process bounds on what the walk holds open and on the server's reads in flight carry no data from one operation to the next.
- **Determinism** — The tree and its hashes follow from what the commit recorded. Resolution also depends on the session: a target in a linked repository the session can't read, or text that can't be read while offline, is unresolved for that session and gets a sentinel. Because commit respells only the names the session can resolve, a commit made offline or without access to a linked repository can keep, as written, a name that another session would respell, and so store different text. Text can also be valid in its own repository and invalid where that repository is mounted. Resolution depends on the machine as well: a symbolic link that points into a layer resolves only where the layer is configured, and on Windows without the privilege every symbolic link gets a sentinel.
- **Latency** — The no-follow walk costs an open per directory component where the platform has no single-call form, which Windows and older Linux and macOS releases lack; an operation pays it once per directory it keeps open. On Windows, describing a path today takes one query that opens no handle ([`driver.rs`](../../lore-io/src/driver.rs)), and the walk has to keep describing an entry about as cheap, or every scan and every named path pays an open per file. The spec measures scans and named paths, such as `lore file dirty` on 100,000 paths, against the base. A scan reads no sentinel whose size and modified time are those Lore wrote. `lore status --scan` resolves each sentinel and older-client text file it lists, one text read and up to 16 hops each; on Windows without the privilege, that is every symbolic link in the view. A move's re-check during materialization, and the commit's check of the symbolic links in view below a directory moved to a shallower depth, each cost work proportional to the part in the view of what moved, and nothing for any other move; the commit takes text from the entry on disk where the disk holds it. An upgraded server reads one small fragment per symbolic link node its push check finds added or modified, which includes every symbolic link below any moved or renamed directory, at any depth, and nothing below a directory renamed in place with its content unchanged. The spec measures a push that adds 50,000 symbolic links, and the rename and the move to a shallower depth of a large directory of them.

## Migration Plan

No migration of stored data: this proposal assumes no existing node sets bit 13.

1. **Servers first.** An upgraded server validates symbolic link text on push. Operators upgrade servers before clients start committing symbolic links. Nothing enforces the order, and clients don't rely on it: they check text before they commit or write.
2. **Clients.** Teams upgrade clients at their own pace. The release notes warn that while a team mixes versions, an older client turns a symbolic link into a regular file whenever it commits a change that stages it, including a merge, a move or a copy, not only an edit.

| | Older server | Upgraded server |
|---|---|---|
| **Older client** | As today. Reads symbolic links as text files; any commit that stages one converts it. | As today, apart from one refusal. Reads symbolic links as text files; any commit that stages one converts it, and the server accepts the regular file. The server refuses a push that moves a symbolic link node the client kept unchanged, outside its view, to where it is invalid. |
| **Upgraded client** | Commits symbolic links. The server doesn't check text; clients do. | Commits symbolic links, with text checked on push. |

**Upgrading in place.** A working tree an older client wrote holds text files at symbolic link node paths. An upgraded client reads each one as an older client's form and reports it unchanged, and `lore reset` on those paths writes the symbolic links. Two instances need a user's hand first, and the release notes say so: one whose root ignore file is a symbolic link fails to load until the user replaces it with a regular file, and Lore refuses one whose Lore directory is a symbolic link until the user moves the directory back into the instance.

**Rollback.** The signals for rolling back are pushes refused over symbolic link text that users can't fix, and sentinels or warnings on content that worked before. A downgraded client, or an older CLI or editor plugin run on an instance an upgraded client wrote, misreads it three ways: its scan skips the symbolic links on disk ([`file_list_item`](../../lore-revision/src/fs/os/mod.rs)), so it sees their nodes as missing; it reads sentinels as modified text files; and it writes through symbolic links and junctions. The release notes tell users to run `lore reset` on the symbolic link paths before running any other command with such a client, which leaves older-client text files at those paths. The tree itself needs no repair: a revision an older client committed holds a regular file, which an upgraded client can turn back into a symbolic link.

## Security Considerations

The trust model doesn't change. Clients still trust the server for graph structure, and this proposal adds symbolic link text to what an upgraded server validates. Clients don't rely on that: every client resolves and checks a symbolic link before writing it, because an older server doesn't check, and an upgraded one checks no revision a push uploads without offering it.

**Threat model.** In scope: crafted repository content from anyone who can push, and a local process that can write to the working tree while a Lore operation runs, including one that swaps a directory for a symbolic link between two steps of the operation, or the Lore directory for a symbolic link between two operations. Out of scope: a process that can write inside the Lore directory or the stores, since it can already change what Lore reads and writes; a process that mounts a file system inside the working tree on Linux or macOS, which needs privilege or yields a mount that by default only the user who made it can reach; and an administrator of the machine.

- **A crafted revision** can carry text that is absolute, climbs above its boundary, names `.lore` or `.urc`, or names a Windows device. Lore refuses such text at commit and push, and resolution finds it invalid, so materialization writes a sentinel instead.
- **Revisions a push only uploads**, a new branch's starting revision and a merge's other line, pass no server check, so a crafted client can place invalid text in one. Every client finds that text invalid before writing it, so it reaches no disk.
- **A move to a shallower depth** can't carry a symbolic link out of the instance on disk. An upgraded server checks every symbolic link below a moved or renamed directory on push and in its fast-forward merge, and materialization re-checks the symbolic links in the view that a revision moves to a shallower depth, whatever made the revision.
- **A directory renamed during an operation.** Where the walk holds a directory open, a process that renames or moves it out of the instance mid-operation takes the operation's later writes with it, into that directory. That is the one residual gap in the in-scope local threat. It exists on every platform, since Lore lets other processes rename the directories it holds open.
- **Reading or writing through a symbolic link** is the failure behind the case-folding attacks in the Motivation. Every working-tree operation, in existing code as in new, refuses to pass through any symbolic link or junction, whatever its case spelling and whoever created it, and on Windows through any mount-point reparse point, so neither a crafted tree nor an entry already on disk can redirect a read or a write. Continuous integration keeps later code to the rule.
- **The Lore directory** can't be swapped for a symbolic link or junction to redirect Lore's own state: Lore reaches it from the instance root without following one, and refuses an instance where it is one.
- **A symbolic link ignore file** would let clients read different rules. Lore refuses one at the root ignore file's path and fails a load that meets one on disk.
- **A sentinel** is a regular file holding text, so it can't lead anywhere, and Lore honors one only at a symbolic link node's path when it matches that node.
- **A link's or a layer's mount point** bounds the `..` of the symbolic links inside it, so a symbolic link in linked or layered content can't climb out of its mount point into the outer repository.
- **A linked repository** stays out of reach where the session may not read it: the symbolic link is unresolved there, and the text reveals nothing beyond what the parent repository already holds.
- **Junctions.** Lore never writes one from the tree, so nothing Lore writes from the tree holds an absolute path that a copy, a restore or a move could leave pointing into another instance. A junction a user creates is read as a path when staged, and stops the no-follow walk like a symbolic link. A copy-on-write instance clone copies it as it is, still pointing into the source instance, and the walk stops at it in the copy too.
- **An older client** on an instance an upgraded client wrote writes through symbolic links and junctions, as it does today. The release notes direct users to reset those paths first.
- **A symbolic link to an ancestor directory** stays inside the repository. Only external tools that follow symbolic links can loop on it.

## Privacy Considerations

Symbolic link text is a relative path inside the repository, which the repository's paths already reveal. Lore turns absolute text inside the instance into relative text and refuses any other absolute text, so Lore stores no user's home directory or machine layout. Lore writes no junction from the tree, so no absolute path reaches the disk from the tree either. A sentinel holds only the node's stored text, or its content address, and a reason. Warnings name repository paths only. No telemetry changes.

## Risks and Assumptions

**Assumptions**

- **Assumption:** the symbolic links that matter point inside the repository: framework bundles, library chains, SDK layouts. — *invalidated if:* important content needs absolute targets or targets in another repository that isn't linked.
- **Assumption:** no caller of the revision tree API passed the full POSIX mode of a symbolic link or a device, which sets bit 13, so no existing node sets bit 13. — *invalidated if:* a repository holds nodes written that way; after an upgrade they read as symbolic links, and those whose content isn't valid text get sentinels on disk.
- **Assumption:** a target is rarely removed, moved or renamed while symbolic links that point at it are on disk, so best-effort materialization for target changes is acceptable. — *invalidated if:* a workflow such as SDK version updates regularly leaves dangling symbolic links that users have to reset by hand.
- **Assumption:** Windows machines that need symbolic links can enable Developer Mode or grant the privilege. — *invalidated if:* build agents that consume such content can do neither, in which case a later proposal can add [junctions](#junctions-for-directory-targets-on-windows) for directory targets.
- **Assumption:** under Developer Mode, without the privilege, Lore can create a symbolic link in a directory it reached through the no-follow walk, without passing through a junction swapped in above it. — *invalidated if:* the only form open to an unprivileged process resolves a whole path, so a junction swapped in above the new symbolic link could redirect where Lore creates it.
- **Assumption:** 16 hops and 1023 bytes are enough for real content. — *invalidated if:* a mirrored depot or SDK holds deeper chains or longer targets.

**Risks**

- **Risk:** an older client converts symbolic links into regular files when it commits a merge, move, copy or edit that stages them. — *mitigation:* accepted. The release notes and the upgrade order narrow the window; an upgraded client can turn them back.
- **Risk:** an older client, or an older CLI or editor plugin, run on an instance an upgraded client wrote, sees symbolic links as deleted, commits sentinels as text, and writes through symbolic links and junctions. — *mitigation:* the release notes direct users to `lore reset` the symbolic link paths before any other command; today's older clients honor no marker that could refuse such an instance.
- **Risk:** mixed versions last well beyond a rollout where teams pin client versions for months, and editor plugins ship their own `lore.dll` ([ADR-00025](../developing/decisions/00025-service-version-compatibility.md)); the version handshake that could refuse an older one is still proposed. — *mitigation:* accepted, as for the conversions above. The release notes name the pinned-plugin case, and an upgraded client can turn converted files back.
- **Risk:** an older server's fast-forward merge turns a symbolic link into a regular file when the other side set the same file's executable bit, as [Compatibility](#compatibility) describes. — *mitigation:* accepted; servers upgrade first, and an upgraded client can turn the file back.
- **Risk:** a repository where someone already staged a symbolic link by name holds a copy of its target there. After the upgrade, the symbolic link still on disk reads as a change of type, and for a directory the next commit replaces the recorded subtree with a symbolic link node. — *mitigation:* the release notes describe it; a user who wants to keep the copy replaces the symbolic link on disk with the directory before committing.
- **Risk:** an instance whose root ignore file is a symbolic link today fails to load after the upgrade, and Lore refuses one whose Lore directory is a symbolic link. — *mitigation:* each error names the path and says what to replace; the release notes say so.
- **Risk:** a tool reads a sentinel where it expected a file. — *mitigation:* accepted. The sentinel's text names the reason, so the failure is readable; without it the tool would find nothing at the path.
- **Risk:** the no-follow walk refuses writes beneath symbolic links or junctions users created themselves inside the working tree, such as a directory linked to another drive, and on Windows beneath a volume mounted in a folder there. — *mitigation:* intended. The refusal names the path as a local change. Versioning such a directory needs its symbolic link replaced by the directory or by a versioned symbolic link, and a volume can hold the instance itself rather than be mounted inside it.
- **Risk:** where a directory and a symbolic link replace each other and the platform can't swap them in one step, as for a directory symbolic link on Windows, a crash between the two steps leaves the path empty. — *mitigation:* accepted. Status shows the node as missing rather than recording anything, and `lore reset` writes it.
- **Risk:** the per-component walk slows working-tree operations on Windows. — *mitigation:* the walk shares its opens across the directories an operation works in, within a per-process bound, and the spec measures the cost against the base before the change ships.
- **Risk:** existing clones that hold untracked symbolic links show new untracked entries after the upgrade. — *mitigation:* release notes. Ignore files exclude them.
- **Risk:** on a Windows machine without Developer Mode or the privilege, every symbolic link is a sentinel, so content that needs a directory symbolic link, such as a framework bundle's `Headers`, can't be traversed there. — *mitigation:* accepted. The warning names Developer Mode, and macOS and Linux consume most of the content the Motivation names.
- **Risk:** on Windows, a deep instance path joined with long text exceeds the 260-character `MAX_PATH` limit some tools have ([naming files](https://learn.microsoft.com/en-us/windows/win32/fileio/naming-a-file)). — *mitigation:* accepted; the text limit bounds Lore's part.
- **Risk:** on a case-sensitive file system, renaming a target only in case leaves the symbolic links on disk that point at it dangling, though the tree still resolves them. — *mitigation:* accepted as a file-system difference. `lore reset` writes them again.

## Drawbacks

- Reading a symbolic link's target needs its text fragment, so status and materialization fetch one small fragment per symbolic link they resolve.
- A Windows working tree differs by machine: without the privilege, every symbolic link is a sentinel.
- Moving a target breaks every symbolic link that points at it, because Lore keeps no referrer index.
- A symbolic link on disk isn't updated when its target changes, so it can dangle until Lore writes it again.
- Every working-tree operation pays for a per-component walk where the platform lacks a single-call form.
- A user can't turn a symbolic link into a regular file that holds the same bytes as its text in one commit through the working tree, because Lore reads that file as an older client's form, which is unchanged.
- Editing a sentinel or an older client's text file and committing replaces the symbolic link with a regular file, where Git with `core.symlinks` false keeps the recorded type.

## Alternatives Considered

### Target as a node ID

The symbolic link stores its target node's ID in the node record, in the `child` field or in place of the address, so Lore never parses or checks a path.

*Rejected because:* a symbolic link that passes through another one names no node. In a framework bundle, `Headers -> Versions/Current/Headers` crosses the symbolic link `Versions/Current`, which has no children in the tree, so no node `Versions/Current/Headers` exists to point at. Lore could store only the node at the end of the chain, `Versions/A/Headers`. That loses the `Current` indirection, so repointing `Current` no longer moves `Headers`, and the text on disk differs from what the tools and the source depot hold. Node IDs carry two further costs. An ID is a slot in the tree that a later add reuses after a removal, from the node block's free list ([`block.rs`](../../lore-revision/src/state/block.rs)), so a symbolic link to a removed node would silently point at an unrelated one unless every node also carried a generation counter. And merge, cherry-pick and graft move nodes between trees whose IDs differ, so each would have to translate every target.

### Target text in the node block's name table

The text sits beside the node names in the block's name table, with its offset and length in the node.

*Rejected because:* the address would name no fragment. Every path that treats a file's address as content (fetch, prefetch, push validation, obliteration) would have to skip symbolic link nodes, an older server would refuse the push as missing a fragment, and an older client would fail to fetch it. A fragment makes the node an ordinary file to all of them, gives older clients a readable text file, and lets the revision tree API pass the text by address.

### A low mode bit as the flag

Mark a symbolic link with bit 1 or bit 2 of `mode`, next to the executable bit.

*Rejected because:* the revision tree API already stores POSIX permission numbers in those bits. Every node it wrote with 0o644 or 0o755 has bit 2 set, and one written with 0o666 has bit 1 set, so those files would read as invalid or broken symbolic links after the upgrade, and no rule tells them apart from real ones.

### Target path from the repository root

The text names the target from the root, with no `..` at all.

*Rejected because:* a tree-level move of a directory that holds both a symbolic link and its target, such as a framework bundle, breaks the bundle's internal symbolic links. The text also differs from what tools wrote on disk.

### Checking ancestors instead of a per-component walk

Before each operation, confirm with a separate check that no directory above the path is a symbolic link or junction, then act on the path string.

*Rejected because:* a symbolic link created between the check and the use redirects the operation. The per-component walk leaves no such window.

### Junctions for directory targets on Windows

Without the privilege, write a junction for a directory target, since Windows creates one without a privilege ([`conformance.rs`](../../lore-io/tests/unit/conformance.rs)), and a sentinel only for a file target.

*Rejected because:* a junction stores an absolute path: its reparse data has no flag for a relative one, where a symbolic link's has ([`REPARSE_DATA_BUFFER`](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/ntifs/ns-ntifs-_reparse_data_buffer)). After a plain copy, a restore or a change of drive letter, a junction leads into another instance, as when a build farm copies one prepared working tree to each agent, which breaks Goal 3 for every tool but Lore. Keeping junctions pointing into their own instance would mean re-creating them whenever an instance is registered at a new path, by `lore repository update-path`, an instance move or a copy-on-write instance clone: a walk of the tree at every registration, even one with no symbolic links, amendments to both of those proposals, and ordering against commands running in the instance. Build tools that canonicalize paths would also see the instance's absolute location. A later proposal can add junctions if Windows machines without Developer Mode turn out to need directory symbolic links.

### An instance-local record of unwritten symbolic links

Record each symbolic link node Lore leaves off disk in the instance's records, beside the modified-time records of [ADR-00029](../developing/decisions/00029-instance-local-modified-time-records.md), instead of writing a sentinel.

*Rejected because:* every materialization path would have to keep the record exact, and a copy of the working tree made outside Lore would lose it. A sentinel keeps the state at the path, where any copy carries it.

### A server rule against older clients' conversions

An upgraded server refuses a push in which a symbolic link becomes a regular file holding the same content.

*Rejected because:* the conversion only happens while a team mixes client versions during a rollout, which the release notes cover, and the rule would add a refusal that an older client can clear only by upgrading.

### Status quo

Keep skipping symbolic links.

*Rejected because:* the content in the Motivation can't be versioned, and staging a named symbolic link keeps recording a copy of its target.

## Prior Art

- **Git** stores a symbolic link as a blob holding the target text, with its own mode, `120000`. With `core.symlinks` false, Git materializes it as a small plain file containing that text, and keeps the recorded type when that file is edited and committed ([git-config](https://git-scm.com/docs/git-config#Documentation/git-config.txt-coresymlinks)). Older Lore clients write a symbolic link the same way, but don't keep the type. Git doesn't restrict where a target leads and enforces safety at materialization, and the CVEs in the Motivation show the cost of that, so this proposal restricts the stored text as well. Since 2.32, Git ignores a `.gitignore`, `.gitattributes` or `.mailmap` that is a symbolic link ([release notes](https://github.com/git/git/blob/master/Documentation/RelNotes/2.32.0.adoc)); Lore refuses one at its root ignore file's path instead, since it fails a load it can't use rather than drop rules.
- **Perforce** versions a symbolic link as a `symlink` file type ([base file types](https://help.perforce.com/helix-core/server-apps/cmdref/current/Content/CmdRef/file.types.synopsis.base.html)).
- **Operating systems** limit how many symbolic links one path resolution follows: 40 on Linux ([path_resolution(7)](https://man7.org/linux/man-pages/man7/path_resolution.7.html)), 32 on macOS ([`param.h`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/param.h)), and 63 reparse points per path on Windows, 31 when targets are fully qualified paths ([reparse points](https://learn.microsoft.com/en-us/windows/win32/fileio/reparse-points)). The hop limit of 16 stays well below all of them, so a chain Lore resolves within 16 hops stays within every platform's limit.
- **Lore itself** has two earlier traces. `NodeFlagsV2::SymbolicLink` in the previous node block format, which the reader converts from and whose flag the conversion drops, and `NodeExtFlags::Symlink`, which marks a symbolic link created through a virtual clone as local content ([`block.rs`](../../lore-revision/src/state/block.rs)). Neither versions a symbolic link.

## Unresolved Questions

None. Follow-up work:

- Unicode normalization: names compare after lower-casing only, as tree lookups do ([`hash_string`](../../lore-storage/src/hash.rs)). Treating names that differ only in Unicode normalization, as macOS tools can write them, as the same name would change which node such a name resolves to where both forms exist, and the spelling a commit stores, so it needs its own decision. It doesn't change the format this proposal fixes.

## Appendix: Implementation requirements

This appendix holds the implementation requirements that keep the guarantees of [Proposed Design](#proposed-design), and the current code those guarantees rely on, so that the specification and plan start from them and none is lost between the proposal and the implementation. A specification can meet a guarantee another way, as long as it says which requirement it replaces, and why the guarantee and every section that relies on the requirement still hold.

### Comparing versions of a node

These keep the guarantees of [The symbolic link node](#the-symbolic-link-node) and [Merge](#merge).

- Today `mode_changed` compares the flags of `NodeFileMode::SUPPORTED`, the executable bit and the unmergeability decision ([`util/fs.rs`](../../lore-revision/src/util/fs.rs)), and `NodeChangeState::differs_from` compares the content hash and those flags ([`change.rs`](../../lore-revision/src/change.rs)). Status, commit, merge and materialization rely on them. Every comparison of two versions of a file node treats a change of the flag as a change.
- The graft reconcile of ADR-00021 skips a child whose address matches. It compares the flag as well, so it doesn't skip a change of type at the same address.
- Today `merged_mode` takes every bit of the mode but the unmergeability decision from the side that changes the executable bit, or from the target where neither does, and the decision by its own rule ([`change.rs`](../../lore-revision/src/change.rs)). It never takes the symbolic link flag by that rule: a change of type on either side is a conflict, as [Merge](#merge) describes.
- The thin-client server's three-way auto-resolve, `try_auto_resolve_conflict` ([`branch.rs`](../../lore-revision/src/branch.rs)) reached from `run_three_way` ([`revision_diff.rs`](../../lore-server/src/grpc/thinclient/v1/revision_diff.rs)), treats a symbolic link node as a conflict wherever it would otherwise merge content.

### Reading the text

These keep the guarantees of [Target text](#target-text) and [Push](#push).

- The immutable store's `get` returns an address's whole payload ([`immutable_store.rs`](../../lore-storage/src/immutable_store.rs)), so the read of a symbolic link node's text stops after 1024 bytes instead. Content longer than the node's size or than 1023 bytes, and an address that names a list of fragments rather than one fragment, make the node invalid.

### Reading entries from disk

These keep the guarantees of [Reading a symbolic link from disk](#reading-a-symbolic-link-from-disk), [Staging](#staging) and [Sentinels](#sentinels).

- Lore matches absolute text against both the instance root's registered path and its final path, the path with every symbolic link, junction, substituted drive and mount above it resolved, so text written through either names the instance.
- Text read on Windows takes `\` as a separator before Lore resolves it.
- Naming a path today follows symbolic links through `stat` and `read_dir` in `list_path` ([`fs/os/mod.rs`](../../lore-revision/src/fs/os/mod.rs)); naming a path describes the entry itself.
- A scan compares a file's size with its node's size before anything else (`file_modification` in [`state.rs`](../../lore-revision/src/state.rs)). A sentinel's size is never the text's length, and a symbolic link on Windows reports size 0, so for those the scan compares the entry's size with the size Lore gave it when it wrote it, computed from the node's text and the format's fixed lines or recorded beside the time, and then the modified time materialization recorded ([`realize.rs`](../../lore-revision/src/fs/realize.rs)). A symbolic link on Linux and macOS reports its text's length, so the existing first check holds for it.

### Checking a commit

These keep the guarantees of [Commit](#commit).

- The commit already processes only the staged nodes, and checks a symbolic link node when it processes that node's content, so the check adds no walk apart from the symbolic links in view below a directory moved to a shallower depth.
- For a path the view excludes, the commit takes the staged content hash and reads nothing (`commit_file` in [`commit.rs`](../../lore-revision/src/commit.rs)), which is why the commit leaves a merge's out-of-view nodes to the push check.
- The commit takes a symbolic link's text from the entry on disk where the disk holds it — the symbolic link's own text, a sentinel's second line, or an older client's file — and fetches only where a sentinel holds an address.

### Checking a push

These keep the guarantees of [Push](#push).

- The server finds the symbolic link nodes to check in the diff it already walks to collect a push's new fragments ([`collect_new_fragments`](../../lore-revision/src/state.rs)). From now on that diff compares a node's mode as well as its address, so a change of flag at the same address counts as a modification.
- That diff pairs children by the hash of their lower-cased name, so every node below a directory that moved, or was renamed other than in case, comes through as added. A directory renamed in place comes through beside a vanished sibling with the same address, which proves every node below it unchanged, so the server reads no text below it.
- Today the server verifies a pushed revision's fragments against that revision's own parents ([`branch_push.rs`](../../lore-server/src/grpc/handlers/branch_push.rs)). Where the parent isn't the branch's latest revision, as in a force push, the symbolic link check takes a second diff, against the branch's latest.
- The immutable store reads one address per call. The server batches the text reads as it batches the existence checks it already runs, and bounds the reads in flight per push and per process.
- The server sets a new branch's latest revision to its branch point without checking it (`create_at` in [`branch.rs`](../../lore-revision/src/branch.rs)), and the client creates a branch before it uploads the branch point's revision when that revision is unpushed work on the parent branch. A push also uploads the revisions of a merge's other line without offering them (`collect_divergent_history` in [`branch/push.rs`](../../lore-revision/src/branch/push.rs)). Neither kind of revision passes the check.

### Resolving

These keep the guarantees of [Resolution](#resolution).

- An operation keeps the result of each symbolic link node it resolves until the operation ends, so a repository's symbolic links cost at most one resolution each per operation, however many chains pass through them.

### The no-follow walk

These keep the guarantees of [No-follow working-tree access](#no-follow-working-tree-access) and [Windows](#windows).

- Code that passes whole paths today includes the file system provider (`rename` in [`fs/os/mod.rs`](../../lore-revision/src/fs/os/mod.rs) joins both paths to the root and renames by path), commit hashing (`content_source` in `commit_file`, [`commit.rs`](../../lore-revision/src/commit.rs)), ignore-file loading (`load_filter` in [`repository.rs`](../../lore-revision/src/repository.rs)), removal (`remove_recursive_keeping_repositories` in [`fs/os/mod.rs`](../../lore-revision/src/fs/os/mod.rs)), and the way Lore finds its Lore directory (`get_dot_lore_path` in [`repository.rs`](../../lore-revision/src/repository.rs)). The implementation makes the walk the only way to reach the working tree and the Lore directory, through one working-tree path type and a lint that rejects path-string access.
- Linux provides the walk with `openat2` and `RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS` from kernel 5.6 ([openat2(2)](https://man7.org/linux/man-pages/man2/openat2.2.html)), macOS with `O_NOFOLLOW_ANY` ([`fcntl.h`](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/sys/fcntl.h)), Windows by opening each component relative to its parent directory's handle ([`NtCreateFile`](https://learn.microsoft.com/en-us/windows/win32/api/winternl/nf-winternl-ntcreatefile)), and older releases by opening one component at a time with `O_NOFOLLOW`.
- On Windows the walk stops at every name-surrogate reparse point and every mount-point reparse point. It opens any other reparse point as the file it presents, as the copy-on-write instance clone already does ([`clone/entry.rs`](../../lore-io/src/clone/entry.rs)).
- The walk keeps the directories an operation works in open, to share the per-component opens, within the per-process bound. On Windows it opens them sharing delete access, so other processes may rename them.
- Describing a path on Windows today costs one `GetFileAttributesExW` that opens no handle (`stat` in [`driver.rs`](../../lore-io/src/driver.rs)). The walk keeps a describe about that cheap, for example by querying a name relative to a directory it holds.
- Under Developer Mode, `CreateSymbolicLinkW` takes a path. The spec chooses how creation keeps to the no-follow rule, for example by creating the symbolic link relative to a directory handle the walk holds, which the Developer Mode assumption in [Risks and Assumptions](#risks-and-assumptions) covers.
- Where a directory and a symbolic link replace each other, Lore swaps them in one step with `renameat2` and `RENAME_EXCHANGE` on Linux ([rename(2)](https://man7.org/linux/man-pages/man2/rename.2.html)) and `renamex_np` with `RENAME_SWAP` on macOS ([rename(2)](https://github.com/apple-oss-distributions/xnu/blob/main/bsd/man/man2/rename.2)), where the file system supports them.
