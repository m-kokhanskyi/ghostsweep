# Changelog

## 0.3.1

- The local branch of a removed worktree now also goes when it has commits of somebody else. On the server such a branch still stays.

## 0.3.0

- The branch of a whole worktree that ghostsweep removed is now deleted too, 7 days after the worktree went to the trash, also with commits you never pushed. It stays when it moved meanwhile, is checked out elsewhere, is a shared one such as `main` or `dev`, or has commits of somebody else that no other branch has. `ghostsweep log` shows the commit it pointed to. `reap_branches = false` keeps all of them.
- `reap_remote_branches = true` also deletes its copy on the server. This is off by default, and `install` does not ask about it.

## 0.2.0

- Build output is also cleaned in worktrees below `.claude/worktrees` that no session names, such as those of subagents, after 3 days without a change.
- Whole worktrees that Claude Code made go to the trash after 30 days without use, also with uncommitted changes or unpushed commits. The branch stays, and `restore` brings the folder back for 7 days. `worktree_threshold` changes the time, `reap_worktrees = false` keeps them.

## 0.1.1

- On Linux the timer of a copy installed with Homebrew keeps working after `brew upgrade`.

## 0.1.0

First version.
- Install without Rust: `install.sh`, `install.ps1`, or a prompt for an AI agent. Installing turns cleaning on and runs a pass every 15 minutes; `disable` only reports, also after an update.
- Deleted build output goes to the trash of the system for 24 hours (`trash_for`), up to 20 GB (`trash_limit`): `trash` lists it, `restore` brings it back, and the screen has a tab for both.
- `install` asks on a terminal for the limits that the config does not name, and proposes the defaults.
- Updates itself once a day from the releases (`auto_update = false` turns it off), or now with `update`.
- Error reports and usage numbers without paths, names or IDs go to the developers; `telemetry = false` turns that off.
- Builds for Intel and ARM on macOS, Linux and Windows.
- Interactive screen: `ghostsweep` with no arguments, or `ghostsweep ui`.
- `cleaned`, also a tab of the screen: what was cleaned from which session. On macOS a click on a notification opens it.
- `stats`, and a statistics tab: disk and memory freed, by day and by project.
- Session-aware `status`, `run`, `run --session`, `log`, `enable`/`disable`, `trust`/`untrust`, `install`/`uninstall`.
- Processes and Android emulators: exact owner by env marker, orphan heuristic by cwd and argv paths. Stopped by exact PID, with the start time re-checked.
- Virtual machines that a session started: QEMU, Tart, vfkit, krunkit, Firecracker, Cloud Hypervisor. The VM behind Colima, Lima, Podman or minikube is kept.
- Docker compose stacks, iOS simulators, and gitignored build output in worktrees for the common languages.
- Project teardown from `.ghostsweep.toml`, pinned by SHA-256 trust.
- JSONL decision log, desktop notifications, Claude Code plugin with a SessionEnd hook.
- What is unclear is kept: a session whose records disagree or cannot be read, a session of another `CLAUDE_CONFIG_DIR`, a stack that somebody else may use, build output that holds a checkout or tracked files.
- A pass that waited for another one reads the config again.
- A pass looks again right before it stops or deletes something, and leaves alone what is in use again.
- Stopping a whole open session on the screen leaves the processes of a live agent (but not its emulators) and what another open session shares. `c` is refused in dry-run mode.
- A failure while the screen looks or acts is shown in the status line, and the screen keeps working.
- The timer and the notification app use the `--config`, `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME` that `install` was run with (on Windows only `--config`). If you use any of them, run `install` again.
- A teardown is skipped when it uses a tracked file in a version that the main checkout does not have and never had: one it names, one that a tool such as `make` or `docker compose` reads by itself, or a script that one of these runs or loads.
- `enable` refuses a config with an invalid duration, and keeps the comment after `mode`.
- Secrets in command lines that can be told by their name, their place or their look are replaced by `***` in reports, the log and the history. Entries written before keep them.
- Control characters in titles, commands and paths no longer reach the terminal.
- A line that a killed pass left unfinished in the log or the history no longer hides other entries.
- Failed stops and deletions make `run` exit with code 2.
- An unlabelled stack of a deleted main checkout is reported, never brought down.
- A teardown that a killed pass left running is not started again beside it. It is ended after the usual two minutes.
- On Windows a teardown command keeps its quotes, what it started ends with it, and other line ends in a worktree do not count as a changed project file. The scheduled task runs on battery too, and opens no terminal window.
- On macOS the timer keeps working after the binary is updated.
- On Linux an orphan of a desktop session, which `systemd --user` takes over, is recognised as one.
- Stopping an emulator leaves `netsimd` alone. The other emulators lost their Wi-Fi with it.
- An emulator is asked to shut down only through a port it listens on itself.
- `run --session`, and with it the hook, no longer asks git about every worktree on the machine.
- Log and history lines say in `kind`, `name` and `effect` what was acted on and what came of it. Older lines are still read. What an older version wrote twice counts once.
