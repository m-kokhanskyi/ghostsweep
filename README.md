<div align="center">

<img src="assets/icon.svg" width="160" alt="A straw broom sweeping out files, folders and emulators">

# ghostsweep

**Cleans up what dead AI coding sessions leave running.**

Dev servers, Android emulators, iOS simulators, virtual machines, headless browsers, docker compose stacks, gigabytes of build output in git worktrees, and the worktrees themselves.

[![CI](https://github.com/m-kokhanskyi/ghostsweep/actions/workflows/ci.yml/badge.svg)](https://github.com/m-kokhanskyi/ghostsweep/actions/workflows/ci.yml)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](LICENSE-MIT)
![Platforms: macOS, Linux, Windows](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey)
![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange)

<img src="assets/resources.svg" width="820" alt="The resources tab: two archived sessions with dev servers and build output to clean, and a running session that is kept">

</div>

## Why

Coding agents such as Claude Code start heavy things and forget them. You archive the session, but its dev server, its emulator and its 400 MB of build output stay. After a few days of parallel sessions the laptop is slow and the disk is full. The author of this tool sometimes gets about 70 GB of dead build output in a single day.

You cannot just kill every `node`: some of them belong to a session that is working right now. ghostsweep knows the difference.

- **It knows the owner.** Claude Code passes its session id to every process it starts, so a process can be tied to the exact session even after its parent is gone.
- **It keeps what is unclear.** If a session's state cannot be read, nothing of it is touched. A session that is working or waiting for you is never touched by a pass.
- **It works by itself.** Once installed it runs every 15 minutes.
- **It updates itself.** Once a day it installs a new release, if there is one.
- **You can undo it.** Deleted build output goes to the trash of your system for 24 hours, a whole worktree for 7 days.
- **It explains itself.** Every decision names a rule, and `ghostsweep log` shows what was done and why.

## Install

### Let your AI agent do it

Copy this into Claude Code, or any other agent that can run commands on your computer:

```text
Install ghostsweep on this computer. It cleans up dev servers, emulators,
docker stacks and build output that old AI coding sessions left behind.
Repository: https://github.com/m-kokhanskyi/ghostsweep

1. Read the "Install" and "What gets cleaned, and when" sections of the README
   there, and tell me in two or three sentences what it will clean up.
2. Ask me whether anything must always stay, such as a shared docker stack,
   a tunnel or my everyday emulator. Write it to [allow] in the config file
   first (see "Configuration"), because cleaning starts with the installation.
   Show me these limits with their defaults, ask which to change, and write all
   of them there too: idle_threshold = "24h" (an open session without activity
   counts as dead), archived_disk_threshold = "1h" and disk_threshold = "3d"
   (build output of archived and of idle sessions), worktree_threshold = "30d"
   (whole worktrees that Claude Code made and nobody uses), simulator_threshold = "24h"
   (macOS only), trash_for = "24h" and trash_limit = "20GB" (how long and how
   much deleted build output can be brought back).
3. Install it with the command for my system. This also turns cleaning on and
   starts a pass every 15 minutes:
   macOS or Linux:
     curl -fsSL https://raw.githubusercontent.com/m-kokhanskyi/ghostsweep/main/install.sh | sh
   Windows (PowerShell):
     irm https://raw.githubusercontent.com/m-kokhanskyi/ghostsweep/main/install.ps1 | iex
   If the ghostsweep command is not found afterwards, fix my PATH.
4. Run `ghostsweep status` and tell me in plain words what the next pass will
   clean, how much disk space that is, and why. Tell me also that deleted build
   output can be brought back with `ghostsweep restore`, and for how long.
   Tell me too that it updates itself (auto_update = false
   stops that) and that it sends error reports and usage numbers to its
   developers, never paths or names (telemetry = false stops that).

Do not run `ghostsweep trust` without my yes.
```

### Or do it yourself

macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/m-kokhanskyi/ghostsweep/main/install.sh | sh
```

Windows, in PowerShell:

```powershell
irm https://raw.githubusercontent.com/m-kokhanskyi/ghostsweep/main/install.ps1 | iex
```

The scripts download the [latest release](https://github.com/m-kokhanskyi/ghostsweep/releases/latest), check its SHA-256, put one binary in `~/.local/bin` (Windows: `%LOCALAPPDATA%\Programs\ghostsweep`) and run `ghostsweep install`, which sets up a launchd agent on macOS, a systemd user timer on Linux, or a scheduled task on Windows. There are builds for Intel and ARM on all three systems.

With Homebrew, on macOS or Linux:

```bash
brew install ghostsweep/tap/ghostsweep
ghostsweep install
```

`ghostsweep install` turns cleaning on. Homebrew's copy does not update itself: use `brew upgrade`.

## What gets cleaned, and when

| Resource | Cleaned when |
|---|---|
| process, emulator, virtual machine (exact owner by env marker) | its session is dead. Installed applications stay, except headless browsers |
| orphan process without a marker (parent gone, older than 10 min) | it runs in a dead session's directory (cwd or a path in argv), and every session there is dead |
| docker compose stack | labelled `claude.session` with a dead session, or working dir inside a linked git worktree whose sessions are all dead; when its containers come from several places, all of those have to be; stopped with `docker compose down`, never `-v` |
| [build output](#build-output) | inside a linked git worktree whose sessions are all archived or deleted and inactive longer than 1 hour (3 days when one was only left idle, or when no session is known there), with no other process working there, and gitignored, and holding no tracked file and no nested git checkout |
| [whole worktree](#whole-worktrees) | made by Claude Code, and not used by anyone for 30 days |
| iOS simulator | booted longer than 24 h while no session is working or waiting, and the state of every session is known |
| hung `am instrument` of a session that is working or waiting, emulator that is kept and stops answering | not for that; only reported |

A session is dead when it is archived or deleted, when no source knows it, or when it is idle longer than `idle_threshold` (24 h). The complete rules are in [SPEC.md](SPEC.md) §4.

### Virtual machines

A VM that a session started as its own process is stopped with that session: QEMU, Tart, vfkit, krunkit, Firecracker, Cloud Hypervisor. Its disk image stays. The VMs behind Colima, Lima, Podman and minikube are kept, because they serve every session. VMs of UTM, Parallels, VMware, VirtualBox and Hyper-V are kept too: a service starts them, and nothing says which session asked for it. To stop those too, give the project its own stop command, see [Project teardown](#project-teardown).

### Build output

| Language | Directories |
|---|---|
| JavaScript, TypeScript | `node_modules`, `bower_components`, `dist`, `build`, `.next`, `.nuxt`, `.output`, `.svelte-kit`, `.angular`, `.astro`, `.docusaurus`, `.parcel-cache`, `.turbo`, `storybook-static` |
| PHP, Go | `vendor` beside `composer.json` or `go.mod` |
| Python | `.venv`, `venv`, `.tox`, `.nox`, `.mypy_cache`, `.pytest_cache`, `.ruff_cache`, `build`, `dist` |
| Java, Kotlin, Scala, Android | `build`, `target`, `.gradle`, `.kotlin`, `.cxx`, `.externalNativeBuild`, `.bloop` |
| Swift, Objective-C | `DerivedData`, `.build` beside `Package.swift`, `Pods` beside `Podfile`, `Carthage` beside `Cartfile` |
| C#, F#, Visual Basic | `bin` and `obj` beside a project file |
| Rust | `target` |
| C, C++, Zig | `build`, `cmake-build-debug`, `cmake-build-release`, `.zig-cache`, `zig-out` |
| Ruby | `vendor/bundle` beside `Gemfile` |
| Dart, Flutter | `build`, `.dart_tool` |
| Elixir, Erlang, OCaml | `_build` and `deps` beside their project file |
| Haskell, Elm | `dist-newstyle`, `.stack-work`, `elm-stuff` |

Only what git ignores is deleted, and never a directory with a tracked file or a git checkout in it. For another list, set `artifact_dirs` in the config: `"name"` counts everywhere, `"name (file, *.extension)"` only beside one of these files.

### Whole worktrees

Claude Code makes git worktrees in `.claude/worktrees` for sessions and subagents, and many stay for ever. One goes to the trash when nothing in it changed for 30 days, nothing runs there, and its sessions were archived or deleted or it never had one. **This also holds for a worktree with uncommitted changes or commits you never pushed.** `ghostsweep restore` brings the folder back with everything in it for 7 days.

These stay: worktrees you made elsewhere, the worktree of a session you have not archived, a locked one, one with commits on no branch, and one that holds another git repository.

Change the time with `worktree_threshold`, or keep all of them with `reap_worktrees = false`. To keep one, add its path to `[allow]`.

After those 7 days its branch is deleted too, **even if you never pushed it**. A branch stays when:

- it moved since, or is checked out somewhere else;
- it is the default branch or a shared one, such as `main`, `dev` or `release/2.0`;
- it has commits by somebody else that are on no other branch.

`ghostsweep log` shows the commit it pointed to, and `git branch <name> <commit>` brings it back for as long as git still has that commit. `reap_branches = false` keeps all branches.

The copy on GitHub or another server stays unless you set `reap_remote_branches = true`. Then it goes as well, if all commits in it are yours. **This closes its open pull request, your team sees it, and nothing on the server brings it back.** `install` never asks about it.

## Undo

Build output is not deleted at once. It moves to the trash of your system, and ghostsweep takes it out of there for good after 24 hours. When it holds more than 20 GB, the oldest goes earlier, but never the one that came last. A whole worktree stays there for 7 days and does not count towards the 20 GB; until then git treats its branch as checked out.

```bash
ghostsweep trash                       # what can be brought back, and for how long
ghostsweep restore 3                   # by its number, or by a path: a folder or a whole worktree
ghostsweep trash --empty               # delete it for good now, to free the space
```

You can do the same on the screen: run `ghostsweep`, press Tab until you see "Trash", and press Enter on a folder.

The disk space is free only after that time. Change both values with `trash_for` and `trash_limit` in the config; `trash_for = "0h"` deletes at once. Nothing else in your trash is touched. What does not fit there, because it is on another disk, waits in a folder of ghostsweep; `ghostsweep trash` lists it too. What you restored is left alone for 3 days. Stopped processes, emulators, virtual machines and docker stacks cannot be brought back: start them again. Their disks and volumes are never deleted.

## Commands

| Command | What it does |
|---|---|
| `ghostsweep` | the interactive screen |
| `ghostsweep status [--all]` | what would be cleaned and why; `--all` also shows what is kept |
| `ghostsweep run [--dry-run]` | one pass now; `--dry-run` only reports |
| `ghostsweep enable` / `disable` | let passes clean up, or only report |
| `ghostsweep install` / `uninstall` | turn cleaning on and add the timer, or remove the timer |
| `ghostsweep trash` / `restore <what>` | list deleted build output, or bring it back |
| `ghostsweep update` | install the latest release now; the timer does it once a day |
| `ghostsweep cleaned` | what was cleaned, from which session |
| `ghostsweep stats` | how much was cleaned: today, 7 days, all time |
| `ghostsweep log --since 1d` | every action, and why |
| `ghostsweep trust <repo>` / `untrust <repo>` | allow a project's teardown command |

## Project teardown

A repository can declare how to stop a worktree's whole stack, so ghostsweep runs it before anything else:

```toml
# .ghostsweep.toml
teardown = "make down"
```

It runs only after you trust the main checkout's file, which pins its SHA-256. A changed file is skipped until it is trusted again. A worktree without the file uses the main checkout's, so the declaration can stay local (add it to `.git/info/exclude`). The teardown runs only in linked worktrees where every session is dead and a process or a stack is due, with a 120 s limit.

```bash
ghostsweep trust ~/Projects/my-repo
```

## Configuration

The timer gets `--config` if you gave it to `install`, and PATH, `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME` of the shell that ran `install` (on Windows only `--config`). Run `install` again after changing any of them or `interval`.

`~/.config/ghostsweep/config.toml` (Windows: `%APPDATA%\ghostsweep\config.toml`):

```toml
mode = "auto"               # "dry-run" after `disable`: only report
interval = "15m"
idle_threshold = "24h"
disk_threshold = "3d"           # build output of sessions left idle
archived_disk_threshold = "1h"  # ... and of archived or deleted ones
simulator_threshold = "24h"
reap_disk = true
worktree_threshold = "30d"      # worktrees of Claude Code that nobody uses
reap_worktrees = true           # false keeps them
reap_branches = true            # their branches go too, 7 days later
reap_remote_branches = false    # true: also on the server, which closes pull requests
trash_for = "24h"               # how long deleted build output can be restored
trash_limit = "20GB"            # past this the oldest is deleted earlier
notify = true                   # a click opens `ghostsweep cleaned` (macOS)
auto_update = true              # install new releases, looked for once a day
telemetry = true                # error reports and usage numbers, never paths or names

[allow]
process = ["tunnel.sh"]     # argv substrings
avd = ["my_daily_avd"]
compose_project = ["shared-db", "tools-*"]   # trailing * matches by prefix
paths = ["~/Projects/keep-me"]
simulator = ["iPhone 16"]   # name or UDID
```
