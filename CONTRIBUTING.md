# Contributing

Thank you for helping. Bug reports, ideas and pull requests are welcome.

## Reporting a bug

Open an issue with the output of `ghostsweep status --all` and, if something was cleaned or kept wrongly, the matching lines of `ghostsweep log --all`. Passwords and tokens in command lines are replaced by `***`, but check the text for private paths and names before you post it.

If something was stopped or deleted that should have stayed, say so in the title. Those issues come first.

## Building and testing

```bash
cargo build
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs the same on macOS, Linux and Windows. The docker test runs only where docker is available.

> [!WARNING]
> Do not try a development build with `cargo run -- run` on a machine with real sessions. With a wrong home directory every session looks gone, and a pass in auto mode stops their processes. Use `cargo test`: the tests confine a pass to their own processes (SPEC §10).

## Rules for a change

- **When in doubt, keep.** Whatever cannot be read or decided must never lead to stopping or deleting something.
- The policy is in `src/assess.rs`, `src/disk.rs`, `src/simulator.rs` and `src/docker.rs`: pure functions over a snapshot. Acting is in `src/pass.rs` and `src/executor.rs`. Please keep them apart.
- A change of behavior needs a test that fails without it, and an update of [SPEC.md](SPEC.md).
- Add a line to [CHANGELOG.md](CHANGELOG.md) if a user would notice the change.

## Pull requests

Keep one change per pull request, and say why it is needed. Contributions are licensed as MIT OR Apache-2.0, like the project.
