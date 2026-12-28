# ghostsweep — specification (v1)

Status: implemented, first agreed 2026-12-19. Open source, MIT OR Apache-2.0.

## 1. Problem

AI coding agents (Claude Code first) start heavy resources: Android emulators, iOS simulators, dev servers, docker compose stacks, test runners. They create build output in per-session git worktrees. When a session goes idle, is archived or crashes, nothing stops these resources. They become orphans (ppid = 1) and keep running for days.

Observed on one developer machine:

| Date | Resources left running | Disk in worktrees |
|---|---|---|
| 2026-12-12 | 6 headless emulators (9–44 h), 3 hung `adb … am instrument`, ~6 worktrees of `ng serve`/node orphans (up to 1d19h), 6 emqx containers | 49.5 GB, 1963 build dirs |
| 2026-12-19 (one week after a manual cleanup) | 2 emulators, 3 per-worktree containers, ~10 node orphans up to 4 days old | 77 GB (68 + 9.4) |

Of 11 open sessions, only 1 was actually running. Load average reached about 29, and emulator timings became useless.

Existing tools (claude-bulkhead, cc-reaper, SpawnSweep, claude-proc-cleanup …) cover node orphans and headless browsers. None covers emulators, simulators, per-worktree docker stacks or worktree disk. None ties a resource to its session exactly.

## 2. Goal and non-goals

**Goal.** Periodically find resources whose owning agent session is dead, then stop and clean them, safely enough to run unattended on a machine where other agents and the developer are working.

**Non-goals (v1):**
- Stopping or archiving agent sessions themselves. Only resources are touched.
- Killing anything inside a live session. A pass only reports hung processes there. A person can stop single resources by hand (§6.1).
- Agents other than Claude Code. The policy works on `Session` values, so another source can be added (§4.1).
- Removing worktrees that a person made, and branches other than those of a removed worktree. Those that Claude Code made go as a whole after a long time (§4.8), and their branches after them (§4.9).

## 3. Key facts the design relies on

These were verified on macOS, Claude desktop 19.9903.1.

1. **Processes carry their session in env.** Every process started from a Claude Code tool shell inherits `CLAUDECODE=1`, `CLAUDE_CODE_SESSION_ID=<cli uuid>` and, under the desktop app, `CLAUDE_CODE_HOST_SESSION_ID=local_<uuid>`. This survives reparenting to PID 1. It was seen on node orphans and on `qemu-system-*-headless` emulators. Reading env: macOS `KERN_PROCARGS2` (as in `ps -E`), Linux `/proc/<pid>/environ`, Windows the PEB via `NtQueryInformationProcess`. The `sysinfo` crate covers all three for processes of the same user.
2. **Desktop session state is on disk.** `~/Library/Application Support/Claude/claude-code-sessions/<account>/<org>/local_<uuid>.json` holds `sessionId`, `cliSessionId`, `title`, `cwd`, `originCwd`, `branch`, `createdAt`, `isArchived`, `archiveSetAtMs`, `lastActivityAt`, `lastTurnEdgeAt`, `interruptedAwaitingPerson`. Windows: the equivalent under `%APPDATA%\Claude`. This format is internal and undocumented, so it must be parsed defensively (§4.1).
3. **Live CLI processes are registered.** `~/.claude/sessions/<pid>.json` exists per running `claude` process, with `sessionId`, `hostSessionId`, `cwd` and `status`: `busy` (a turn runs), `waiting` (needs the person) or `idle`. The desktop app keeps a live `claude` process for idle sessions too, so "process alive" does not mean "session active". Deleted desktop sessions leave a `deleted_<uuid>` marker next to the records.
4. **Transcripts.** `~/.claude/projects/<cwd-slug>/<cli-session-id>.jsonl`. The timestamp of the last `user` or `assistant` line is an activity time, also for sessions that have no desktop record (CLI, `agent-*` subagent worktrees). The mtime is only a fallback: renaming a session appends a `custom-title` line, which is not activity.
5. **Docker compose labels.** `com.docker.compose.project`, `com.docker.compose.project.working_dir`.
6. **SessionEnd hooks have a ~1.5 s budget** and cannot block, so the hook must detach a background worker. Sessions can also end by crash, where no hook fires, so a timer is mandatory.
7. **macOS hides the environment of platform binaries** (`/bin/sleep`, `/bin/zsh`, `/usr/bin/*`). Their markers cannot be read, so they fall back to the cwd heuristic. node, python, qemu and other non-platform binaries expose it.
8. **Title-rewriting processes leak env into argv.** On macOS, `ng serve` and other processes that set `process.title` show `KEY=value` pairs from their environment in their argv. The snapshot cuts argv at the first `UPPER_CASE=value` argument, with the variables right before it that are known by their names (`npm_…`, `_…`).

## 4. Design

```
providers (sessions) ─┐
                      ├─> ownership resolver ─> policy ─> planner ─> executor ─> log / notify
detectors (resources)─┘
```

### 4.1 Session providers

`load_sessions` returns every session it found and the problems it met while reading. v1 reads Claude Code only (`src/claude.rs`). Codex, Cursor and others come later or from contributors.

```rust
struct Session {
    host_id: Option<String>,   // "local_…"
    cli_ids: Vec<String>,      // cli uuids; a host session can have several
    cwd: Option<PathBuf>,      // worktree or checkout
    also_in: Vec<PathBuf>,     // other directories it was seen working in
    title: Option<String>,
    state: SessionState,       // Running | NeedsInput | Idle | Archived | Deleted | Unknown(why)
    created_at: Option<SystemTime>,
    last_activity: Option<SystemTime>,
}
```

Three sources are merged. The last activity is the latest time that any of them gives.
- desktop records (fact 2): archived, deleted, last activity, awaiting input. A `deleted_<uuid>` marker beside a record that is not archived makes the session unknown;
- live `claude` processes (fact 3): status `busy` means `Running` and `waiting` means `NeedsInput`, whatever the record says. An entry without a status makes an idle session unknown, and a status that is not recognised makes any session unknown that is not already `Running` or `NeedsInput`. An entry that cannot be read still names its process by the file name (and is ignored when that process is gone), and until it can be read no idle session counts as dead;
- transcripts (fact 4): the last activity. The directory of the last message is protected too while the session is not dead, but that does not make the session its owner. The desktop app starts a new transcript for a session now and then, and its record names only the latest. An earlier one (`entrypoint` is `claude-desktop`) is taken as part of the only desktop session with that cwd; when several share the cwd, it counts as a session of its own.

Schema drift. Unknown or missing fields must never produce "dead". A time of 0 counts as missing, and a record whose `sessionId` differs from its file name counts as one that cannot be parsed. A record that cannot be parsed makes the session `Unknown`. Its resources are kept (`session-unknown`), and the report names the record. Records of one session that disagree make it `Unknown` too. A session without a known directory may be working anywhere, so nothing is reaped by its directory (worktrees, stacks without a label, orphans) while a source cannot be read or a session that is not dead has no known directory (`sources-incomplete`). A transcript that names no directory does not count as such a session. While a desktop record cannot be read, idle sessions known only by their CLI id are kept too: the record may be theirs. Only a session id that appears in **no** source counts as gone, and only when every source could be read and some session was found; for a host id (`local_…`) the desktop records must be there too. A blank id is no id, and a process started under another `CLAUDE_CONFIG_DIR` belongs to sessions that were not looked at, so it is kept. Directories are compared with symlinks resolved.

### 4.2 Resource detectors

Each detector has a finding type of its own. A finding holds the resource, its owner (a simulator has none), and the decision with its rule and reason.

| Detector | Finds | Owner hint |
|---|---|---|
| `process` | any process of the current user | env session id (exact); else cwd or a path in argv, ppid |
| `android-emulator` | `qemu-system-*` / `emulator` processes, with the port and AVD name from `-port` and `-avd` | the same as `process` |
| `virtual-machine` | any other `qemu-system-*`, and Tart, vfkit, krunkit, Firecracker, Cloud Hypervisor. Known gap: VMs that a service starts (UTM, Parallels, VMware, Hyper-V) carry no owner | the same as `process` |
| `ios-simulator` (macOS) | booted devices from `xcrun simctl list -j`, boot time | none, so it uses the simulator rule (§4.4) |
| `docker-compose` | running containers, grouped by compose project | label `claude.session` (exact), else `working_dir` |
| `build-artifacts` | gitignored dirs in linked worktrees that builds and package managers write, for the common languages (`ARTIFACT_DIRS` in `src/config.rs`; `artifact_dirs` replaces the list). A name with other meanings counts only beside a project file: `vendor (composer.json, go.mod)`. Known gap: a dir that holds git checkouts, such as `.build` of a Swift package with dependencies, is kept (§4.6) | the worktree's sessions |

### 4.3 Ownership resolution

For a process the first match wins. For a compose project the claims on all its containers count, and the strongest reason to keep it decides: a working or waiting session, then something that could not be decided, then any other.
1. **Exact:** the process env `CLAUDE_CODE_SESSION_ID` / `CLAUDE_CODE_HOST_SESSION_ID`, or the docker label `claude.session`.
2. **Heuristic (process without marker):** ppid = 1 **and** cwd (or a path in argv) inside the `cwd` of a known session **and** age ≥ 10 min. An argv path is weaker evidence (a person's editor or language server names files in any repo), so it counts only for sessions that are working or waiting, or whose known lifetime contains the process start; the cwd also counts for open sessions with unknown times. Only absolute paths in argv count. This applies to any cwd of a session, the main checkout included, but not to the home directory or `/`. If several sessions share that cwd, it is reaped only if **all** of them are dead, and it is listed under the one that keeps it (working or waiting, then unknown, then recent). Among equals it is the one nearest the top, then the latest active.
3. **Docker heuristic:** `working_dir` inside a **linked git worktree**. The worktree is owned by the sessions whose cwd is inside it (its top or a subdirectory); a session in a parent dir (the main checkout, `~/Projects`) never owns it. It is reaped only if every one of those sessions is dead. When the `working_dir` no longer exists, the linked worktree around it decides, if there is one. Otherwise git cannot tell what it was. Below `.claude/worktrees`, where Claude makes the worktrees of its sessions, the sessions whose cwd was inside it own the stack. Anywhere else it may have been a main checkout, so they can only keep the stack. When nobody keeps it and nobody owns it, it is **reported** (`compose-dir-gone`), never stopped. `compose down` stops every container, so the containers of one project are judged separately when they come from different dirs, and the project is reaped only if every owner is dead. Only running containers are judged; `down` also removes the project's stopped ones (never volumes). A labelled container started in a linked worktree is also kept while any other session of that worktree is not dead: it may use the stack. Containers with different labels keep the project (`label-conflict`), even when all those sessions are dead. A label also covers unlabelled containers of the same dir that nobody else owns. It does not cover one with a blank label, which was started outside any session. A container with a blank label is judged by its `working_dir`, as one without a label. Any other container without an owner keeps the project (`label-conflict`). Stacks in a main checkout or outside any repository are never claimed by the heuristic: shared databases live there.
4. Otherwise: unowned, never touched. Simulators have a rule of their own (§4.4).

Projects can make docker ownership exact by setting `labels: { claude.session: "${CLAUDE_CODE_SESSION_ID}" }` in compose. Started from an ordinary terminal, the label is blank and names no session; such a container is judged by its working dir.

### 4.4 Policy

A session is **dead** when:
- it is archived or deleted and no live process of it works or waits, or its id is in no source: dead immediately;
- or it is `Idle` and `now - last_activity > idle_threshold` (default **24 h**), and no live process of it has an active turn.

`Running`, `NeedsInput` and `Unknown` are never dead.

Rules:
| Resource | Reaped when |
|---|---|
| process / emulator / compose project | its owner is dead (all owners of a compose project), and neither §4.6 nor the allowlist protects it |
| build artifacts | every session of the worktree is dead **and** inactive > `disk_threshold` (default **3 days**), or > `archived_disk_threshold` (default **1 hour**) when all of them were archived or deleted; no process that stays has its cwd in the worktree (`worktree-in-use`), the path is gitignored, holds no file tracked by its checkout or by one around it, and no nested git checkout, holds or lies under no `allow.paths` entry, and belongs to the linked worktree itself, never to a repository nested in it or to the main checkout. In a worktree below `.claude/worktrees` where no session works: inactive > `disk_threshold` by its files (§4.8) |
| whole worktree | §4.8 |
| iOS simulator | booted > `simulator_threshold` (default **24 h**) **and** no Claude session is `Running`, `NeedsInput` or `Unknown` at that moment, and every session source could be read |
| hung process in a working or waiting session (`hang_patterns`, by default `am instrument`, for more than `hang_after`, 10 min) | never; it is only reported |
| kept emulator older than `hang_after` that does not answer `getprop sys.boot_completed` | not for that; it is only reported |

### 4.5 Planner and executor

The executor runs in machine-wide phases, in this order (grouping per session would change nothing: the order inside each worktree is the same):

1. **Project teardown**, if the repo declares one and it is trusted (§5.2) and no `allow.paths` entry lies in or around the worktree: run it with cwd = the worktree and a timeout of 120 s (then the whole process group is killed, on Windows the job object that holds it). Example: `.claude/skills/verify/bin/control down`. Only in **linked worktrees** where every session inside is dead (a teardown stops the whole worktree's stack) and that have a process or a compose project to reap; never in a main checkout, where it would stop shared services. When the command exits, whatever it left running there is killed. A skipped teardown (untrusted, changed, invalid, or naming a file that the main checkout does not know) makes the run exit with code 2, and so does a stop or a deletion that failed.
   A running teardown is recorded in `teardowns.json` next to the log (worktree, PID, start time). When its pass is killed, the next pass leaves that worktree alone while exactly that process lives, and ends it when it is older than the timeout.
2. If a trusted teardown was due, look at everything again and go on with what is due now.
3. Emulators: if the process itself listens on its console port, `adb -s emulator-<port> emu kill` and wait up to 15 s. Otherwise, or if it still runs, step 4.
4. Processes: SIGTERM to the exact PID (Windows: `TerminateProcess` at once), wait up to 10 s, then SIGKILL. Kill by exact PID only; never by pattern. Before each signal, check that PID and start time still match (PID reuse).
5. Simulators: `xcrun simctl shutdown <udid>`.
6. Compose projects: `docker compose -p <project> down` (no `-v`), run from `/`, without a `.env` file and inherited `COMPOSE_*` variables, so that only the project name counts.
7. Build artifacts: move the dir to the trash (§4.7) after checking again that it belongs to this linked worktree, is gitignored, and holds no file tracked by its checkout or by one around it, and no nested checkout.

A pass takes minutes, and a person may reopen a session meanwhile. So sessions and processes are read again before the processes are stopped and before each teardown, simulator, compose project and build dir. Actions within 2 s of each other share one look. The containers are read again before each compose project. A resource that is no longer due is left alone (rule `in-use-again`). The same check spares the teardown, stack and build output of a worktree in which an agent works that no session record names, for example one with another `CLAUDE_CONFIG_DIR`. A docker label does not say which Claude directory it means, so an id that is only in the transcripts of another `~/.claude*` counts as unknown, and so does every unknown id while processes of another directory run. Known gap: a directory outside `~/.claude*` is noticed only while such processes run.

### 4.6 Built-in protections (cannot be disabled)

Learned from the first real run (2026-12-19): an agent had launched LuLu, OverSight, BlockBlock and Tailscale, so they carried its marker.

- Installed applications (`/Applications`, `~/Applications`, `/System`, `Program Files`) are never touched. Headless browsers (`--headless`) are the exception, because they are test orphans, and QEMU, which Windows keeps in `Program Files`.
- Descendants of a live agent process (MCP servers, background tasks) in an **idle** session are kept: killing them would break the session when the person comes back. Emulators and virtual machines are the exception. For archived or deleted sessions, descendants are reaped.
- A process whose session is in no source but which runs under a live agent process is kept, emulators included: a live agent contradicts "gone". (Learned 2026-12-19, see §10.)
- Live agent processes themselves are never findings.
- On Windows the console host (`conhost.exe`) is left out: it has the environment of its program and ends with it.
- Only processes of the current user. Never PID 1, system processes, the agent's own `claude` processes, or ghostsweep itself, another run of it included.
- Services of launchd or systemd are never claimed by the orphan heuristic. They have the same parent as an orphan (pid 1) and often run from a project dir. If `launchctl` does not answer, no unmarked orphan is claimed.
- Never physical devices; `adb kill-server` is never called, and the adb server process (`adb … fork-server server`) is never stopped, whoever started it (rule `shared-daemon`). The same holds for `netsimd`: the first emulator starts it, all others get their Wi-Fi through it, and it ends by itself after the last one. It holds for the VM in which Colima, Lima, Podman, minikube or Rancher Desktop runs containers for everybody, with its helpers, and for VirtualBox, whose one server starts all VMs, so that they carry the marker of whoever started the server.
- Ghostsweep removes the session marker variables from its own environment at start, so what it starts (an adb server woken by a probe, a teardown's children, docker) is never claimed for the session it ran in.
- Never `docker compose down -v`, never volumes, never images.
- Never a tracked file: before a deletion git is asked again whether the dir is ignored and whether it tracks anything inside, whatever the letter case, and only inside a worktree. Nested repositories and worktrees are never entered, and a dir holding one is never deleted.
- Questions to git ignore inherited `GIT_*` variables (except those that name the user's config), have a time limit, and run neither fsmonitor nor a fetch: a worktree's own config may name commands.
- Env values are never logged or stored. Only the session ids are logged, because the env holds tokens. `CLAUDE_CONFIG_DIR` is read to tell whose sessions a process belongs to, and launchd's `XPC_SERVICE_NAME` to recognise a service.
- Values of arguments that are recognisably secrets (`--password x`, `API_KEY=x`, `"token":"x"`, `-u user:x`, `mysql -px`, `Bearer x`, `Cookie: x`, `scheme://user:x@host`, tokens such as `ghp_…`, and random strings of 32 characters or more) are replaced by `***` in reports, on the screen, in the log and the history, also in the command and the output of a teardown. This is best effort: a secret that looks like an ordinary word is kept.
- Text output replaces control and bidirectional characters; the JSONL keeps them.

The user allowlist in config adds parts of command lines, AVD names, compose project names, simulators and paths (symlinks in them are resolved). A path covers processes that run in or from it, stacks started there, build output, and the teardown of a worktree around it or inside it.

### 4.7 Trash

A pass moves build output to a trash instead of deleting it, and later passes delete it for good after `trash_for` (24 h; `"0h"` deletes at once), and the oldest earlier while all of it takes more than `trash_limit` (20 GB). The newest stays even if it alone is over the limit, or it would be gone right after the report says how to restore it. Every check of §4.6 comes before the move. `ghostsweep trash` lists it, `restore` brings it back by number, path or a directory around it, `trash --empty` deletes it now. Restoring never overwrites and never recreates a worktree that is gone. What was restored is kept for 3 days (rule `restored`), because its session is still dead.

- The move is a rename, so it is instant and works only on one disk. The first of these places that takes it is used: the trash of the system, `trash/` next to the log, `.ghostsweep-trash/` beside the worktree (with a `.gitignore` of its own). `trash/<id>.json` next to the log records each item before it is moved.
- The trash of the system is `~/.Trash` on macOS, `~/.local/share/Trash` on Linux (with a `.trashinfo`), and `$Recycle.Bin` of the drive on Windows (with an `$I` file), so a file manager on Linux and Windows can put it back where it was. macOS lets a program without Full Disk Access handle what it moved there itself, but not list the rest, so items are found by their recorded names only.
- A person may empty the trash or take something out without ghostsweep. What is back in its place then counts as restored.
- Only a directory that the program itself named, in one of these places, is ever deleted from the trash, whatever a record says.
- Passes that only report leave the trash alone, so after `disable` or `uninstall` it stays until `trash --empty`.
- A whole worktree (§4.8) stays 7 days, or `trash_for` if that is longer, because it can hold work that is nowhere else. It does not count towards `trash_limit` and does not go for it. `trash_for = "0h"` deletes it at the end of the pass.
- The statistics count build output when it is moved. A restore is not taken off.
- Processes, emulators, VMs, simulators and stacks cannot be restored.

### 4.8 Whole worktrees

Claude Code makes a worktree for a session or a subagent below `.claude/worktrees` and often leaves it there. On 2026-12-28 the developer's Mac had 45 such worktrees (76 GB) that no session record names, so nothing cleaned them: they were a subagent's, or of a session that worked in another folder.

They are found with `git worktree list` in every repository that a known session worked in. One that no session works in (**without a session**) is judged by its files: its last activity is the newest change of a file in it, or of its `HEAD` or reflog. The index does not count, because `git status` writes it. When a directory cannot be read, the time counts as now.

A whole worktree is reaped (`worktree-stale`) when all of this holds:

- It lies below `.claude/worktrees`. One made elsewhere may be a person's.
- No session works there, or all that did were archived or deleted. An open session that was only left idle keeps its worktree, however old: a person may resume it. This includes a session from a terminal, which only its transcript names.
- It had no activity for longer than `worktree_threshold` (default **30 days**), by its sessions and by its files. `reap_worktrees = false` keeps all of them.
- No process that stays and no compose stack that stays works in it (`worktree-in-use`). When docker is there but does not say what runs, a stack may; when its daemon is off, none does.
- No `allow.paths` entry lies in or around it.
- Nothing git knows would be lost (`worktree-kept`): it holds no other checkout, git keeps no submodule repositories with it, and its `HEAD` is on a branch, or its commit is on a branch, remote branch or tag. A lock keeps it, except Claude Code's own (`claude … (pid N)`) when that process is gone.

Uncommitted changes and commits that were never pushed do not keep it (decided 2026-12-28). The folder goes to the trash with everything in it, ignored files such as `.env` included, and git keeps its record of the worktree, locked, until the trash gives it up. So `restore` brings back a worktree that works, and until then git counts its branch as checked out there. Only then git forgets the worktree, and its branch goes (§4.9). `restore` refuses when git has forgotten it, when the repository was moved, or when a worktree around it is in the trash too, and says where the files are. A record stays while the disk of its files is away.

A worktree without a session is left alone while a session source cannot be read, a session that is not dead has no known directory (§4.1), or another `~/.claude*` has transcripts from there. Its teardown is never run and no stack is stopped for it: that needs a dead session. Everything is judged again right before the move, the files included.

### 4.9 Branches of removed worktrees

When a worktree goes to the trash, the record keeps the name of its branch and the commit it points to. The branch is deleted (`branch-stale`, decided 2026-12-28) once the trash has deleted the worktree, and never earlier than 7 days after it went there: a trash emptied sooner frees the disk, and the record waits. Commits that were never pushed do not keep it. All of this must hold, and what git does not answer keeps the branch:

- It still points to that commit, and no worktree has it checked out.
- It is not the default branch of a remote, and its name is not one that people share (`main`, `master`, `trunk`, `dev`, `develop`, `development`, `staging`, `production`, `prod`, `gh-pages`, `release…`).
- Every commit that no other branch, remote branch or tag has was written by the `user.email` of the repository. Its own copy on a remote does not count as another one.

The log gets the commit, so `git branch <name> <commit>` works until git drops it. `reap_branches = false` keeps every branch.

With `reap_remote_branches = true` its copy on the server goes first. It is off by default and `install` does not ask about it (decided 2026-12-28), because deleting it closes a pull request, others see it, and there is no trash. The copy is the branch of the same name, never the upstream, which can be the `main` it began from. It goes when the server says that it is not the default, its commits are all in the local branch, those that the default branch lacks and the newest one are the user's, and nobody pushes meanwhile (`--force-with-lease`). The push runs no hook. When the server does not answer or refuses, both stay and the next pass tries again, for 7 more days.

A record written before 0.3.0 names no branch, so that branch stays.

## 5. Configuration and trust

### 5.1 User config

`~/.config/ghostsweep/config.toml` (under `$XDG_CONFIG_HOME` if it is set; Windows `%APPDATA%\ghostsweep\config.toml`), or the file given with `--config`:

```toml
mode = "auto"               # "auto" | "dry-run"; without the key "dry-run" (§9)
interval = "15m"            # read by `install`
idle_threshold = "24h"
disk_threshold = "3d"
archived_disk_threshold = "1h"  # when every session of the worktree was archived or deleted
simulator_threshold = "24h"
hang_after = "10m"          # when a hung command or emulator is reported
hang_patterns = ["am instrument"]  # argv substrings of commands known to hang
reap_disk = true
worktree_threshold = "30d"  # when a whole worktree that Claude Code made goes (§4.8)
reap_worktrees = true       # needs reap_disk
reap_branches = true        # the branch of a removed worktree goes too (§4.9)
reap_remote_branches = false  # and its copy on the server
trash_for = "24h"           # how long deleted build output can be restored; "0h" deletes at once
trash_limit = "20GB"        # past this the oldest is deleted earlier
artifact_dirs = ["build", "node_modules", "vendor (composer.json, go.mod)"]  # replaces the built-in list (§4.2)
notify = true
auto_update = true          # the timer installs new releases
telemetry = true            # §7.2

[allow]
process = []               # argv substrings never touched
avd = []
compose_project = []        # e.g. ["shared-db", "tools-*"]; a trailing * matches by prefix
paths = []
simulator = []              # simulator names or UDIDs
```

### 5.2 Project teardown and trust

A repo can ship `.ghostsweep.toml`:

```toml
teardown = ".claude/skills/verify/bin/control down"
```

A worktree without the file uses the main checkout's, so a teardown can be declared locally (untracked, in `.git/info/exclude`) without committing it to every branch. It runs only after `ghostsweep trust <repo-path>`, which pins the SHA-256 of the main checkout's file (line ends as `\n`) in `trust.toml`, beside the default config file. If the file changes, its teardown is skipped and reported until the repo is trusted again. Untrusted repos get the generic detectors only.

Trust pins the declaration. A relative command runs from the worktree being torn down, whose branch somebody else may have written, so every file tracked by git there that the command names must be one the main checkout has now or had at that path in the history of its HEAD. Otherwise the teardown is skipped and reported. The same holds for what a tool reads by itself (a Makefile, a justfile, a `package.json`, compose files with their `.env`), and for every script that a script among these runs or loads in turn. Of a Makefile, a justfile and a `package.json` only the targets and scripts that the teardown asks for are followed, so work on what `npm run dev` starts does not stop `npm run down`. Not checked are files that git does not track, files that a script only mentions or reads as data, that a pattern for a directory (`*/down.sh`) or a variable leads to, whose name a script puts together while it runs, what is in `node_modules` or in a script above 1 MB, and what a tool finds by its own rules (`cargo run`, a test runner, a package of a workspace, a `mod` of just, a directory included in a Taskfile).

## 6. CLI

```
ghostsweep [ui]              # interactive screen; the default in a terminal
ghostsweep cleaned           # the screen, opened at what was cleaned; plain text when piped
ghostsweep stats             # what was cleaned: today, 7 days, all time, by day, by project
ghostsweep status [--all]    # what would be reaped and what is reported, with owner and rule; --all adds what is kept
ghostsweep run [--dry-run]   # one pass (what the timer calls)
ghostsweep run --session ID  # reap one session (what the hook calls)
ghostsweep trash [--empty]   # deleted build output that can be brought back; --empty deletes it now
ghostsweep restore WHAT...   # bring it back, by number or path
ghostsweep update            # install the latest release now
ghostsweep enable | disable  # switch mode auto / dry-run
ghostsweep install | uninstall   # mode auto unless one is set, and the timer: launchd agent / systemd --user timer / Task Scheduler
ghostsweep trust <repo> | untrust <repo>
ghostsweep log [--since 1d] [--all]   # actions, 7 days by default; --all adds every kept and reported resource
ghostsweep hook session-end  # what the plugin's SessionEnd hook calls: reads the hook JSON on stdin, spawns `run --session` detached
```

`--config FILE` works with every command. `status` lists processes by session, then simulators, stacks and build output. Without a terminal, `ghostsweep` alone prints the help.

Exit codes: 0 ok, 1 error, 2 something was skipped because it could not be resolved (Unknown state, unreadable sources, conflicting `claude.session` labels, a skipped teardown), a stop or deletion failed (the log has the reason), or the command line was wrong.

### 6.1 Interactive screen

Four tabs: resources grouped by session (what will be cleaned first), what was cleaned from which session, the trash, where Enter brings a directory back after a question, and statistics. The cleaned and statistics tabs have a chart of the disk space freed per day, stacked by project; statistics also have a bar per project. In a terminal too small for charts (below 70 columns or 23 lines) the statistics are shown as text, and the cleaned tab has only its list. These two read `history.jsonl`, which sits next to the log, holds only what was changed, tried or skipped, and is never rotated; it is created from what the log still holds, under its name only when complete; an empty or cut one is completed from the log. The screen refreshes every 15 s without build output, which is measured at start, on `r` and after each action. A failure or a panic while looking or acting is shown in the status line, and the screen keeps working. The next refresh looks again; a failed action is not repeated.

Stopping by hand follows its own rules, because it overrides the policy:
- Every action asks, and only `y` confirms. A new exception is edited first and saved with `enter`.
- `protected-app`, `shared-daemon` and `allowlist` resources are refused.
- A whole session can be stopped only when it is not running or waiting and its state is known. Right before stopping, the machine is looked at again and the same rules must still hold. An idle session gives up what is due and what is kept only for being recent (`session-recent`), but no process below a live agent, emulators excepted, and nothing that another open session shares. An archived or deleted one gives up only what the policy would reap.
- A single resource is looked up again too: one that is gone, or whose PID was reused, is skipped, and one that became protected or allowlisted is refused.
- An owner that no source knows gives up only what the policy would reap.
- Build output is deleted only if every session in its worktree is still dead at that moment. Chosen by itself, it may go before its threshold, and although a process works in the worktree.
- No project teardown runs. PID and start time are re-checked, as in a pass.
- Log entries have mode `manual`.
- `c` runs the same pass as the timer, and is refused in dry-run mode, which is checked again after the answer.

## 7. Triggers

- **Timer** (primary): every `interval`, 15 min by default. macOS launchd user agent, Linux systemd `--user` timer, Windows Task Scheduler. `install` gives it `--config` if that was given, and PATH, `CLAUDE_CONFIG_DIR`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME` of the shell it runs in. On Windows it gives only `--config`: the task has the user's own environment. That task runs on battery too, through `conhost --headless`, because Windows would open a terminal window for each run. The launchd agent starts it through `/bin/sh`: for an agent loaded at login launchd pins the exact hash of an ad-hoc signed program, and would refuse an updated binary (seen on macOS 27.2). Directories that are missing or belong to one shell or session are left out of PATH. On Linux the first pass is 5 minutes after login or `install`; a timer counted from the boot never ran when it was installed later than that (seen on Ubuntu 26.04). Run `install` again after changing any of these or `interval`.
- **Claude Code plugin** (optional, in the same repo): a `SessionEnd` hook that calls `ghostsweep hook session-end`, which spawns `run --session <id>` detached and returns at once. The run still applies the full policy, to that session's resources only. It reads all sessions and processes, but asks git, adb and the disk only about what may belong to that session. A session that merely ended is idle, not dead, so the hook cleans at once only what an archived or deleted session left. The timer does the rest. A `/ghostsweep` skill shows `status`.

### 7.1 Updates

After a pass that the timer started, in any mode, also a failed one, and at most once a day, the program asks GitHub for the latest release and replaces itself with a newer one, unless `auto_update = false`. `ghostsweep update` does the same at once.

- The timer passes `--timer`. Whether there is a terminal does not tell it: on Windows the task has a hidden console.
- `curl` over HTTPS only, then the archive for this system and `SHA256SUMS`. The checksum must match, and the new program must start and report the version of its tag. Only then a rename puts it in place, so a failed update leaves the old program. An older or a preview release is never installed.
- The checksums come from the same release. They catch a damaged download, not a taken-over GitHub account: who can publish a release there runs code on every computer with updates on.
- A copy that Homebrew, Nix or cargo installed is left to them, and so is a build output. The timer starts a Homebrew copy through a link that `brew upgrade` keeps, never through its `Cellar/<version>` file.
- A config that cannot be read may say no, so then there is no update. A key that a release accepted must therefore stay accepted for ever.
- Without a network the next pass asks again. A release that does not install is tried again after a day.
- An update replaces the program only. A release that changes the timer or the notification app needs `ghostsweep install` once, and its notes must say so.
- The request itself tells nothing about the computer, except what any download shows: the IP address and the version of `curl`.

### 7.2 Telemetry

Problems of the program and a few numbers go to Sentry (EU). It is on without a question (decided 2026-12-27); `install` says so, and `telemetry = false` or `DO_NOT_TRACK=1` turns it off. This list of what is sent has to stay complete:

| Sent | When |
|---|---|
| +1 to the number of installs, uninstalls or updates | when it happens |
| that it is in use, and what it cleaned: bytes, and how many folders, processes, emulators, simulators, virtual machines, docker stacks, teardowns and failures | once a day |
| a crash or a failed pass: the file and line in ghostsweep's own code, the type of the error, the command (such as `run`) | when it happens, the same one at most once a day |

With each comes the version, the system and the processor type. Never sent: an ID of the user or the computer, paths, names of projects, sessions or files, commands of processes, and the text of an error.

- What is sent is put together in `telemetry.rs` from numbers and from texts in the source. The message of an error or a formatted panic never is, because it may hold a path, a command or a title. A new field needs the same care.
- No ID: "active" comes once a day from each computer, so its sum over a day is the number of computers. A first installation is told from an update by `telemetry.json` next to the log.
- A config that cannot be read may say no, so then nothing is sent.
- The Sentry SDK runs without its default integrations, which would add the host name, and sends through `curl`. Tracing and logs are not used.
- The Sentry project has "Prevent Storing of IP Addresses" on and a scrubbing rule that removes `$user`: without the rule Sentry keeps the city of the IP address.
- The address is built into releases only. Other builds, and tests, send nothing.

## 8. Reporting

- JSONL log `~/.local/state/ghostsweep/log.jsonl` (under `$XDG_STATE_HOME` if it is set; Windows `%LOCALAPPDATA%`). One line per decision of a `run`: timestamp, mode, resource, owner, title, rule, action, result, reason, bytes freed. `kind`, `name` and `effect` (done, failed, skipped) say the same as `resource` and `result` for the program, which reads the words back only where these fields are missing: in lines of older versions and of what was kept. Past 10 MB it moves to `log.jsonl.1`, and one old file is kept.
- A system notification after a `run` that did something (a pass from the screen shows its result there): "Cleaned 3.3 GB, stopped 1 emulator" and the titles of the first two sessions. Uses `notify-send` / a Windows toast / on macOS an app.
- macOS gives the click on a notification to the app that showed it. `install` therefore builds `~/Applications/Ghostsweep.app` (`osacompile`, own bundle id and icon, ad-hoc signature). Started with the text in its environment it shows the notification; started without (a click, Spotlight) it opens a `.command` file that runs `ghostsweep cleaned`, so the user's own terminal shows it and no permission to control another app is needed. Without the app, `osascript` shows the notification and a click opens Script Editor.
- The cleaned tab: the latest cleanup first (actions at most 10 minutes apart are one cleanup), then 30 days by day. Every line is a session, or a worktree when no session is known; `enter` shows the reason, the worktree, folders with sizes, processes and failures. Titles come from the session records, or from the history entry when the session was deleted.
- Passes that act hold `pass.lock` next to the log and wait for each other: archiving several sessions at once starts one each, and they ran the same teardown at the same time.
- `status --all` shows why each resource would or would not be reaped now. `log --all` shows what earlier passes decided and why.

## 9. First run

Installing starts the cleaning (decided 2026-12-27; before that a new install only reported). `install.sh` and `install.ps1` run `ghostsweep install`, which writes `mode = "auto"` when the config names no mode, and adds the timer. A mode that is there stays, so an update never undoes `disable`. `GHOSTSWEEP_NO_TIMER=1` leaves out that step. On a terminal `install` first asks for the limits that the config does not name (`idle_threshold`, `archived_disk_threshold`, `disk_threshold`, `worktree_threshold`, `simulator_threshold` on macOS, `trash_for`, `trash_limit`), proposes the defaults, and writes the answers down, so an update does not ask again. Without a terminal it asks nothing.

Without a mode in the config a pass still only reports: a config that got lost, and its `[allow]` with it, must not lead to deletions. Shared stacks, tunnels and a daily emulator belong in `[allow]` before the installation (§5).

## 10. Testing

- Unit tests: the policy (a table of session state × resource → decision), ownership resolution, and parsing of desktop records, including records that cannot be parsed, which must give `Unknown` and never dead.
- Integration tests on the macOS and Linux CI runners: spawn a fake "session" (a sleeping process with the env vars), write a fake session record, run `run --dry-run` and `run`, and assert that only the right PID died. Where docker is available, one more test brings down a compose project with the `claude.session` label. On Windows CI runs the other tests.
- **Tests never act on the real machine.** On 2026-12-19 an end-to-end test ran `run` in auto mode with a fake `HOME`: every real session was then "in no source", and the pass stopped processes of live sessions (MCP servers, an emulator) and the leftovers of archived ones. Since then the binary has hidden test flags `--only-under <pid>` (only descendants of the test process), `--no-docker` and `--compose-prefix <name>` (only compose projects with that prefix). Every end-to-end test that runs a pass gives the first and one of the other two, and the tests of one binary run one at a time so that one test's children are never another test's "vanished session".

## 11. Milestones

1. Core (macOS): Claude Code sessions, process + emulator detectors, policy, `status`, `run --dry-run`. **Done 2026-12-19.** Moved to milestone 2 after review: argv paths in the cwd heuristic (§4.3), the `getprop sys.boot_completed` hang probe (§4.4, needs adb), and a full state × resource policy table test. Known gap: a transcript-only session protects only the directory of its last message.
2. Executor + safety: exact-PID kills, teardown + trust, compose, build artifacts, log, notifications. **Done 2026-12-19/20**, including the items moved from milestone 1 (argv paths in the cwd heuristic, the `getprop` probe, the policy table test), a log line per decision, and a real docker compose test. The executor runs in machine-wide phases (teardowns, re-scan, emulators, processes, simulators, compose, build output) rather than per session: the order inside each group is the same, and nothing depends on grouping.
3. Timer installers for macOS, Linux and Windows; iOS simulators; Linux/Windows env reading. **Done 2026-12-20.** In daily use on macOS (launchd, every 15 min). On 2026-12-26 the tests, a pass over fake sessions, a teardown, the hook and the scheduled task ran in a Windows 11 ARM virtual machine (the x86-64 build). The same ran in an Ubuntu 26.04 virtual machine, with the systemd timer; the simulator rule and the shutdown ran on iOS 27.3 simulators. Known gaps on Windows: emulators are stopped by PID only, stopping is `TerminateProcess` without a WM_CLOSE attempt, and the end-to-end tests are Unix only. On Linux an orphan of a desktop session is reparented to `systemd --user` instead of PID 1, and counts as one of PID 1.
4. Claude Code plugin (SessionEnd hook + skill). Release: GitHub Releases, Homebrew tap, `cargo install`, README with prior-art comparison. **Done 2026-12-20**. Plugin names may not start with `claude-` (reserved), so the plugin is `ghostsweep`.

## 12. Risks

- **Internal formats change** (desktop records, env names). Mitigation: defensive parsing and "unknown ⇒ keep". The versions of Claude Code and the desktop app are not checked.
- **Wrong owner by heuristic** (ppid = 1 + cwd): it could hit a terminal process the developer started in a dead session's checkout. Accepted by decision. Mitigations: the 10 min age floor, the allowlist, and `status` starting the reason with `heuristic: orphan in`.
- **iOS simulator rule is coarse.** A simulator the developer opened by hand gets shut down after 24 h when no Claude session is active. This is documented and can be allowlisted by UDID/name.
- **PID reuse:** check the start time before every signal.
