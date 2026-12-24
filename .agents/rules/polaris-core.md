---
trigger: always_on
description: Polaris fast-compile engineering invariants, target-scoped iteration, and release/auto-update rules
---

# Polaris Core Engineering Rules

## Fast-Compile Engineering Invariants (ALWAYS ENFORCE)
1. **Respect Crate & Target DAG**:
   - Keep `crates/polaris-luau-check` independent (depends ONLY on `serde`).
   - Keep `src/cli/*` exclusively inside `[[bin]] polaris` (`src/main.rs`), NEVER inside `src/lib.rs` (`polaris` lib). Shared HTTP/session helpers live in `src/client_util.rs`.
   - Keep `puffin` / `puffin_http` optional behind `--features profile` (never enabled in default builds).
2. **Keep `dev` and `test` Profiles Aligned**:
   - `[profile.dev]` and `[profile.test]` in `Cargo.toml` MUST keep identical `opt-level = 0`, `debug = 0`, `codegen-units = 256`, `incremental = true`, and `[profile.*.package."*"] debug = 0` so Cargo shares `.rlib` caches.
   - Keep `.cargo/config.toml` (`incremental = true`, `pipelining = true`, `rust-lld.exe` on `x86_64-pc-windows-msvc`).
   - Keep local `[profile.release]` fast (`opt-level = 2`, `lto = false`, `codegen-units = 256`, `incremental = true`, `strip = false`) and reserve `[profile.dist]` (`lto = "thin"`, `codegen-units = 1`, `strip = true`) for GitHub Releases.
3. **Never Toggle `RUSTFLAGS` Mid-Session**:
   - Changing `RUSTFLAGS` invalidates 100% of Cargo's fingerprint cache across 200+ crates. Iterate with target-scoped commands (`cargo check --bin polaris`, `cargo check --lib`, `cargo check -p polaris-luau-check`) and run one final workspace check/test gate at phase end.
4. **Zero Dependency Bloat**:
   - Do not add crates when stdlib or existing modules (`polaris::core::hash::sha256_hex`, `reqwest`, `serde_json`) suffice. Use `default-features = false` on heavy dependencies.
   - Load `.agents/skills/polaris-fast-compile/SKILL.md` before editing `Cargo.toml`, adding crates, or diagnosing slow builds.

## Auto-Update & Release Integrity Rules
- **Verified Self-Updates Only**: `polaris update` and background auto-update MUST verify downloaded release archives against `SHA256SUMS.txt` using `polaris::core::hash::sha256_hex` before replacing any binary.
- **Zero Startup Latency & Opt-Out**: Background auto-update runs at most once per 12h in a detached process, skips dev `target/` binaries and CI, and respects `POLARIS_NO_AUTO_UPDATE=1` and `polaris update --auto off|notify|on`.
- **Release Checksums**: `.github/workflows/release.yml` builds with `--profile dist` and publishes `SHA256SUMS.txt` alongside all `.zip` and `.rbxm` artifacts.
- **Zero Personal Data & Local Paths**: NEVER hardcode personal usernames, emails, or machine-specific paths (`C:\Users\<name>\...`) anywhere in source, tests, docs, or configs — always use generic placeholders (`C:\Users\dev\...`, `/home/user/...`) and dynamic OS env lookups (`directories`, `env::current_exe`, `LOCALAPPDATA`).
