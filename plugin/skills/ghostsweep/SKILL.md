---
name: ghostsweep
description: Show what ghostsweep would clean up and why — processes, emulators, iOS simulators, docker compose stacks and build output left by dead Claude Code sessions. Use when the user asks what is still running from old sessions, why something was or was not cleaned up, or invokes /ghostsweep.
---

Run `ghostsweep status` and report its result. Use `ghostsweep status --all` when the user asks about something that is not in the short report (kept resources are hidden by default).

- The report lists processes by session, then simulators, stacks, build output and whole worktrees, the last three with their owner. Group the answer by session and keep each resource's rule (the word in brackets): it says why the resource is reaped, kept or reported.
- `REAP` means the next pass in auto mode stops or deletes it; `REPORT` means it looks hung, or is a stack whose directory is gone, and no pass stops it for that; `keep` means it stays.
- Exit code 2 means something could not be decided (a session source was unreadable, a session's state is unknown, a stack has conflicting owners): say which. `status` does not check teardowns; a skipped one is in `ghostsweep log`.
- For what already happened, run `ghostsweep cleaned` (grouped by session) or `ghostsweep log --since 1d` (every action).

Do not run `ghostsweep run`, `enable`, `trust` or `install` unless the user asks for that action: they stop processes, delete directories or change the machine's setup.

If the command is missing, say that the binary is not installed and point to the project README (the "Install" section).
