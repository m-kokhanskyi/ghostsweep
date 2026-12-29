# Privacy

This covers the ghostsweep program and its Claude Code plugin. The plugin itself contacts no server. It starts the program on your computer.

## What stays on your computer

To decide what to clean, ghostsweep reads the session records of Claude Code, the running processes with the session markers in their environment, docker, emulators, simulators and git worktrees. From a transcript it uses the time and the directory of the last message and which Claude app wrote it. It does not keep or send what a message says.

It writes a log and a history of what it cleaned. They hold names of processes, paths and titles of sessions, and they are never sent. They are in `~/.local/state/ghostsweep` (or under `$XDG_STATE_HOME`; on Windows under `%LOCALAPPDATA%`). The log starts a new file at 10 MB and keeps one old file. The history stays until you delete it.

## What is sent to the developers

Releases send error reports and usage numbers to [Sentry](https://sentry.io), on servers in the EU. This is on by default.

| Sent | When |
|---|---|
| +1 to the number of installs, uninstalls or updates | when it happens |
| that ghostsweep is in use, and what it cleaned: bytes, and how many folders, processes, emulators, simulators, virtual machines, docker stacks, teardowns and failures | once a day |
| a crash or a failed pass: the file and line in the source code, the type of the error, the command of ghostsweep (such as `run`) | when it happens, the same one at most once a day |

With each comes the version of ghostsweep, the operating system and the processor type.

Never sent: an ID of you or your computer, paths, names of projects, sessions or files, commands of processes, the text of an error, and anything from your conversations.

Sentry sees your IP address when it receives a report, as every server does. The project is set to not store it.

The numbers are used to find bugs and to see how much ghostsweep is used. They are not sold.

## How to turn it off

Put `telemetry = false` in the config file, or set `DO_NOT_TRACK=1`. If the config file cannot be read, nothing is sent.

## Updates

Once a day ghostsweep asks GitHub for a new release. GitHub sees your IP address and the version of `curl`. `auto_update = false` in the config file turns this off. A copy from Homebrew is updated by Homebrew.

## Questions

Open an [issue](https://github.com/m-kokhanskyi/ghostsweep/issues), or a [private report](https://github.com/m-kokhanskyi/ghostsweep/security) for something that should not be public.
