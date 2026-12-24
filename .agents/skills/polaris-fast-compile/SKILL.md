---
name: polaris-fast-compile
description: >-
  [POLARIS · Fast Rust Compile Engineering] Workspace crate & lib/bin target boundaries, aligned dev/test
  Cargo profiles, linker & pipelining config, optional profiling feature, RUSTFLAGS cache hygiene, and
  target-scoped iteration commands to keep Polaris builds fast. Load whenever editing Cargo.toml, adding
  dependencies, refactoring Rust modules, or diagnosing slow builds.
---

# Polaris Fast-Compile Engineering Playbook

## 1. Crate & Target Dependency DAG (NEVER Break Acyclicity!)
Polaris separates standalone offline analysis, the sync engine library, and the CLI/MCP binary so incremental edits only recompile the affected layer:

```
crates/config-derive         (proc-macro)               <- cached forever
crates/json-formatter        (JSON pretty formatter)    <- cached forever
crates/notify-debouncer-full (FS watcher debouncer)     <- cached forever
crates/profiling             (no-op unless --features profile)
crates/polaris-luau-check    (~2.6k L, ONLY `serde`)    <- cached forever
                    ▲
src/lib.rs (`polaris` lib: core/, middleware/, server/, vfs/, templates, audit, resolution, client_util)
                    ▲
src/main.rs (`polaris` bin: src/cli/* ~18k L incl. mcp.rs + clap derives)
```

### Hard Boundary Rules
1. **NEVER put `mod cli;` back inside `src/lib.rs`**:
   - `src/cli/*` (~18k LOC, `mcp.rs`, and all `clap` proc-macro derives) belongs exclusively to the `[[bin]] polaris` target (`src/main.rs`).
   - Keeping `cli` out of `src/lib.rs` means editing ANY CLI subcommand skips recompiling `libpolaris` AND skips relinking all 5 integration test binaries (`tests/*.rs`).
   - Shared HTTP/session utilities needed by both library modules (`plugin_target.rs`) and CLI commands live in `src/client_util.rs` (part of `libpolaris`) and are re-exported into `src/cli/mod.rs`.
2. **NEVER add heavy dependencies into `crates/polaris-luau-check`**:
   - Keep `polaris-luau-check` dependent ONLY on `serde` (no `rbx_*`, `actix-web`, `reqwest`, `clap`).
   - Re-export it from `src/lib.rs` as `pub use polaris_luau_check as luau_check;`.
3. **When to extract another workspace crate**:
   - Extract a subsystem into `crates/polaris-<name>` when it exceeds ~2,500 lines AND has one-way dependencies (no cycles back into `polaris`). Good future candidates: `src/audit.rs`, `src/resolution.rs`, or splitting `src/cli/mcp.rs` into submodules.
4. **Keep `puffin` / `puffin_http` optional (`--features profile`)**:
   - Default builds MUST NEVER compile `puffin`, `puffin_http`, or `syn`/`quote` inside `profiling-procmacros`.
   - When `profile` is disabled, `#[profiling::function]`, `profiling::scope!`, and `profiling::start_frame!` expand to zero-cost no-ops.

## 2. Cargo Profile Alignment & Linker Hygiene (`Cargo.toml` + `.cargo/config.toml`)
- **Zero-duplication `dev` / `test` alignment**:
  - `[profile.dev]` and `[profile.test]` MUST keep identical `opt-level = 0`, `debug = 0`, `codegen-units = 256`, `incremental = true`, and `[profile.*.package."*"] debug = 0`.
  - This guarantees `cargo check`, `cargo build`, and `cargo test` share 100% of `.rlib` artifacts in `target/debug` without duplicating ~200+ external dependencies.
- **Fast Linker & Pipelining (`.cargo/config.toml`)**:
  - `incremental = true` and `pipelining = true` overlap metadata emission with downstream crate compilation.
  - `x86_64-pc-windows-msvc` uses `linker = "rust-lld.exe"`; `x86_64-pc-windows-gnullvm` uses LLVM `lld` natively.
- **Fast Local Release vs Distribution Release**:
  - Local `cargo build --release` uses `opt-level = 2`, `lto = false`, `codegen-units = 256`, `incremental = true`, `strip = false` for fast iteration.
  - GitHub Releases (`.github/workflows/release.yml`) MUST use `cargo build --profile dist` (`opt-level = 3`, `lto = "thin"`, `codegen-units = 1`, `incremental = false`, `strip = true`).

## 3. `RUSTFLAGS` Cache Hygiene (Biggest Hidden Trap!)
- Toggling `RUSTFLAGS` mid-session (e.g. empty `RUSTFLAGS` for `cargo check`, then `RUSTFLAGS="-D warnings"` for `cargo test`) **invalidates 100% of Cargo's fingerprint cache across all 200+ crates** and triggers a full rebuild!
- **Mandatory rule**:
  - Iterate with `RUSTFLAGS` unset using target-scoped `cargo check` / `cargo test` commands.
  - Run ONE final strict verification gate at phase end with `RUSTFLAGS="-D warnings"` (or use `cargo clippy --workspace --all-targets -- -D warnings` which uses its own fingerprint without poisoning `cargo build` caches!).

## 4. Target-Scoped Fast Iteration Commands
Never rebuild every test binary when editing one layer:

| Edited Area | Fastest Check | Fastest Targeted Test |
| :--- | :--- | :--- |
| `crates/polaris-luau-check/` | `cargo check -p polaris-luau-check` | `cargo test -p polaris-luau-check --quiet` |
| `src/cli/*`, `src/main.rs` | `cargo check --bin polaris` | `cargo test --bin polaris <filter> --quiet` |
| `src/core/`, `src/server/`, `src/middleware/` | `cargo check --lib` | `cargo test --lib <filter> --quiet` or `cargo test --test sync_engine --quiet` |
| Full workspace verification (phase end) | `cargo check --workspace --all-targets` | `cargo test --workspace --quiet` |

## 5. Dependency & Code-Level Compile-Speed Discipline
- **No unnecessary crates or default features**: Before adding a crate to `Cargo.toml`, check if stdlib, an existing Polaris module (e.g. `core::hash::sha256_hex`, `reqwest`, `serde_json`), or a small helper covers it. Always pass `default-features = false` on heavy crates (`reqwest`, `actix-web`, etc.) and enable only required features.
- **Avoid proc-macro & generic bloat**: Prefer concrete slices (`&[T]`, `&str`) or `&dyn Trait` on CLI/serialization paths over deep generic monomorphization.
- **File modularity (`<= ~500–800` lines)**: Split growing files (especially `src/cli/mcp.rs` and `src/server/sync_ops.rs`) into focused submodules to maximize parallel `codegen-units = 256` utilization and minimize incremental invalidation radius.
- **Profile slowdowns empirically**: Run `cargo build --timings` and inspect `target/cargo-timings/cargo-timing.html` before refactoring to verify where rustc/LLVM actually spends time.
