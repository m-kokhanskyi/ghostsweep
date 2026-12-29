# ghostsweep

ghostsweep cleans up what dead Claude Code sessions leave running: dev servers, Android emulators, iOS simulators, virtual machines, docker compose stacks, build output in git worktrees, and the worktrees themselves.

This plugin connects Claude Code to the ghostsweep program. It has two parts:

- A `SessionEnd` hook. It hands the ID of the ending session to ghostsweep, which cleans at once what an archived or deleted session left. A session that only ended is not dead yet, so its things stay until the timer of ghostsweep finds them due.
- A `/ghostsweep` skill. Claude runs `ghostsweep status` and tells you what is still running from old sessions, what will be cleaned, and why.

## Before you install

The plugin needs the ghostsweep program and does not install it. Without the program the hook does nothing, and the skill tells you that it is missing.

Follow the [install section](https://github.com/m-kokhanskyi/ghostsweep#install) of the project. It has commands for macOS, Linux and Windows. **`ghostsweep install` turns cleaning on**: from then on the program runs every 15 minutes, with or without this plugin. Run `ghostsweep disable` to only get reports.

The hook looks for `ghostsweep` on your PATH, then in `~/.local/bin`, then in `~/.cargo/bin`.

## Examples

Ask Claude:

- "What is still running from my old sessions?"
- "Why was my emulator not cleaned up?"
- "What did ghostsweep delete today, and which session was it from?"

Or type `/ghostsweep`.

## What it stops and deletes

ghostsweep stops processes, emulators, simulators, virtual machines and docker compose stacks of dead sessions. It moves build output and unused worktrees of Claude Code to the trash. A worktree goes after 30 days without use, **also with uncommitted changes or commits you never pushed**, and its local branch 7 days later.

`ghostsweep restore` brings build output back for 24 hours and a worktree for 7 days. Stopped processes have to be started again.

What is unclear is kept, and a session that is working or waiting for you is not touched. The [full rules](https://github.com/m-kokhanskyi/ghostsweep#what-gets-cleaned-and-when) say when each thing is cleaned and how to keep it.

The skill only reads. It tells Claude not to clean, turn on or install anything unless you ask for it.

## What it reads and sends

The hook and the skill start the local ghostsweep program and contact no server themselves.

To know which sessions are dead, the program reads the session records of Claude Code on your computer. From a transcript it uses the time and the directory of the last message and which Claude app wrote it, not what the message says.

The program contacts two servers:

- GitHub, once a day, to install a new release of itself. `auto_update = false` in the config turns this off. A copy from Homebrew is left to `brew upgrade`.
- Sentry in the EU, for error reports and usage numbers. This is on by default. They never hold paths, names, commands of processes or an ID. `telemetry = false` in the config or `DO_NOT_TRACK=1` turns this off.

The [privacy policy](https://github.com/m-kokhanskyi/ghostsweep/blob/main/PRIVACY.md) lists everything that is sent.

## Problems

- `ghostsweep log --since 1d` shows every action and its reason.
- `ghostsweep status --all` also shows what is kept.
- Report a bug in the [issues](https://github.com/m-kokhanskyi/ghostsweep/issues), and a security problem in a [private report](https://github.com/m-kokhanskyi/ghostsweep/security).

License: MIT or Apache-2.0.
