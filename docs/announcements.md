# Announcements

News from the Lore project: launches, milestones, and updates from the team. Posts are listed by date, newest first. For what changed in each release, see the [release notes](release-notes.md); for where Lore is headed, see the [roadmap](roadmap.md).

<!--
  New post: copy the template below, paste it directly under this comment block
  (above the newest post) so the page stays newest-first, and fill it in.

## Post title in sentence case

*Month D, YYYY*

One or two sentences that say what's being announced and why it matters.

### Section heading

Body text. Link to docs pages with relative paths, such as [the FAQ](faq.md).

- Key point one
- Key point two

> [!TIP]
> Optional callout: where to try it, how to give feedback, or what's next.

---
-->

## Open source release of Lore Desktop, VS Code plugin, and more

*December 1, 2026*

Hi all,

We're pleased to announce a new milestone for [Lore](https://lore.org/), our next-generation open source version control system. We're open sourcing Lore Desktop, along with the Epic Design System (EDS) so your extensions can match the app's look and feel. We're also adding a new open source Lore plugin for Visual Studio Code.

### Lore Desktop

Lore Desktop is a visual client for browsing and managing your Lore repositories on disk, available for Windows, macOS, and Linux. Until now, it's only been available as a binary. Today, it's **fully open source** under the MIT license, with the same contribution guidelines (DCO) as the rest of Lore.

We hope this initiative means that the community will contribute to and build on a client together, creating a better solution for everyone.

This release also adds a [flexible plugin system and SDK](https://epicgames.github.io/lore-desktop/plugins/getting-started/), so as well as modifying the source, you can extend the existing binaries with plugins — including custom pages, tabs, panels, and workflows — built with the same SDK and Lore Plugin CLI our own features use.

- [Download Lore Desktop](https://github.com/EpicGames/lore-desktop/releases)
- [View the Lore Desktop source](https://github.com/EpicGames/lore-desktop)

### Epic Design System

To help your extensions to Lore Desktop look native, we're also **open sourcing the Epic Design System (EDS)** under the MIT license.

EDS is the design system and component library Epic uses internally to build many of our applications, including Lore Desktop. It covers React components, design tokens, icons, and fonts, so your modifications and plugins can use the same components as Lore Desktop itself.

EDS isn't accepting external contributions, issues, or PRs at this time, but we'll keep the community informed if that changes.

- [View the EDS npm packages](https://www.npmjs.com/org/epicgames)
- [View the EDS source](https://github.com/EpicGames/Epic-Design-System)

### Lore VS Code plugin

The new Lore VS Code plugin brings Lore version control into Visual Studio Code, providing an **out-of-the-box interface** for developers working in the editor, together with the ability to extend it and contribute to its source.

Unreal Editor for Fortnite developers already use a version of the plugin to track and manage Verse code changes. This generalized version is for use with any Lore repo; it's **fully open source** under the same terms as the rest of Lore (MIT, DCO), and available on the [Visual Studio Marketplace](https://marketplace.visualstudio.com/items?itemName=EpicGames.lore-vs-code-plugin).

The plugin features **live change tracking**: changed lines are highlighted as you type, and files are marked as added, modified, or deleted.

You can also **see what changed and when** with side-by-side diffs, a Branch History panel, and read-only views of older file versions.

- [Install the Lore VS Code plugin](https://marketplace.visualstudio.com/items?itemName=EpicGames.lore-vs-code-plugin)
- [View the Lore VS Code plugin source](https://github.com/EpicGames/lore-vs-code-plugin)

We hope you find these additions to Lore useful. We're happy to hear your feedback — let us know what you think.

---

## Lore plugin comes to Unreal Engine with UE 5.9 Preview 1

*November 19, 2026*

Hi all,

As of the release of UE 5.9 Preview 1 today, Lore is now available directly in Unreal Engine through the new Lore plugin. Track and manage project changes from the editor, with support for local or self-hosted Lore servers.

Plus, with new Python and Unreal MCP integrations, extend version control beyond the editor UI. Enable AI agents to interact with source control, automate repetitive tasks, and manage project changes through scripts, giving you greater flexibility to work the way you want.

Please note that the plugin is **experimental** as of this preview release. Expect rough edges, and let us know what you run into.

Follow the [Getting started with Lore for Unreal Editor](tutorials/getting-started-with-lore-for-unreal-editor.md) tutorial to get started.

---

## Summer break

*June 26, 2026*

Hey everyone! Epic is heading into summer break, so most of us will be offline for the next two weeks.

That means we'll be slower on issues, PRs, and discussions for a bit. But don't stop on our account! We'll catch up on everything once we're back, including an update on where we stand with accepting PRs.

And please keep the conversation in Discord going! There's already been a lot of great discussion and we'd hate to lose the momentum. And honestly, some of us probably won't be able to stay away anyway.

Thank you all! Enjoy your summer, and we're looking forward to continuing to work on Lore with you when we get back on the 13th.

---

## Thank you, and an update on pull requests

*June 21, 2026*

First of all, thank you all for the incredible response and engagement since the announcement.

In just a few days, Lore has already passed 5,000 GitHub stars, and we've been amazed by the enthusiasm from the community.

Not only have you been filing thoughtful feature requests and high-quality bug reports, but many of you have already started contributing code and opening pull requests. Seeing contributors jump in so quickly has been exciting for the entire team.

Speaking of pull requests: as many of you have guessed, we're developing Lore internally using Lore itself.

We're currently putting the finishing touches on our GitHub ↔ Lore roundtrip workflow, with a particular focus on preserving contributor attribution throughout the process. We're close and expect to have this ready soon.

We know several of you are eager to get your contributions merged, and we appreciate your patience. In the meantime, please keep open PRs up to date with `main` where possible to help minimize merge conflicts.

We've also been impressed by the quality of the discussions so far. From workflows and performance to tooling and integrations, the feedback has been thoughtful, constructive, and incredibly valuable.

Thank you again for helping us get Lore off to such a strong start. We're excited to continue building in the open and look forward to growing Lore together with the community.

---
