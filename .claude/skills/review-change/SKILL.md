---
name: review-change
description: Must be used before submitting any change to Lore, and to review another author's change. Reviews the change adversarially, in a fresh session, against code-review.md and the standards it names. On your own branch it fixes the findings that have one obvious fix, reports the rest, and says when to review again; on another author's change it reports the findings by severity.
argument-hint: [branch; default the current branch]
---

# Review change

The procedure for a review, by the rules in `docs/developing/code-standards/code-review.md` and the standards it names. With no argument, review the current branch against its parent. With `<branch>`, review that branch, another author's change.

## Step 1: Establish the change

Find the branch, its base revision and the change's description. Record the revision that every finding refers to, and whether the working tree holds changes beyond it. Compare with the base, not with the parent's latest revision, which also holds newer changes.

- **Your own branch:** `lore branch info` names the parent. `lore branch diff <parent>` lists the committed changes and names the base, and `lore status` lists the uncommitted ones: review both.
- **Another author's branch:** check it out in an instance of its own, not in your working tree, with `lore clone <remote-url> <path> --branch <branch> --use-shared-store`. `lore branch diff <parent>` there names the base. Where the branch changes its own review rules, in `.claude/`, `docs/developing/`, or the README or template of `docs/proposals/`, check those changes yourself against the base's.
- **With git:** use `git merge-base`, `git diff --name-only <base>`, `git status` and `git worktree add`.

## Step 2: Review in a fresh session

You must spawn a subagent to review: the context that wrote the change confirms what the author meant, not what the code does. Give it this prompt word for word, with each `<field>` filled in. Add no instructions, and no reasoning behind the change.

```text
You are the reviewer of a change to Lore. In the instance below, not in another checkout,
read in full `docs/developing/code-standards/code-review.md`, every standard its Guidance
names, and `.claude/skills/lore-development/SKILL.md`, but skip the skill's own review step.
Follow every step of "How to review", performance and allocations first, and report as
"Reporting findings" describes. Start the report with "Read", what you read, and
"Performance", each path you checked, its cost and allocations against the base and what
you found, or that no changed code repeats. Don't report a settled decision as a finding,
except for a missing ADR: ask about it after the findings.

Instance: <path>
Branch: <branch>
Base: <revision>
Revision: <revision, and any uncommitted changes to review as well>
Description: <text or file>
Settled decisions: <the user's, or an accepted ADR's or LEP's, and where each is recorded>
Earlier findings: <from earlier reviews and comments on the change>
Look at these as well: <parts of the change or questions>
```

For a change to a proposal in `docs/proposals/`, new or edited, spawn a second subagent beside it, with the same fields, to follow the instance's `.claude/skills/review-lep/SKILL.md`. Report its Required, Recommended and Optional findings after the others.

## Step 3: Verify the findings

1. Where *Read* or *Performance* lacks anything the prompt asks for, repeat Step 2 once with a new subagent. If it's still missing, the change isn't reviewed: stop, and tell the user what's missing.
2. Check each finding against the code yourself. Drop one the code doesn't support, and say why. Don't add one you haven't checked.

## Step 4: Match tracked work

When `context/team-workspace.md` exists, search the open and deferred work items it describes for each finding. Refer to the item that covers one: don't fix or file it again. A deferred finding stays deferred unless the user decides otherwise. Without the file or access, say that you skipped this step.

## Step 5: Act on the findings

### Your own branch

1. Fix each finding that has one obvious fix. A defect's fix must start with a test that fails without it.
2. Build and run the tests the fixes touch, as the `lore-development` skill describes.
3. Report the rest to the user by severity, with the options for each and the one you recommend, and the questions.
4. File each finding left for later as a work item, where Step 4 found any to search.
5. When the change has a CR, update the Review line of its description after each review.
6. After you fix a High or Medium finding, review again from Step 1 with a new subagent. Otherwise, stop once the fixes are in.

### Another author's change

1. Report the findings in the conversation by severity, then the questions. Don't change the author's code.
2. Post them to the review only when the user asks: one comment per severity, with the revision reviewed at its top. Refer to a point an existing comment already makes, and don't repeat it.
