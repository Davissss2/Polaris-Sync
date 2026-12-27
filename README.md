<div align="center">
  <img src="assets/branding/polaris-banner.png" alt="Polaris — Roblox Sync Tool" width="100%" />

  <p><strong>Roblox Sync Tool</strong></p>

  <p>Two-way sync between your filesystem and Roblox Studio.<br />
  Complete workspace, zero magic.</p>

  <p>
    <a href="LICENSE.md"><img alt="License" src="https://img.shields.io/badge/license-Apache--2.0-2E7DFF" /></a>
    <img alt="Rust" src="https://img.shields.io/badge/rust-1.75%2B-7B61FF" />
    <img alt="Platforms" src="https://img.shields.io/badge/platform-windows%20%7C%20macOS%20%7C%20linux-05070D" />
    <img alt="Status" src="https://img.shields.io/badge/status-alpha-2E7DFF" />
  </p>

  <p>
    <a href="#quick-start">Quick start</a> &middot;
    <a href="#commands">Commands</a> &middot;
    <a href="#built-for-tools-and-ai-agents">AI &amp; tooling</a> &middot;
    <a href="#project-layout">Project layout</a> &middot;
    <a href="#roadmap">Roadmap</a>
  </p>
</div>

---

Polaris keeps a Roblox project on disk and a place in Roblox Studio in
sync. Edit files locally and Studio updates. Build inside Studio and clean
files come back to disk. No lock files, no generated blobs, no surprises.

It is the engine of the project: the part that owns the file system, the
DataModel tree and the local server the Studio plugin talks to.

> Polaris is a fork of [Argon](https://github.com/argon-rbx/argon), rebuilt
> around a different goal: a workspace that maps **every** service Roblox
> creates, and a command line that tools and AI agents can drive without
> guessing.

## Why Polaris

| | |
| --- | --- |
| **Complete workspace** | A new project maps all 17 services of a fresh place, so anything you build in Studio is persisted instead of living in memory. |
| **Two-way sync** | Scripts, instances and properties flow both ways with conflict-safe filtering and a debounced writer. |
| **Built for agents** | Every command is non-interactive with `--yes`, and `--json` (or `POLARIS_JSON=1`) prints machine-readable output on stdout while logs stay on stderr. |
| **Multi-project** | Serve several places at the same time; each one gets its own session and port, and `polaris list` shows them all. |
| **No telemetry, verified updates** | Zero analytics. Installed binaries check for SHA-256 verified updates in the background at most once per 12h (`polaris update --auto off` or `POLARIS_NO_AUTO_UPDATE=1` to disable). |
| **Your files, your rules** | Delete a service entry and it is gone. Add one back with `polaris workspace expand`. |

## Polaris vs Argon

Polaris is a fork of [Argon](https://github.com/argon-rbx/argon) under Apache-2.0,
so the sync engine is the same. What changed is the part you feel every day:
the defaults, the feedback and the things you can drive from a script.

| | Argon | Polaris |
| --- | --- | --- |
| Two-way sync | off (`twoWaySync = false`) | **on**, so an edit in Studio reaches the disk |
| Instance sync | scripts only (`onlyCodeMode = true`) | **whole instances**, so a GUI built in Studio is persisted |
| Property syncback | off | **on** for anything that is not a script |
| Unknown instances | deleted on connect | **kept**, so a hand-edited place is not wiped |
| Prompts | `Always`, a dialog on every connect | `Never`, plus a confirmation when a sync would delete more than `RemovalsThreshold` (25) instances |
| Auto reconnect | off | **on** |
| Session security | no token | `--secure` plus a `Token` setting in the plugin (opt-in today) |
| Sync state | not reported | `Syncing` / `Synced` / `Error` in the panel, the failing message under it, and a badge on the toolbar icon |
| Reflection lookups | database built at load, descriptor allocated per property | database built on first use, descriptors cached per class and property |
| Model files | property update panics the server | the change is dropped with a warning (source; next release) |

On the command line Polaris adds `list`, `info`, `workspace`, and SHA-256
verified `update` (with opt-out 12h background auto-updates via
`polaris update --auto on|notify|off` or `POLARIS_NO_AUTO_UPDATE=1`), the
`--json` and `--yes` global flags, and a `Token` handshake the plugin can speak.

The interface is Polaris' own too. Icons are drawn at runtime from code, the
palette and wordmark come from the project logo, and no Argon asset is loaded,
as the `NOTICE` file requires.

## Install

Windows, one file: download [`dist/PolarisSetup.exe`](dist/PolarisSetup.exe) and
double click it. It installs the CLI under `%LOCALAPPDATA%\Polaris\bin`, adds it
to your user `PATH` and copies `Polaris.rbxm` into the Roblox Studio plugins
folder, so both halves are ready in one step. It is a per user install: no
administrator prompt. Restart Studio afterwards, it only reads the plugins
folder on startup.

```
PolarisSetup.exe                     # install or update
PolarisSetup.exe -Version v0.1.0     # pin a release
PolarisSetup.exe -NoPlugin           # CLI only
PolarisSetup.exe -Force              # replace an existing plugin build
PolarisSetup.exe -Uninstall          # remove the CLI, the PATH entry and the plugin
```

The exe is not code signed, so SmartScreen shows "Windows protected your PC".
Choose *More info* and *Run anyway*, or use the PowerShell one liner below
instead.

Windows (PowerShell):

```powershell
powershell -c "irm https://raw.githubusercontent.com/Davissss2/Polaris-Sync/main/install.ps1 | iex"
```

Linux and macOS:

```bash
curl -fsSL https://raw.githubusercontent.com/Davissss2/Polaris-Sync/main/install.sh | sh
```

The installer picks the right binary for your OS and architecture from the
latest release, installs it and, on Windows, adds it to your user `PATH`.
Pin a version with `-Version v0.1.0` (PowerShell) or
`POLARIS_VERSION=v0.1.0` (shell); choose the destination with `-Dir` or
`POLARIS_INSTALL_DIR`. Builds exist for Windows, macOS and Linux on x86_64
and aarch64.

Already have Rust? `cargo install --git https://github.com/Davissss2/Polaris-Sync`
also works.

### Editor extension

[`dist/polaris-0.3.0.vsix`](dist/polaris-0.3.0.vsix) wraps the CLI in VS Code
(and anything that takes a `.vsix`: Cursor, VSCodium, Qoder):

```
code --install-extension dist/polaris-0.3.0.vsix
```

It adds a status bar entry with the ports of the running sessions (amber when
one reports itself unhealthy), a menu with start, stop, build, new project,
install plugin and session info, and the same commands in the palette. It
reads `polaris list --json`, so it never guesses: if the CLI is not on `PATH`,
point `polaris.executable` at it.

It is published on [Open VSX](https://open-vsx.org/extension/Davissss2/polaris),
which covers VSCodium, Gitpod and other editors that read that registry:

```
code --install-extension Davissss2.polaris
```

VS Code itself uses the Microsoft Marketplace, where it still has to be
uploaded separately; until then the `.vsix` above installs everywhere.

## Quick start

```bash
# 1. Install the Studio plugin (downloads the matching build)
polaris plugin install

# 2. Scaffold a workspace with every service mapped
polaris init my-game
cd my-game

# 3. Start the local server and open Studio
polaris serve

# 4. Build a place file whenever you need one
polaris build
```

Already have a project that only maps a few services?

```bash
polaris workspace expand
```

## Commands

| Command | What it does |
| --- | --- |
| `polaris init [path]` | Create a project from a template (`game`, `place`, `model`, `plugin`, `package`, `quick`, `empty`) |
| `polaris serve [path]` | Start the local server (`--workspace <dir>`, `--daemon`, `--scripts-only`, `--initial-sync studio-first\|none\|disk-first`, `--multi <projects...>`, `--port 0`, `--secure`, `--no-validate`, `--no-switch-plugin`), enforcing Studio-first initial connect and baseline SHA-256 verification on watcher edits, or stop only `serve` daemons safely with `polaris serve stop [--all\|--port <P>]` |
| `polaris switch-port <port>` | Remotely switch which host/port the Roblox Studio plugin points to without touching Studio UI (aliases: `set-port`, `plugin-port`) |
| `polaris status [path]` | Verify real Studio connection, `placeId`/`gameId` binding match, Team Create state, queued Playtest writes, pending prompts and syntax errors |
| `polaris push [path]` | One-shot push to Studio with remote Studio drift guard against `.polaris/sync-baseline.json` (`--fail-on-remote-drift` default ON, opt-out `--force-overwrite`, `REMOTE_STUDIO_DRIFT`), real Studio `loadstring` compile check (`compileErrors`), live SHA-256 sync verification (`inSync`, `mismatched`), and `IN_PLAY_MODE` guard (`--mode edit\|server\|client`, `--scripts-only`, `--dry-run`) |
| `polaris pull [path]` | One-shot pull of changes from Roblox Studio back to disk (`--studio`, `--scripts-only`, `--dry-run`) |
| `polaris pull-instance <path> -o <file>` | Extract a specific Studio subtree (e.g. `game.StarterGui.HUD`) directly to `.rbxmx` or `.rbxm` |
| `polaris push-instance <file> --parent <path>` | Inject a single `.rbxmx` or `.rbxm` model/UI into a Studio parent (`--replace` by default) with atomic undo, even in `--scripts-only` mode |
| `polaris import-rbxmx <file\|dir> --parent <path>` | Batch-import one `.rbxmx`/`.rbxm` file or an entire directory (e.g. `KeyframeSequence` animations) into Studio natively, auto-creating missing parent folders |
| `polaris save [--notes "..."]` | Commit Team Create script drafts and trigger native Roblox Studio save |
| `polaris smoke-play [--duration 3]` | Atomic Smoke Playtest (native plugin probe, zero `loadstring`): starts Play for N seconds with adaptive heavy-map Client wait, captures Server/Client + `SurfaceAppearance`/`ContentId` engine errors, verifies `LocalPlayer` spawned and `Y >= -50`, optional `--check-ui`, then stops Play automatically |
| `polaris bootstrap <dir> --from-studio` | Recover a live Studio place in one atomic command: creates `default.project.json` (bound to `placeId`/`gameId`), `polaris.toml`, pulls all scripts via chunked blob relay, and registers in workspace daemon |
| `polaris ship [path]` | 1-shot verified ship pipeline: offline Luau check + traps/typecheck (`--changed-only`, `--baseline`) -> drift-guarded SHA-256 push (`--scripts-only`, `--fail-on-remote-drift` default ON, opt-out `--force-overwrite`) -> optional `--check-assets` -> native `smoke-play` |
| `polaris tree [path] [--bounds]` | Inspect live Studio DataModel hierarchy; `--bounds` returns native JSON with `pos`, `size`, `SpawnLocations`, `ProximityPrompts`, and `Lighting` |
| `polaris diff [path]` | Show live disk vs Studio script differences (with structured `changes: [{ file, instancePath, kind, studioSha, diskSha, baselineSha }]` on `--scripts-only --json`) plus visual drift/summary for `StarterGui` (`DisplayOrder`), `Lighting`, and `SurfaceAppearance` (`--studio`, `--scripts-only`, `--no-visual`) |
| `polaris sync-file <file>` | Atomically sync a single file with SHA-256 checksum and drift conflict detection (`--direction push\|pull\|auto`, `--expected-hash`) |
| `polaris check [target] [--typecheck]` | Offline Luau syntax + lint pre-validator for a script or project; `--typecheck` supports `--changed-only`, `--baseline`, `--update-baseline`; `--lint-traps` supports `-- polaris-ignore <rule>` |
| `polaris audit-assets [path]` | Audit `SoundId`, `MeshId`, `ColorMap`, `TextureId`, `Image` and script asset URIs (`--studio` runs live native `SurfaceAppearance`/`ImageLabel` `DecalId` validation + preload + `Sound.TimeLength > 0.05`; `--resolve-images` batch-resolves `DecalId -> ImageId`) |
| `polaris resolve-assets [ids...]` | Fast native Studio validator/resolver (no `loadstring`): scans live `SurfaceAppearance` (`ColorMap`/`NormalMap`/`MetalnessMap`/`RoughnessMap`), `ImageLabel`/`ImageButton`, and `MeshPart.TextureID` to detect `DecalId`/AssetType mismatches before Play and resolve `DecalId -> ImageId` (`--fix` auto-repairs with undo) |
| `polaris exec <code>` | Execute Luau in Studio (`--mode edit\|server\|client`, `--timeout <sec>` up to 300s) returning structured `{ ok, result, logs, error, traceback }` |
| `polaris mcp` | Built-in Model Context Protocol (MCP) server over stdio JSON-RPC 2.0 for AI agents (auto-detecting `games/` workspaces with `--scripts-only` by default) |
| `polaris build [path]` | Build a `.rbxl` / `.rbxlx` (or `.rbxm` / `.rbxmx`) |
| `polaris sourcemap` | Emit a JSON sourcemap of the instance tree |
| `polaris list` | Every session with its project, address, port, PID and status |
| `polaris info` | Services, folders, project type and live session address |
| `polaris workspace expand` | Map every missing service without touching existing folders |
| `polaris consent` | Show, accept or reject the confirmation a session is waiting on |
| `polaris studio` | Launch a new Roblox Studio instance |
| `polaris debug [mode]` | Start or stop a playtest (`play`, `run`, `start`, `stop`) |
| `polaris stop` | Stop one session, or all of them with `--all` |
| `polaris config` | Read, set, export or reset global and workspace settings |
| `polaris plugin` | Install the Studio plugin from the latest release (or a local `.rbxm`) |
| `polaris update` | Check or apply SHA-256 verified GitHub releases (`--check`, `--version <tag>`, `--force`, `--no-plugin`, `--auto on\|notify\|off`) |
| `polaris doc` | Open the project page in your browser |

Global flags: `--yes` (no prompts), `--json` (machine output), `-v/-q`
(verbosity), `-C` (colors), `-B` (backtrace).

## Project layout

A `game` project is a one-to-one mirror of the Roblox DataModel:

```text
my-game/
├── default.project.json
├── src/
│   ├── Workspace/
│   ├── Players/
│   ├── Lighting/
│   ├── MaterialService/
│   ├── ReplicatedFirst/
│   ├── ReplicatedStorage/
│   ├── ServerScriptService/
│   ├── ServerStorage/
│   ├── StarterGui/
│   ├── StarterPack/
│   ├── StarterPlayer/
│   │   ├── StarterCharacterScripts/
│   │   └── StarterPlayerScripts/
│   ├── Teams/
│   ├── SoundService/
│   ├── TextChatService/
│   ├── LocalizationService/
│   └── TestService/
└── Packages/            # Wally, when enabled
```

Anything you drop in `src/Workspace` shows up in Studio, and anything you
build in Studio lands back in `src/Workspace`. Removing a service is
deleting its entry from `default.project.json` and its folder.

### Supported formats

| Kind | Files |
| --- | --- |
| Scripts | `.luau`, `.lua`, `.server.luau`, `.client.luau` and their `init` variants |
| Instances | `*.model.json`, `*.meta.json`, `*.data.json` |
| Roblox models | `.rbxm`, `.rbxmx` |
| Data | `.json`, `.toml`, `.yaml`, `.csv`, `.txt`, `.md`, `.msgpack` |

> Meshes are a special case: Roblox stores geometry in the cloud, so a
> `MeshPart` only carries a `MeshId`. A `.rbxm` model with a valid
> `MeshId` syncs as-is; importing raw `.fbx` files automatically is on the
> roadmap through the official Open Cloud assets API.

## Built for tools and AI agents

Every command speaks JSON when you ask for it. Output goes to stdout,
logs go to stderr, exit codes are meaningful.

```bash
polaris init ./demo --json
```

```json
{
  "name": "demo",
  "project": "./demo/default.project.json",
  "workspace": "./demo",
  "template": "game"
}
```

```bash
polaris list --json
```

```json
[
  {
    "id": "0",
    "project": "/home/me/games/a/default.project.json",
    "address": "http://localhost:8000",
    "pid": 4084,
    "running": true
  }
]
```

```bash
polaris info --json     # services, folders, type, session address
polaris exec 'print(game.Workspace)'
```

Agents do not need any extra server. Load the bundled skill and let it drive
the CLI:

- [skills/polaris/SKILL.md](skills/polaris/SKILL.md) — task oriented playbook
  (discover sessions, create instances, edit properties, verify a sync)
- [AGENTS.md](AGENTS.md) — how to work on this repository itself

Drop the skill folder into your agent's skills directory (for example
`.claude/skills/polaris`) and it will know when and how to call Polaris.

## Security

The server only listens on `localhost`, but by default any local process can
talk to it. Start it with `--secure` to require a session token:

```bash
polaris serve --secure      # prints the token, also stored in ~/.polaris/token
```

Paste that token once in the plugin settings (`Session Token`). The CLI reads
it from disk on its own, so `polaris exec`, `polaris list` and `polaris stop`
keep working without extra flags. Without a token the server prints a warning
on startup.

## Configuration

Settings live in `polaris.toml` (workspace) or `<data dir>/config.toml`
(global). Legacy `argon.toml` files are still read, and the legacy data
directory is migrated automatically.

```bash
polaris config --list
polaris config port 8000
polaris config --default        # back to defaults
polaris config --export my.toml
```

## Connecting

The Studio plugin does not connect on its own (`AutoConnect` defaults to
`false`). Start the server, open the Polaris panel in Studio and press Connect.
Nothing is written to the place until you do.

Binding a project to its place makes connecting safe and automatic again: with
`placeIds` (or `gameId`) in `default.project.json`, the plugin refuses any other
place. A project that declares neither is accepted everywhere, so the plugin
asks for confirmation before applying its tree, and `KeepUnknowns` merges it
with whatever is already open instead of replacing it.

```bash
polaris info ./my-game --json    # gameId and placeIds, to check before connecting
```

When `AutoConnect` is turned back on in the plugin settings, the confirmation
above still runs, so an unattended connection cannot overwrite a place by
surprise.

A confirmation that is waiting on screen is not invisible: `polaris list` shows
it in the `Pending` column, and an agent can answer it without a click.

```bash
polaris consent             # what is it waiting on
polaris consent --accept    # same as pressing Continue or Accept
polaris consent --reject    # same as pressing Cancel
```

The server also refuses to serve the wrong place: the plugin sends the `placeId`
and `gameId` it is attached to when it subscribes, and a project that declares a
different one gets a `409` instead of a session. `list --json` reports the
`placeId` of each session, so two projects served at once can be told apart
without opening Studio.

## Known limitations

- Deleting an instance in Studio deletes its files, so the plugin asks before
  writing any removal back. `move_to_bin` (on by default) sends the files to the
  system bin instead of erasing them; turn it off only if you have backups.

## Roadmap

- [x] Polaris Studio plugin (fork of the Argon plugin, session auth, structured `exec`)
- [x] Built-in MCP server (`polaris mcp`) for AI agents over stdio JSON-RPC 2.0
- [x] One-shot `push`, `pull`, `diff`, `sync-file`, `status`, `check`, `audit-assets` and multi-project routing (`serve --multi`)
- [ ] `polaris import <place.rbxl>` to scaffold a project from an existing place
- [ ] `polaris asset` for mesh uploads through Roblox Open Cloud
- [ ] Local dashboard: sessions, instance tree, inspector, live logs

## Development

```bash
cargo build
cargo test
./target/debug/polaris --help
```

Templates are bundled into the binary from `assets/templates`, so no
build step is needed after editing them.

## License and attribution

Apache-2.0. Polaris is an independent fork of
[Argon](https://github.com/argon-rbx/argon), also Apache-2.0. The original
license text is preserved in [LICENSE.md](LICENSE.md) and attribution
lives in [NOTICE](NOTICE). "Argon", its logo and its assets belong to
their respective owners and are not part of this distribution.
