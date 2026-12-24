# Agent guide

Polaris is a Rust workspace: a CLI that syncs a Roblox project on disk with
Roblox Studio. This file tells agents how to work on the repository. To use
the tool from an agent, read [skills/polaris/SKILL.md](skills/polaris/SKILL.md).

## Layout

| Path | Purpose |
| --- | --- |
| `crates/polaris-luau-check` | Standalone offline Luau syntax/trap checker (`serde`-only crate) |
| `src/cli` | Binary-only CLI commands + MCP server (`[[bin]] polaris`, NOT in `lib.rs`) |
| `src/client_util.rs` | Shared HTTP/session client helpers used by `lib` and `cli` |
| `src/core` | Tree, snapshots, processor (sync engine) |
| `src/middleware` | File formats: Luau, JSON, models, data |
| `src/server` | Local HTTP/MessagePack API |
| `src/config.rs` | Settings and `polaris.toml` |
| `src/templates.rs` | Templates bundled with `include_dir` |
| `assets/templates` | Template sources (`game`, `place`, `model`, ...) |
| `plugin` | Roblox Studio plugin (Luau, Rojo + Wally) |
| `skills` | Agent skills |
| `.agents/skills/polaris-fast-compile` | Fast-compile engineering playbook (crate DAG, profiles, cache hygiene) |

## Commands

Fast target-scoped iteration (see `.agents/skills/polaris-fast-compile/SKILL.md`):

```bash
cargo check --bin polaris              # after editing src/cli/*
cargo check --lib                      # after editing src/core/*, src/server/*, src/middleware/*
cargo check -p polaris-luau-check      # after editing crates/polaris-luau-check/*
cargo check --workspace --all-targets  # full workspace check
cargo test --workspace                 # full workspace tests
cargo build                            # dev binary (debug=0, 256 CGUs)
cargo build --release                  # fast incremental local release
cargo build --profile dist             # thin-LTO release (GitHub Releases only)
./target/debug/polaris --help
```

The plugin is built separately, with the CLI (never with Rojo):

```bash
cd plugin
aftman install
wally install
cd ..
./target/debug/polaris build plugin
```

## Rules

1. Templates are compiled into the binary. After editing
   `assets/templates/**`, rebuild; there is no install step.
2. Every new mapped service must exist in `DATA_MODEL_SERVICES` and pass
   `cargo test` (a test validates them against the Roblox reflection database).
3. New commands need `--help` text, a `--json` branch and an entry in the
   README command table.
4. Keep user-facing output English, stable and free of colors in JSON mode.
5. Do not add telemetry. Automatic updates run at most once per 12h in a
   detached background process only for installed binaries (never in `target/`
   dev builds or CI), verify SHA-256 against `SHA256SUMS.txt`, and can be
   disabled anytime via `POLARIS_NO_AUTO_UPDATE=1` or `polaris update --auto off`.
   All other CLI commands must work offline without touching the network unless
   the user asks for it.
6. Do not rename the `PolarisEmpty` property or the MessagePack protocol
   without updating `plugin/src/Core/Snapshot.luau` and the CLI together.
7. Preserve the Apache-2.0 license and the attribution in `NOTICE`.
8. Never build the plugin with Rojo. `plugin/src/Lib/Dom/database.msgpack` is
   MessagePack, which Rojo skips without failing, so the plugin dies on load.
   `polaris build` converts it into a ModuleScript; CI builds the plugin that
   way and fails when the build breaks.
9. Model files (`.model.json`, `.rbxm`, `.rbxmx`) are read only. Their instances
   cannot be written back into the file, so an edit made in Studio is dropped.
   Anything the user is expected to edit belongs in the directory format
   (`<Name>/init.meta.json`), which both reads and writes.
10. Keep compilation fast (`.agents/skills/polaris-fast-compile/SKILL.md`):
   never move `mod cli;` back into `src/lib.rs`, keep `[profile.dev]` and
   `[profile.test]` aligned (`debug = 0`, `codegen-units = 256`), keep `puffin`
   behind `--features profile`, never toggle `RUSTFLAGS` mid-session, and avoid
   adding unnecessary crate dependencies.

## Definition of done

- `cargo check --workspace --all-targets` clean.
- `cargo test --workspace` green.
- Manual check with the real binary (`init`, `workspace expand`,
  `list --json`) when the change is user facing.
- README and CHANGELOG updated when behavior changes.
