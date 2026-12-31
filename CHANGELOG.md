# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), that adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.9] - 2026-12-16

### Added

- Native remote Studio drift protection (Team Create safety) across CLI, daemon, MCP, and Studio plugin:
  - Per-project script SHA-256 baseline persisted atomically in `.polaris/sync-baseline.json` (`scripts` + `instancePaths` maps) after successful `pull`, `push`, `sync-file`, `studio_sync_files`, watcher syncs, and Studio syncback writes
  - `--fail-on-remote-drift` (default ON, opt-out via `--force-overwrite` or `--fail-on-remote-drift=false`) on `polaris push`, `polaris ship`, `POST /push`, and MCP `polaris_push` / `polaris_ship`: compares live Studio SHA-256 against `.polaris/sync-baseline.json` BEFORE mutating Studio and aborts with HTTP `409`, `errorCode: "REMOTE_STUDIO_DRIFT"`, and `driftedScripts[]` if any script changed remotely in Studio since baseline and differs from disk
  - `polaris serve` initial-connect and file-watcher protection: `--initial-sync studio-first|none|disk-first` (default `studio-first`), `initialSyncMode`/`hasBaseline`/`requiresInitialPull` in `/details` and `/status`, Studio plugin default `InitialSyncPriority = "None"` suppressing automatic disk->Studio overwrites on connect (and requiring explicit `polaris pull` in `--scripts-only` without baseline), plus live `Studio SHA == baseline SHA` verification on every file-watcher script edit before pushing `SyncChanges`
  - Structured deterministic `changes: [{ file, instancePath, kind: "studio_only"|"disk_only"|"modified", studioSha, diskSha, baselineSha }]` array always emitted on `polaris diff --scripts-only --json` (`POST /diff` + Studio plugin `studioSha` caching)

- `polaris_install_mesh` ground-snapping, slope filtering, and hitch-free batching: added `snapToGround`, `embedDepth` (e.g. `0.4`), `maxSlopeDeg` (e.g. `28`), `alignToNormal`, `groundPaths`, `ignorePaths`, `ignoreWater`, `respectCanCollide`, `rayStartY`, `rayLength`, and `yieldEvery` (automatic `task.wait()` every ~25 placements in large batches) so trees/props/buildings seat cleanly on the exact base of their world bounding box against `Workspace.Terrain` and map floors without freezing Studio
- `polaris_apply_lighting` MCP tool (`POST /apply-lighting`, `StudioQuery.applyLighting`): atomically configures `Lighting` (`Technology=Future`, `ClockTime`, `Brightness`, `Ambient`, `OutdoorAmbient`, `ColorShift_Top`, `ShadowSoftness`), `Atmosphere`, `BloomEffect`, `SunRaysEffect`, `ColorCorrectionEffect`, and `Sky` from verified cinematic presets (`sunny_cartoon`, `cozy_golden`, `backrooms_fluorescent`, `fantasy_mist`, `night_neon`) or custom overrides with atomic `Ctrl+Z` undo
- `polaris_terrain_river` and `polaris_terrain_path` MCP tools (`POST /terrain-river`, `POST /terrain-path`, `StudioQuery.terrainSpline`): smoothly carve Catmull-Rom riverbeds in `Workspace.Terrain`, fill with real `Enum.Material.Water` (configuring `WaterColor`, `WaterTransparency`, `WaterWaveSize`, `WaterWaveSpeed`, `WaterReflectance`), seal beds/rims, and automatically paint sloped banks/roads (`Sand`/`Rock`/`Cobblestone`/etc.) in chunked yielding voxel passes with atomic `Ctrl+Z` undo
- Safe `<= 1000`-character per-line log truncation across Studio plugin `LogCapture.luau`, `PlaytestClientRelay.luau`, `Executor.luau`, daemon `Core`, and MCP `polaris_logs` (truncating before string scanning/lowering so accidental recursive table dumps like `AssemblyRootPart` never bloat logs or stall Studio)
- Native `SmokeProbeRequest` (`POST /smoke-probe`) in the Studio plugin (`StudioQuery.smokeProbe`): `polaris smoke-play` and `polaris ship --check-ui` now run `playerPos`, void check, UI audit (`TextFits`, overlaps, `ScreenOrientation=Sensor`), and Playtest log capture natively without calling `loadstring()` (fixing `Polaris.Executor:201 loadstring() is not available` on Client/Server)
- Adaptive Client connect wait in `polaris smoke-play` and `polaris ship` (`--boot-timeout` default 30s + adaptive grace after Server connects, plus 4x Playtest bridge retry in `init.server.luau`) so heavy maps with 300+ MeshParts connect reliably before probing
- Engine/asset error capture in `LogCapture.luau` + `smoke-play`: detects and promotes `Unable to generate SurfaceAppearance`, `Asset type does not match requested type`, and `ContentId` errors across `MessageOut` and `LogService:GetLogHistory()` (Server, Client, and post-Play Edit history) into `assetErrors`
- Real detached daemon flag `polaris serve --daemon` (`-D`) across single-project, `--workspace`, `--multi`, and `--live` modes, with fixed Windows Job Object detachment (no conflicting `DETACHED_PROCESS | CREATE_NO_WINDOW` flags, `\\?\` verbatim path stripping for WMI `Win32_Process.Create`) and readiness probe output
- Automatic `games/` workspace detection in MCP `polaris_status(autoStart=true)` (respecting `POLARIS_WORKSPACE`, MCP `rootUri`/`workspaceFolders`, and `cwd` ancestors) starting `--workspace games --scripts-only` by default instead of falling back to `liveOnly`
- Native `polaris resolve-assets` CLI command, `polaris_resolve_assets` MCP tool, `POST /resolve-assets` endpoint, and `StudioQuery.resolveAssets` plugin handler (zero `loadstring`): validates live Studio `SurfaceAppearance` (`ColorMap`/`NormalMap`/`MetalnessMap`/`RoughnessMap`), `ImageLabel`/`ImageButton`, and `MeshPart.TextureID` to detect `DecalId`/AssetType mismatches before Play, resolve `DecalId -> ImageId`, and optionally `--fix` with `Ctrl+Z` undo; also integrated into `polaris audit-assets --studio` and `polaris ship --check-assets`
- `polaris bootstrap <dir> --from-studio` CLI command and `polaris_bootstrap` MCP tool: atomically generates `default.project.json` (bound to Studio `placeId`/`gameId` with `$ignoreUnknownInstances: true`), `polaris.toml` (`scripts_only = true`), pulls all Studio scripts via chunked 700 KB blob relay (bypassing `execute_luau` 100 KB truncation), and auto-registers the route on any running workspace daemon
- `polaris check --typecheck --changed-only [--base-ref <ref>]` and `--baseline <file>` / `--update-baseline` (also wired into `polaris ship`, `polaris_check`, and `polaris_ship`): typecheck only git-modified files or suppress legacy diagnostics via line-independent JSON baselines so strict typechecking works on legacy codebases
- Visual/scene drift & summary in `polaris diff` / `polaris_diff` (`--no-visual` / `includeVisual`): tracks and diffs `StarterGui` `ScreenGui` (`DisplayOrder`, collisions, `Enabled`), `Lighting` properties & post-effects, and `SurfaceAppearance` textures (`ColorMap`, `NormalMap`, `MetalnessMap`, `RoughnessMap`, empty `ColorMap` warnings) alongside script diffs
- `polaris import-rbxmx <file|dir> --parent <path>` CLI command and `polaris_import_rbxmx` MCP tool: batch-imports single files or entire folders of `.rbxmx`/`.rbxm` instances (such as `KeyframeSequence` animations) into Studio natively with auto-parent folder creation; unified `--project <path>` flag across `status`, `push`, `pull`, `diff`, `ship`, and `bind` alongside positional `[PROJECT]`
- `polaris.toml` `[lint]` configuration (`ignore = [...]` and `rig = "R6"` to suppress `trap-motor6d-no-animconstraint` on R6 projects) plus refined `trap-billboardgui-on-npc` exclusions for custom `ProximityPrompt` UI, district waypoints, and HP/damage bars
- `polaris serve --detach` alias for `--daemon` (`-D`) with `CREATE_BREAKAWAY_FROM_JOB | DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP` Windows Job Object breakaway before WMI fallback
- `polaris check --compact` concise `file:line: [code] message` output, separated `syntaxIssueCount` / `typecheckErrorCount` fields in `--json`, short cleaned `[game/...]` diagnostic paths, and automatic `globalTypes.d.luau` augmentation for modern `Enum.Font` members (`MontserratBold`, `BuilderSans*`, `Arimo`, etc.)

### Fixed

- **[P0]** Closed remaining fail-open and batch remote-drift overwrite paths so stale local scripts can never overwrite live Studio work:
  - `POST /sync-files` (MCP `polaris_sync_files`): added fail-closed `VerifySyncRequest` + `.polaris/sync-baseline.json` drift guard (default ON, opt-out ONLY via `forceOverwrite: true` or `failOnRemoteDrift: false`; `force: true` no longer bypasses remote drift) returning HTTP `409 REMOTE_STUDIO_DRIFT` or `503 REMOTE_DRIFT_CHECK_FAILED` before mutating Studio
  - `POST /sync-file` (`polaris sync-file`): added `IN_PLAY_MODE` guard, switched `push` and `auto` 3-way conflict detection for scripts to `.polaris/sync-baseline.json` (`409 REMOTE_STUDIO_DRIFT` when Studio drifted or differs without baseline), and isolated the unmapped new-file `rescan_disk` branch to only the target subtree with pre-push `VerifySyncRequest` drift verification
  - `POST /push` and live watcher (`Processor`): switched pre-push `VerifySyncRequest` timeout/failure and `unreadable_source` replies from fail-open to fail-closed (`503 REMOTE_DRIFT_CHECK_FAILED` / `409 REMOTE_STUDIO_DRIFT`), disabled blind `force_full` pushes when drift guard is active, and re-verified baseline drift before reconcile

- **[P0]** Prevented silent Studio overwrite on initial connect and filesystem watch:
  - Added `--initial-sync <none|pull|push>` (default `none`; aliases `--no-initial-push`, `--pull-first`, legacy `studio-first`/`disk-first`), `--no-watch` / `--manual-sync` (disables filesystem auto-push so only explicit `push`/`ship`/`sync-file` write to Studio), and `--force-initial-push` (required to allow `--initial-sync push`)
  - Hardened `Consent` (`-y`/`--yes` NEVER auto-approves initial Studio overwrite prompts without explicit `--force-initial-push`) and Studio plugin `Core:run()` (default `none` suppresses `InitialSyncPriority = "Server"`, `pull` pulls Studio -> disk)
  - MCP `polaris_pull(autoStart=true)` now starts daemons with `--no-initial-push --no-watch` (or reuses an active `--live` bridge) so Studio is never overwritten prior to pull
- **[P0]** Supported `pull`, `diff`, `push`, `ship`, and `sync-file`/`sync-files` directly over `polaris serve --live`:
  - Added `Core::new_on_live_bridge` and `Router::resolve_for_project_sync` / `resolve_plugin_sync_core` so passing `[PROJECT]` / `--project` against a `--live` daemon validates `placeId`/`gameId` against `default.project.json` and runs sync operations without mounting a file-watcher; added on-demand snapshot reconciliation in `plugin/src/Core/init.luau` (`SyncChanges`, `InspectFileRequest`) and automatic ancestor `default.project.json` inference in `polaris sync-file`
- **[P1]** Fixed `polaris bootstrap --from-studio` (and `polaris snapshot`) failing on Studio `0.751+` with `Request to private/reserved IP addresses is not allowed`: replaced `.replace("localhost", "127.0.0.1")` with `plugin_target::studio_safe_daemon_url` (`127.0.0.1`/`::1`/`0.0.0.0` -> `localhost`) and added inline RPC return for small bootstrap bundles (`<= 6 KB`)
- **[P1/P2]** Fixed Playtest (`Play Solo`) execution hangs, missing `role="client"` bridge, and Windows `serve -D` handle inheritance:
  - `plugin/src/Executor.luau`: wrapped `loadstring()` and full execution coroutine in `pcall` so disabled/unavailable `loadstring()` never hangs `polaris_exec` until 15s `EXEC_TIMEOUT`, returning structured `errorCode` (`LOADSTRING_DISABLED` / `LUAU_COMPILE_ERROR`) immediately; added native temporary `ModuleScript` Luau compilation fallback (`Archivable = false`, destroyed in cleanup) so `polaris_exec(mode="server"|"client")` works out of the box in Play Solo even when `ServerScriptService.LoadStringEnabled = false`
  - `plugin/src/init.server.luau` + `plugin/src/PlaytestClientRelay.luau`: registered and connected `role="client"` during Play Solo (direct HTTP when permitted, or Client Plugin `PluginRpcFunc` / `ClientRelay` + replicated temporary `ModuleScript` bridged via Server plugin) so `polaris_logs(mode="client")`, `polaris_tree(mode="client")`, `polaris_inspect(mode="client")`, `polaris_search(mode="client")`, `polaris_set_props(mode="client")`, and `polaris_exec(mode="client")` work seamlessly on `:8000`
  - `src/program.rs`, `src/cli/serve.rs`, `src/cli/update.rs`: ensured Windows detached spawns (`polaris serve -D` and background auto-update) always pass `bInheritHandles = FALSE` (never falling back to `std::process::Command::spawn()`), added `detach_stdio_for_daemon()` (`SetStdHandle` to `NUL` + closing old std handles + `FreeConsole()`) in `--polaris-spawn` after startup JSON flush so Node.js `spawnSync` observes immediate EOF instead of `ETIMEDOUT`
- Fixed critical `polaris pull --scripts-only` and `polaris bootstrap` 0-files-written bug on `--workspace` (`multiProject`, `teamCreate`) Windows daemons:
  - Made `POST /write` synchronous (`Processor::write_sync`) and allowed explicit `/pull` sessions and `-y` / `auto_accept` daemons to bypass `changes_threshold` (5) in headless daemon mode instead of silently dropping all Studio changes while returning HTTP 200
  - Added post-write verification plus `filesWritten` and `writtenPaths` reporting to `POST /pull`, `polaris pull`, `polaris_pull`, and `polaris bootstrap`: never returns `ok: true, additions: N` when `0` files were written on disk (`PULL_ZERO_FILES_WRITTEN` / `PULL_WRITE_REJECTED` / `BOOTSTRAP_ZERO_FILES_WRITTEN`)
  - Preserved empty nested `$path` mount folders (e.g. `ReplicatedStorage.Modules`, `ServerScriptService.Server`) in `Core::snapshot()` under `scripts_only` mode, allowed `$className` + `$path` on directory nodes, omitted redundant `$className` in `bootstrap` project generation, and wrote script additions under parent services without `$path` as real `.luau` files bound via `$path` instead of inlining source in `default.project.json`
  - Fixed `Router` hot-reload (`POST /routes/register`, `/routes/reload`, `/routes/rescan`) to inherit `--scripts-only` and `-y` from the `--workspace` daemon as well as per-project `polaris.toml` (`scripts_only = true`), and stripped Windows `\\?\` verbatim path prefixes across `Project::load`, `Router`, and `/status`
  - Fixed `polaris diff --scripts-only` when local disk is empty: updated Studio plugin `Processor:diff` / `__handleDiffRequest` (`isScriptRelated`, `clientPriority = onlyCode`, expanding script folders) and added a server-side read-only script inventory fallback for older Studio plugins so Studio-only scripts are reported in `removals` instead of empty lists
- Fixed critical Studio plugin crash `Core.Processor.Write:370: attempt to call a nil value` (and `:410`) during live file updates/removals by removing orphaned `setWaypoint` calls left over after `recording.run` refactor in `plugin/src/Core/Processor/Write.luau`
- Hardened multi-Studio Playtest bridge routing (`polaris smoke-play` / `polaris ship`): added `POST /playtest/expect` + `Router::resolve_playtest_bridge` so Playtest bridges reporting `placeId=0` or generic `Game` route to the exact target project instead of alphabetically first, fixed `init.server.luau` `resolvePlaytestClient` stopping early on mismatched `preferredPort`, fixed Windows `studio::is_running` `EnumWindows` callback, and added focused-window / cross-route diagnostics on boot timeout
- Fixed `polaris exec` returning Windows `Acceso denegado (os error 5)` when passed a project directory (`polaris exec games/DeepCast --mode edit "<code>"`): never calls `fs::read_to_string` on directories, supports positional `<PROJECT>` before `<code>` or `--file`, and emits clear directory errors
- Added `EXEC_BUSY` detection (both in daemon `Core` and `plugin/src/Executor.luau`) and enriched `EXEC_TIMEOUT` diagnostics to detect Playtest pauses, Studio disconnects, and synchronous main-thread blockers (`Terrain:ReadVoxels`/`WriteVoxels`/`Fill*`, `CreateMeshPartAsync`/`LoadAsset`, `GetDescendants`)
- Eliminated remaining `--lint-traps` false positives: `trap-motor6d-no-animconstraint` now ignores cleanup-only `IsA("Motor6D")` destruction (`:Destroy()` / `:Remove()` / `.Parent = nil`) and `ViewportFrame` preview scripts, and `trap-billboardgui-on-npc` ignores floating VFX popups in VFX/effect controllers
- Studio plugin `App:probePorts()`, `init.server.luau` Playtest bridge, and `Client.new`: stopped rewriting `localhost` to `127.0.0.1` (and normalized `127.0.0.1`/`::1` -> `localhost`) because Roblox Studio `0.751+` rejects raw loopback IPs with `Request to private/reserved IP addresses is not allowed` while permitting `localhost`
- Studio plugin `App:probePorts()` (`plugin/src/App/init.luau`): now prints a deduplicated `warn("[Polaris] probe error:", ...)` on non-timeout, non-connection-refused HTTP errors (such as `HttpRequestsDenied`) instead of swallowing them silently
- `polaris mcp`: resolves relative paths consistently across every MCP tool (`project`, `target`, `file`, `files`, `baseline`, `sourcemap`, `output`, `dir`, `source`) against the active project, MCP workspace root, `POLARIS_WORKSPACE`, CWD, and live daemon workspaces (including anchoring non-existent output paths)
- `--workspace` multi-Studio visibility and auto-routing: `/status`, `polaris status`, `polaris list`, and MCP now expose `workspaceClients[]` listing every connected Studio window across all mounted routes; project-targeted commands (`polaris status/push/ship games/<Game>`) now normalize Windows paths case-insensitively and auto-resolve to the live `--workspace` daemon without requiring `-P 8000`
- Replaced remaining legacy Argon warning strings (`restart Argon` -> `restart Polaris`) and filtered stale pre-push timestamps + Studio `AssistantCommand` / plugin noise out of `polaris push --json` `recentErrors`

- Hard anti-cross-push lock (`E_UNBOUND_PLACE`): removed the dangerous `--workspace` fallback to unbound projects in `Router::resolve_with_name`, and enforced `check_strict_place_binding` across `/subscribe`, `/snapshot`, `/push`, `/sync-file`, `/sync-files`, `/push-instance`, and the live VFS auto-sync `Processor` so a published Studio place can never be overwritten by an unbound project until `polaris bind` is run
- Multi-Studio `smoke-play` / `ship` window targeting (`PLAY_START_FAILED [5] Acceso denegado`): fixed Win32 `EnumWindows` returning stale `GetLastError() == 5` on early stop, fixed Unicode/emoji Studio window title matching (`☕ ¡Atracción de café! - Roblox Studio`), added multi-candidate matching (`edit` client name, `activeProject`, `projectName`), and added Alt foreground unlock + strict `GetForegroundWindow()` verification before sending F5/Shift+F5 when multiple Studio windows are open

- `polaris exec --timeout <sec>` (and MCP `polaris_exec(timeout=...)`): raised max timeout from 120s to 300s end-to-end (CLI, daemon, MCP, Studio plugin `Executor.luau`), added a 2.5s server RPC grace buffer so Studio's watchdog cleanly returns partial logs on `EXEC_TIMEOUT`, and added `--timeout <sec>` hints in timeout error messages
- `polaris snapshot create`: now returns explicit `skipReasons` and `skippedDetails` (and persists `skipReasons` in `manifest.json` + CLI warnings) explaining why any optional path was skipped (missing segment + sibling list, or `Archivable = false`), adds chunked 700 KB blob upload (`X-Polaris-Chunk-Index`/`X-Polaris-Chunk-Total`) in `/snapshot-blob/{id}` to avoid Roblox `HttpService` body limits on large `MeshPart`+`SurfaceAppearance` trees, and diagnoses failing children on `SerializeInstancesAsync` errors
- `polaris status` and `polaris list` (CLI + daemon `/status` + MCP `polaris_status`/`polaris_list`) in `--workspace` mode: now report `activeProject` / `activeProjectPath` resolved from the connected Studio `placeId`/`gameId` (e.g. `DeepCast`) instead of labeling the session with the first alphabetical project in `sessions.toml`, and show `workspace (N projects)` when idle
- `--lint-traps` false positives + suppression comments: restricted `trap-billboardgui-on-npc` to `BillboardGui` instances actually attached (`Adornee`/`Parent`) to NPC/Humanoid hierarchies instead of file-wide `HumanoidRootPart` taint, restricted `trap-motor6d-no-animconstraint` to rig `Motor6D` queries/anatomical joints (allowing external prop/tool `Motor6D` joints such as `RodGripJoint`), and added `-- polaris-ignore <rule>`, `-- polaris-ignore-next-line <rule>`, and `-- polaris-ignore-file <rule>` suppression directives

## [0.1.8] - 2026-12-14

### Added

- `polaris_push_instance` MCP tool, `polaris push-instance <file> --parent <path> [--replace]` CLI command, `POST /push-instance` endpoint, and `PushInstanceRequest` Studio plugin handler: injects a single `.rbxmx`/`.rbxm` model or UI subtree into any Studio parent with 2-pass `Ref` wiring, `InsertService:CreateMeshPartAsync` support, and atomic `Ctrl+Z` undo without touching the rest of the scene or leaving `--scripts-only` mode
- `polaris_smoke_play` MCP tool and `polaris smoke-play` CLI command: atomic 1-call Smoke Playtest that starts Play for N seconds, captures separate Server and Client errors/warnings with stacktraces, verifies `LocalPlayer` spawned and did not fall into the void (`Y < -50`), stops Play automatically, and returns `{ ok, serverErrors, clientErrors, warnings, playerPos }`
- `polaris_tree --bounds` (`bounds: true`) and `polaris tree [path] --bounds` CLI command: returns native JSON with per-node `pos`/`size` (`BasePart`, `Model:GetBoundingBox`, `Attachment`) plus `spawnLocations`, `proximityPrompts`, and `lighting` summary in one RPC call
- `polaris check --typecheck` (and `polaris_check(typecheck=true)`): optional `luau-analyze` / `luau-lsp analyze` integration with automatic `sourcemap.json` and `globalTypes.d.luau` discovery to catch require/field/method typos before Play
- `polaris audit-assets --resolve-images` (and `polaris_audit_assets(resolveImages=true)`) plus `Sound.TimeLength > 0.05` verification in `--studio` mode to batch-resolve `DecalId -> ImageId` and detect mute/403/unplayable audio assets
- Remote Roblox Studio plugin port switching for AI agents and CLI:
  - New MCP tool `polaris_set_port` and CLI command `polaris switch-port <port>` (aliases `set-port`, `plugin-port`) to remotely change the Studio plugin's host/port without manual UI edits
  - New `POST /switch-server` endpoint and `Message::SwitchServer` protocol message so connected Studio plugins switch ports immediately (<50ms) and persist the new port in Studio Config
  - Shared target directive (`~/.polaris/plugin-target.json`) advertised on `GET /details` plus a transient `:8000` redirect beacon so even disconnected/scanning plugins or non-`8000..8010` ports switch automatically
  - `polaris_switch_project` and `polaris serve` now steer the Roblox Studio plugin to the target port automatically (opt-out via `switchPlugin: false` / `--no-switch-plugin`), preserving multi-window `placeIds`/`gameId` isolation
- Safe concurrent multi-instance Roblox Studio support:
  - Single-editor lock per project in `/subscribe` (`409 Conflict` if a second Studio window tries to attach as `edit` to an occupied project; Playtest `server`/`client` bridges remain allowed)
  - Occupancy reporting (`occupied`, `connectedClient`) in `/details`, plugin auto-connect skips occupied/mismatched servers, and `ServerSelector` marks busy ports with `[in use]`
  - Per-file Studio config isolation (`PolarisConfigLocal_<name>`) for local `.rbxl` files (`PlaceId == 0`) so multiple unsaved/local places never overwrite each other's saved port
  - Multi-target `~/.polaris/plugin-target.json` store with strict per-window filtering (`placeId`, `gameId`, `placeName`, `fromPort`, `force`) so starting or steering one Studio window never hijacks another connected Studio window
  - `polaris_switch_project` defaults to `stopPrevious: false` and auto-picks a free port if another Studio is connected on the requested port; `polaris_list` now includes live `studioConnected`, `clients`, `placeId`, and `projectName`
  - `polaris save` targets the exact matching Studio window title for `Ctrl+S`/`Cmd+S` fallback and refuses blind shortcuts when multiple Studio windows are open ambiguously

### Fixed

- Studio plugin WinInet queue starvation on Windows: scanning 11 ports (`8000..8010`) in parallel every 2s with a 1s timeout piled up closed-port `RequestAsync` calls inside WinInet (each closed `localhost` port stalls ~4s across `::1` + `127.0.0.1`), causing live servers and the `:8000` redirect beacon to time out after 1s (`beaconServed: true`, `Servers (8000-8010): none`). Replaced with a 1-2 request fast-path (`self.port` + `8000`) over `127.0.0.1`, bounded concurrency (max 3), 3s probe timeout with 5s timeout cooldown, dual-stack `127.0.0.1`+`::1` bind for `localhost`, and startup/connection console logs (`[Polaris] Ready ...`)

## [0.1.7] - 2026-12-01

### Added

- Studio plugin port auto-scanner (`8000..8010`) with active project dropdown
  (e.g. `SharkMarket :8003`, `Overgrown :8002`), one-click `Switch` button, and
  automatic `PlaceId`/`GameId` port matching so workspaces using custom ports
  in `polaris.toml` never hang on `localhost:8000`
- Real Studio Luau VM compilation validation (`CompileCheckRequest` using
  `loadstring`) inside `polaris_push(validate=true)` before ACK, catching
  compiler limits such as `Out of local registers: exceeded limit 200` and
  returning structured `compileErrors: [{ file, line, msg }]`
- Live SHA-256 verification (`VerifySyncRequest` + pure-Luau `Sha256.luau`)
  inside `polaris_push` comparing disk script hashes against live Studio
  `script.Source`, returning `inSync`, `checkedScripts`, and `mismatched` and
  auto-reconciling drifted scripts even when the file-watcher already ran
- Dedicated `serve` PID tracking (`~/.polaris/polaris-serve.pid`), safe
  `polaris serve stop [--port <P>|--all]` command that never terminates
  `polaris mcp`, and MCP tool `polaris_switch_project` to start, switch, or
  multiplex projects without manual terminals
- Playtest deferred write queue: disk edits made during Playtest are queued on
  the daemon (`pendingPlaytestChanges`) and flushed automatically to Studio on
  return to Edit, paired with persistent `Auto-connect` (2s silent retry) and
  Playtest bridge port auto-discovery
- Compact dockable Studio `DockWidget` (docked right by default, never a
  blocking centered viewport popup) with status badge, project/port selector,
  persistent `Auto-connect` toggle, `Force Push` button, and recent sync log
- Explicit `mode = "edit" | "server" | "client"` guards on `polaris_exec` and
  `polaris_push`, blocking architecture/edit mutations during Playtest with
  structured `errorCode: "IN_PLAY_MODE"` (and `"NOT_IN_PLAY_MODE"` for Playtest
  exec in Edit mode)

## [0.1.6] - 2026-11-27

### Fixed

- Studio plugin no longer freezes indefinitely on the `...` Connecting screen
  when `polaris serve` is down: handshake requests (`details`/`subscribe`) now
  use a short 2.5s-4s timeout, display the target `host:port`, and drop back to
  passive waiting (`Waiting for polaris serve on <host>:<port>...`) with silent
  background auto-connect every 3s
- `polaris serve -A` on Windows now truly survives parent shell / AI agent
  subshell exit by trying `CREATE_BREAKAWAY_FROM_JOB` and falling back to WMI
  `Win32_Process.Create` (hidden window, outside the caller's Job Object), and
  now works with `--multi` too
- Dead/zombie `stopped` sessions are automatically purged from `sessions.toml`
  whenever `polaris list`, `status`, or session lookup runs
- `polaris status --json` and `/status` now report `mode: "Unknown"` whenever
  `studioConnected: false` instead of stale `"Edit"`
- `polaris serve -y` now auto-accepts Studio consent prompts on the server so
  unattended runs never stall waiting on `polaris consent --accept`

## [0.1.5] - 2026-11-26

### Added

- Built-in MCP server (`polaris mcp`) over stdio JSON-RPC 2.0 exposing atomic
  tools (`polaris_status`, `polaris_push`, `polaris_pull`, `polaris_pull_instance`,
  `polaris_save`, `polaris_diff`, `polaris_sync_file`, `polaris_exec`,
  `polaris_check`, `polaris_audit_assets`, `polaris_consent`, `polaris_list`)
  for AI agents
- `polaris pull-instance <instance_path> -o <output.rbxmx|.rbxm>` to extract a
  specific Studio subtree (e.g. `game.StarterGui.HUD`) straight to disk
- `polaris save [--notes "..."]` to commit Team Create script drafts via
  `DraftsService` and trigger native Studio save
- One-shot sync commands: `polaris push --studio`, `polaris pull --studio`, and
  `polaris diff --studio` with Studio acknowledgement and `--scripts-only` /
  `--dry-run` support
- Atomic single-file sync (`polaris sync-file <file>`) with SHA-256 checksum
  verification (`--expected-hash`), 3-way drift conflict detection
  (`--direction push|pull|auto`), and temp-file atomic writes
- `polaris status --json` to verify daemon health, real Studio connection,
  `placeId`/`gameId` match against `default.project.json`, Team Create state,
  pending consent prompts, and Luau syntax errors
- Structured `polaris exec` returning `{ ok, result, logs, error, traceback, mode, durationMs }`
  with `--mode edit|server|client` routed to Edit DM or Playtest Server/Client bridges
- Offline Luau syntax pre-validator (`polaris check` and automatic push guard in
  `serve`, `push`, `sync-file`, and `exec`) to prevent broken scripts from being
  pushed to Studio
- `polaris audit-assets` to scan `SoundId`, `MeshId`, `ColorMap`, `NormalMap`,
  `MetalnessMap`, `RoughnessMap`, `TextureId`, `Image`, `AnimationId`, and script
  asset URIs, with optional `--studio` live permission/preload verification
- Multi-project single-daemon routing (`polaris serve --multi <projects...>`,
  `/routes` registry, and `--port 0` dynamic port selection) routing Studio
  clients automatically by `placeId`/`gameId`
- `--scripts-only` mode on `serve`, `push`, `pull`, `diff` and safe default
  `$ignoreUnknownInstances = true` (`keep_unknowns = true`) across `Meta`,
  project nodes, and `game`/`place` templates so UI, PBR models and audio in
  Studio are never wiped
- Studio plugin `AutoConnectBound` (on by default) to auto-connect without a
  blocking modal when the served project matches the open `PlaceId`/`GameId` or
  runs in safe `--scripts-only` mode, faster Playtest reconnect backoff +
  extended server-side Playtest queue timeout, Team Create support
  (`LocalScript` `ScriptEditorService:UpdateSourceAsync` + `DraftsService`
  auto-commit + `TextDocumentDidChange` draft watching), and strict
  `scriptsOnly` property/removal protection inside `Processor:diff`
- `polaris push --json` now includes `placeId`, `universeId`, `projectName`,
  and `scriptsOnly` alongside `studioConnected` and `acknowledged`
- `polaris workspace expand` sets `$keepUnknowns = true` on newly mapped
  services automatically
- The server refuses to serve a project bound to another place: the plugin
  sends its `placeId` and `gameId` when it subscribes, and a mismatch gets a
  `409` with the reason instead of a session. A prompt accepted by inertia, or
  a plugin that reconnects to an old session, can no longer apply the wrong
  project
- `polaris list` reports the `placeId` each session is attached to (`/status`),
  so two projects served at the same time can be told apart
- `polaris consent` reports the confirmation the Studio plugin is waiting on,
  and answers it with `--accept` or `--reject`. That is the same as pressing
  Continue or Cancel, but without a click, so an agent can clear a prompt
- `polaris list` shows the pending confirmation in a `Pending` column, and
  `/status` reports it, so an empty `clients` list is no longer ambiguous: the
  session is either unattended or waiting for an answer
- `polaris info` reports `gameId` and `placeIds` (a `Bound to:` line, and both
  keys in `--json`), so a tool can check what a project is tied to before
  connecting Studio to it

### Changed

- The Studio plugin no longer connects when it loads: `AutoConnect` defaults to
  `false`. A session has to be connected on purpose, from the panel
- A project that declares neither `placeIds` nor `gameId` is accepted by any
  place, so the plugin now asks for confirmation before applying its tree. The
  guard runs even when `AutoConnect` is turned back on or prompts are off
- Deleting instances in Studio is confirmed before anything is written back.
  The guard only covered the other direction, and `RemovalsThreshold` counts
  instances, not files, so removing one folder in the Explorer could take every
  file under it without warning

### Fixed

- `move_to_bin` defaults to `true`: files removed by a sync back go to the
  system bin instead of being erased
- The plugin preloaded its own documentation as an image.
  `App/Loader.luau` walked every string in `App/Assets.json`, including the
  `_note` entry that describes the file, so every load logged
  `Asset (Image) ... load failed: Invalid image or texture` in Studio. Only the
  values of an asset group are preloaded now
- `polaris exec` announced `Code executed successfully!` for any HTTP response,
  a `500` from the server included, and for snippets that failed inside Studio.
  It now says the code was sent, where its output appears, and reports the
  status and body when the request itself fails

## [0.1.4] - 2026-10-29

### Fixed

- Closing or reloading Studio left its subscription behind, so `clients`
  counted connections that no longer existed and a session reported `2` after a
  single reload. A client that stops polling for fifteen seconds is dropped

## [0.1.3] - 2026-10-29

### Added

- `polaris list` reports which editors are attached to each session: a
  `clients` array in `--json` and a `Clients` column in the table. A healthy
  server with nobody listening no longer looks like a working connection, which
  is what made a dead Studio session so hard to spot

### Fixed

- The Studio plugin reconnects after the session drops. The retry waited five
  seconds and then compared timestamps that had just been written, so the
  condition could be false forever and the plugin stayed disconnected while
  `polaris serve` kept running

## [0.1.2] - 2026-10-29

The first release that ships the plugin built with the CLI instead of Rojo, so
the Studio half actually loads, and the first with the interface, the sync state
reporting and the deletion guard described below.

### Added

- A VS Code extension (`vscode/`, packaged as `dist/polaris-0.2.0.vsix`): status
  bar entry with the ports of the running sessions, a menu for start, stop,
  build, new project and plugin install, and the same commands in the palette.
  It is a thin wrapper over `polaris list --json`
- A one file Windows installer (`dist/PolarisSetup.exe`) that installs the CLI,
  adds it to the user `PATH` and copies `Polaris.rbxm` into the Studio plugins
  folder in one step, per user and without an administrator prompt. It takes
  `-Version`, `-NoPlugin`, `-Force` and `-Uninstall`, and keeps an existing
  local plugin build unless it is told to replace it
- The plugin draws its own icons at runtime (`App/Components/Glyph`), so the
  interface no longer loads the inherited Argon bitmaps, and carries the Polaris
  palette, wordmark and toolbar icon
- Deletions above `RemovalsThreshold` (25 by default) always ask for
  confirmation, even when prompts are set to `Never`
- Two-way editing of instances, not just scripts: `OnlyCodeMode`,
  `SyncbackProperties` and `KeepUnknowns` now default to values that let a GUI
  built in Studio land on the disk and a `.model.json` built on the disk land in
  Studio

### Changed

- The connection card reports the state Core actually reached (`Syncing`,
  `Synced`, `Error` with the failing message) instead of assuming `Synced`
- The reflection database is built on first use and property descriptors are
  cached per class and property, instead of on every read and write
- The release profile enables thin LTO, a single codegen unit and symbol
  stripping

### Fixed

- The Studio plugin loads again. `plugin/src/Lib/Dom/database.msgpack` is
  MessagePack, and Rojo skips it without failing, so the published plugin died
  on load (`database is not a valid member of ModuleScript "Polaris.Lib.Dom"`)
  and never created its toolbar. The plugin is now built with `polaris build`,
  which turns the database into a ModuleScript, and CI builds it on every push
  so a broken plugin fails the pipeline instead of shipping
- `Border` used `[Children]` without importing `Fusion.Children`, which made
  every widget build fail with `table index is nil` and left the panel black
- Editing a property of an instance that comes from a model file
  (`.model.json`, `.rbxm`, `.rbxmx`) killed the server with `Attempted to
  update instance with no source`. Model files stay read only, but the change
  is now skipped with a warning instead of taking the session down. Instances
  written in the directory format (`<Name>/init.meta.json`) are still fully
  editable from Studio

## [0.1.1] - 2026-10-29

### Added

- `polaris plugin install` without arguments downloads `Polaris.rbxm` from the
  latest release instead of requiring a local build
- `--output` on `polaris plugin` to install somewhere other than the Studio
  plugins folder
- The release pipeline now builds the plugin with Rojo and Wally and publishes
  it next to the CLI binaries

## [0.1.0] - 2026-10-29

First public release of Polaris, the Roblox sync tool.

### Changed

- Rebranded the project as Polaris: `polaris` binary, `.polaris` data directory,
  `polaris.toml` workspace config and `Polaris.rbxm` plugin. Existing `argon.toml`
  files and the legacy `.argon` directory are still read/migrated
- The default project template is now `game`, which maps every Roblox service
- Installation is verified after the CLI is parsed, so `--help` and `--version`
  no longer touch the file system or the network

### Added

- `polaris serve --secure`: session token required by every client that can
  read or modify the project. The token is printed on startup, stored in
  `~/.polaris/token` and read automatically by `exec`, `list` and `stop`
- `Session Token` setting in the Studio plugin, sent as a bearer token
- `healthy` field in `polaris list --json`: sessions are probed over HTTP
  instead of trusting the process id, and hung ones show as `unresponsive`
- `plugin/` — Polaris Studio plugin, forked from the Argon plugin and rebranded
  (tree name, toolbar, widget, settings keys, undo waypoints and
  `PolarisEmpty` marker)
- `polaris plugin install|uninstall` to copy a built plugin into the Studio
  plugins folder
- `skills/polaris/SKILL.md` and `AGENTS.md` so AI agents can drive the CLI
  without an MCP server
- `polaris workspace expand` command to map every missing service of an existing
  project without touching folders that are already mapped
- `polaris list` and `polaris info` commands, with the project, address, port,
  PID and mapped services of every session
- Global `--json` flag (and `POLARIS_JSON=1`) so tools and AI agents get machine
  readable output on stdout while logs stay on stderr
- `game` template with every service Roblox creates for a new place:
  `Workspace`, `Players`, `Lighting`, `MaterialService`, `ReplicatedFirst`,
  `ReplicatedStorage`, `ServerScriptService`, `ServerStorage`, `StarterGui`,
  `StarterPack`, `StarterPlayer`, `Teams`, `SoundService`, `TextChatService`,
  `LocalizationService` and `TestService`
- Sessions now remember which project they serve, so multiple projects can run
  side by side on different ports
- Unit test asserting that every mapped service exists in the Roblox
  reflection database

### Changed

- Long poll timeout is now 20 seconds, below Roblox's 30 second
  `RequestAsync` limit, so the plugin never has to abort the request
- Plugin reconnects automatically by default (`AutoReconnect`)
- Each client has a bounded queue; a client that stops reading is disconnected
  instead of growing memory without bound
- Project templates are bundled into the binary instead of being copied to the
  data directory, so they can never go stale after an update


### Removed

- Anonymous usage statistics upload
- Automatic CLI/plugin updates from the upstream `argon-rbx` repositories
- `update` and `plugin` commands, which depended on those repositories
- Vendored `self_update` crate

### Fixed

- Syncback no longer blocks the sync loop waiting for confirmation when there
  is no terminal: the batch is rejected with a warning instead
- The plugin read loop no longer retries recursively, so long sessions keep a
  flat stack
- Wally package nodes are now removed from generated project files by editing
  the JSON document instead of stripping lines of text

## [2.0.29] - 2026-05-18

### Added

- Alphabetical sorting of object properties in all JSON files ([#268](https://github.com/argon-rbx/argon/issues/268))

### Fixed

- Crashes caused by the `Cannot destroy the root instance of a WeakDom` error ([#257](https://github.com/argon-rbx/argon/issues/257))
- Crashes caused by the `Attempted to remove instance with no source` error ([#280](https://github.com/argon-rbx/argon/issues/280))

## [2.0.28] - 2026-03-04

### Added

- Support for Linux on ARM CPUs
- Native binary for Windows on ARM CPUs

### Fixed

- Code execution for paths pointing to a script in the working directory

## [2.0.27] - 2025-12-10

### Fixed

- Files deleted by commands like `git checkout` not being detected by Argon
- Formatting of `f32` values being inconsistent between syncback events ([#230](https://github.com/argon-rbx/argon/issues/230))

## [2.0.26] - 2025-08-25

### Fixed

- Ambiguous deserialization of `OptionalCFrame` property now works properly

## [2.0.25] - 2025-07-17

### Added

- Numbers in all JSON files are now formatted with up to 4 decimal places
- Support for top-level arrays in JSON and YAML files

### Fixed

- CLI can now be updated on Windows on ARM CPUs
- Argon can now run on older Linux versions (with `glibc 2.35+`)
- Updating instance meta now triggers client sync

### Changed

- Scripts are now written to the filesystem even if they are empty (syncback)
- Sourcemap regeneration is now only triggered by relevant changes
- Project details are now only synced when relevant project properties change
- `argon config -l` now displays only modified settings in `Current` column

## [2.0.24] - 2025-04-28

### Added

- Support for `Enum` attributes and `Content` properties
- Improved performance of `.rbxm` parsing
- `max_unsynced_changes` setting can now be set to much higher values
- Automatic Wally detection now supports `ServerPackages` and `DevPackages`
- Argon legacy namespace migration warning (`.src` to `init`) for every path that contains `.src` in its name

### Fixed

- `BasePart.Color` property is now properly converted between `Color3` and `Color3uint8` types
- Mismatched line endings no longer cause script diffs (all files are now normalized to `LF`)
- `--license` argument is now independent from the `--docs` argument in `argon init` command
- Empty StringValues (`.txt` files) are no longer ignored when syncing back
- Syncback now respects original file extensions so it no longer changes `.lua` to `.luau` when writing
- Package projects (that contain only root `$path`) are now properly synced back

### Changed

- Updated `rbx-dom` library to the latest major version
- Removed `line_ending` setting in favor of new `ignore_line_endings` setting
- All project templates now include improved `.gitignore`, `wally.toml` and `project.json` files
- Empty projects are no longer included in the tree (in result root project cannot be empty!)
- Argon legacy namespace for child file definitions (`.src`) is no longer supported by following middleware: `StringValue`, `RichStringValue`, `LocalizationTable`, `JsonModule`, `TomlModule`, `YamlModule`, `MsgpackModule`, `JsonModel`, `RbxmModel`, `RbxmxModel`

## [2.0.23] - 2025-02-05

### Fixed

- Legacy `.src` and `.data` files are working again when `rojo_mode` setting is enabled

## [2.0.22] - 2025-01-26

### Added

- Support for `.md` (Markdown) files that get transformed into `StringValue` containing rich text
- Separate `keep_duplicates` setting which was previously controlled by `rename_instances` setting

### Fixed

- Fix meta changes not being updated in the tree (sourcemap regeneration issue for new `.src` and `init` files)
- Argon no longer crashes when removing files that are described by multiple sync rules

### Changed

- `rojo_mode` setting is now `true` by default (will be removed in the future along with Argon legacy namespace)

## [2.0.21] - 2024-11-22

### Added

- `--force` parameter for `update` command that forces update even if there is no newer version

### Fixed

- Replaced old `argon run` with `argon serve` command in `place` template README
- Latest instance name is now saved in the tree when it was automatically renamed due to the forbidden characters

### Changed

- `name` field in project file is now optional (defaults to `default`)

## [2.0.20] - 2024-10-24

### Added

- Warning about unsynced changes when running `serve` and no client is connected (`max_unsynced_changes` setting)
- `changes_threshold` setting to control how many changes are allowed before prompting user for confirmation

### Fixed

- Sourcemap now regenerates when writing client changes

### Changed

- Removed `--disable` script flag - create data file with `Disabled` property set to `true` instead
- Syncback `ignoreGlobs` now match directories with `/**` suffix (not only its contents)

## [2.0.19] - 2024-09-19

### Added

- Support for automatic instance hydration with client tree
- New `empty` template that describes empty `DataModel` and contains only necessary files to get started
- New `selene` setting that allows to setup selene for codebase linting when initializing a new project

### Fixed

- Syncback instance name filter now works for more complex cases (e.g. `CON../`)

## [2.0.18] - 2024-09-08

### Added

- Automatic renaming instances with corrupted names (`rename_instances` setting)
- Support for instances with the same names (`rename_instances` setting)
- Support for syncing back `RunContext` property with `legacyScripts` disabled
- Pretty-printed project serialization when syncing back from client
- `line_ending` setting to control line endings when writing files

### Fixed

- `build` and `sourcemap` commands now properly read `--output` option with combination of `--async`
- Same level `.data.json` files for non-`Folder` instances can now parse properties correctly
- If project has `legacyScripts` disabled, scripts are now properly written when syncing back from client
- If the project path does not exist warn the user instead of failing

### Changed

- `include_docs` setting is now disabled by default

## [2.0.17] - 2024-08-21

### Fixed

- Child projects no longer cause root project to ignore file changes
- Attributes no longer serialize ambiguously for complex types

## [2.0.16] - 2024-08-18

### Added

- Support for workspace-defined Argon config (`argon.toml`)
- Default templates can now be updated when available (`update_templates` setting)
- Improved property parsing error details - filesystem and JSON path

### Changed

- `update` command now uses `cli`, `plugin`, `templates` or `all` argument instead of respective option

### Fixed

- Automatic updates are no longer cause output mess when running `update` command
- Plugin no longer updates when running `argon update` for the first time

## [2.0.15] - 2024-08-13

### Added

- `smart_paths` setting that makes specifying paths faster and easier
- Optional paths that can be specified in projects and are not required to exist

### Changed

- `RunContext` can no longer be specified inside script's source using comments
- Argon now returns proper exit code when it fails

### Fixed

- Wally package detection no longer requires `use_wally` setting when `detect_project` is enabled

## [2.0.14] - 2024-08-09

### Added

- Integration for `wally install` command when `use_wally` or `detect_project` setting is enabled
- Improved logging for client-server communication
- All properties can be now specified implicitly

### Fixed

- Moved `Packages` from ServerScriptService to ReplicatedStorage in `place` template

## [2.0.13] - 2024-07-19

### Added

- Support for `YAML` format that transforms to `ModuleScript` (both `.yaml` and `.yml` files extensions are allowed)
- Option to re-init existing project with missing template files

### Fixed

- Generated `wally.toml` package name no longer includes uppercase letters even if project or user name does

## [2.0.12] - 2024-07-11

### Fixed

- `Failed to clear temporary mesh models` error no longer appears after Roblox Studio update

## [2.0.11] - 2024-07-11

### Added

- Experimental support for syncing MeshPart's MeshId
- Argon now provides the link to [argon.wiki/changelog](https://argon.wiki/changelog) when a new update gets installed
- All project templates now include `Packages` folder in `use_wally` setting is enabled ([#71](https://github.com/argon-rbx/argon/issues/71))

### Changed

- Empty files like `.json`, `.csv` or `.msgpack` no longe cause errors

## [2.0.10] - 2024-07-05

### Added

- `--async` parameter is now user-exposed for `serve`, `build` and `sourcemap` commands ([#66](https://github.com/argon-rbx/argon/issues/66))
- `--default` parameter for `config` command that restores all settings to default values

### Fixed

- Newline character not being added to the Lua file header in some cases ([#62](https://github.com/argon-rbx/argon/pull/62))
- `serve` command now works as expected when running with `run_async` setting enabled

## [2.0.9] - 2024-06-25

### Added

- `package_manager` setting that allows to change package manager used when running commands with roblox-ts ([#58](https://github.com/argon-rbx/argon/issues/58))

### Fixed

- `argon init` now works properly with `PATH` argument and `roblox-ts`, `--yes` options ([#51](https://github.com/argon-rbx/argon/issues/51))

## [2.0.8] - 2024-06-16

### Added

- `lua_extension` global setting to control file extension when writing scripts

### Changed

- `filePaths` in sourcemap are now relative instead of absolute

### Fixed

- Sourcemap now includes project files in `filePaths`
- Script `Enabled` and `RunContext` flags no longer comment first line ([#28](https://github.com/argon-rbx/argon/issues/28))
- `rojo_mode` setting is now respected in two-way sync ([#47](https://github.com/argon-rbx/argon/issues/47))

## [2.0.7] - 2024-05-12

### Changed

- Arrays in `.data.json` and `*.project.json` files are now single-line by default

## [2.0.6] - 2024-05-08

### Changed

- `exec` command now looks for the first session with address instead of failing
- Floats are now saved in pretty-print format when two-way syncing properties

## [2.0.5] - 2024-05-06

### Fixed

- Instances with whitespace characters are now now synced back properly
- Instances with corrupted names now log the proper error message

## [2.0.4] - 2024-05-05

### Added

- File name verification to avoid creating corrupted instances (blocks some characters and names)

### Fixed

- `debug` command no longer errors even when succeeding on Windows
- `exec` command now actually focuses Roblox Studio when enabled on Windows

## [2.0.3] - 2024-05-04

### Added

- Support for values in boolean flags for `init` command, example: `--git=false`
- New setting `with_sourcemap` - always run commands with sourcemap generation
- New setting `build_xml` - build using XML format by default

### Changed

- You can now specify to update CLI or plugin only in `update` command
- Properties are now serialized alphabetically ([#25](https://github.com/argon-rbx/argon/pull/25))
- Renamed `auto_detect` setting to `detect_project`

## [2.0.2] - 2024-05-03

### Added

- Support for MessagePack (`.msgpack`) - binary format, great for storing big amount of data

### Changed

- Argon now uses the `.luau` extension by default when syncing back from Roblox Studio
- When running `argon plugin install` with no internet connection the bundled binary will be used

## [2.0.1] - 2024-05-02

### Fixed

- `ArgonEmpty` property is no longer serialized on child instances
- `math.huge` is no longer saved as JSON `null` (temporarily it's just a big number)

### Changed

- Increased client write request payload size limit from `256 KiB` to `512 MiB`!
- Error tracing when Argon fails to snapshot nested file or directory
- Significantly decreased initial file system snapshotting time (caused by Notify)

## [2.0.0] - 2024-05-01

### Added

- Full two-way sync
- Support for `legacyScripts` and `keepUnknowns` fields
- Ability to re-release the same version when needed
- Virtual file system for testing
- `plugin` command now fallbacks to bundled binary if user has no internet connection
- `update` command that updates both CLI and plugin regardless of global configuration
- Community stats tracking
- Helper scripts

### Changed

- Instance source tracking and meta management
- Standard file system with additional methods
- Argon network protocol now uses MessagePack instead of JSON
- Sessions that crashed now get removed from `sessions.toml` file

### Fixed

- `.src` and `init` files in sourcemap generation
- `Open In Editor` now opens folders only if instance has no other sources
- Plugin now installs and updates correctly on Windows

## [2.0.0-pre5] - 2024-03-22

### Changed

- `plugin` command now creates directory if the provided one does not exist
- Argon plugin gets installed automatically at the first Argon launch
- Config is now only read once

## [2.0.0-pre4] - 2024-03-21

### Added

- `plugin` command that installs Argon plugin locally
- Argon CLI and plugin updater
- More customization with global config

### Changed

- `run` command is now `serve`
- Changed default project name from `.argon.project.json` to `default.project.json`

### Fixed

- Sync rules no longer ignore specified project path ([#23](https://github.com/argon-rbx/argon/issues/23))

## [2.0.0-pre3] - 2024-03-19

### Changed

- `run_async` option is now disabled by default

### Changed

- Free port searching speed
- Command descriptions

### Fixed

- Path canonicalization on Windows
- Session management on Windows
- Crash reporting on Windows
- Release workflow

## [2.0.0-pre2] - 2024-03-18

### Fixed

- Argon installer not working properly with GitHub Actions

## [2.0.0-pre1] - 2024-03-18

### Added

- Brand new Argon CLI, written in Rust

[unreleased]: https://github.com/argon-rbx/argon/compare/2.0.29...HEAD
[2.0.29]: https://github.com/argon-rbx/argon/compare/2.0.28...2.0.29
[2.0.28]: https://github.com/argon-rbx/argon/compare/2.0.27...2.0.28
[2.0.27]: https://github.com/argon-rbx/argon/compare/2.0.26...2.0.27
[2.0.26]: https://github.com/argon-rbx/argon/compare/2.0.25...2.0.26
[2.0.25]: https://github.com/argon-rbx/argon/compare/2.0.24...2.0.25
[2.0.24]: https://github.com/argon-rbx/argon/compare/2.0.23...2.0.24
[2.0.23]: https://github.com/argon-rbx/argon/compare/2.0.22...2.0.23
[2.0.22]: https://github.com/argon-rbx/argon/compare/2.0.21...2.0.22
[2.0.21]: https://github.com/argon-rbx/argon/compare/2.0.20...2.0.21
[2.0.20]: https://github.com/argon-rbx/argon/compare/2.0.19...2.0.20
[2.0.19]: https://github.com/argon-rbx/argon/compare/2.0.18...2.0.19
[2.0.18]: https://github.com/argon-rbx/argon/compare/2.0.17...2.0.18
[2.0.17]: https://github.com/argon-rbx/argon/compare/2.0.16...2.0.17
[2.0.16]: https://github.com/argon-rbx/argon/compare/2.0.15...2.0.16
[2.0.15]: https://github.com/argon-rbx/argon/compare/2.0.14...2.0.15
[2.0.14]: https://github.com/argon-rbx/argon/compare/2.0.13...2.0.14
[2.0.13]: https://github.com/argon-rbx/argon/compare/2.0.12...2.0.13
[2.0.12]: https://github.com/argon-rbx/argon/compare/2.0.11...2.0.12
[2.0.11]: https://github.com/argon-rbx/argon/compare/2.0.10...2.0.11
[2.0.10]: https://github.com/argon-rbx/argon/compare/2.0.9...2.0.10
[2.0.9]: https://github.com/argon-rbx/argon/compare/2.0.8...2.0.9
[2.0.8]: https://github.com/argon-rbx/argon/compare/2.0.7...2.0.8
[2.0.7]: https://github.com/argon-rbx/argon/compare/2.0.6...2.0.7
[2.0.6]: https://github.com/argon-rbx/argon/compare/2.0.5...2.0.6
[2.0.5]: https://github.com/argon-rbx/argon/compare/2.0.4...2.0.5
[2.0.4]: https://github.com/argon-rbx/argon/compare/2.0.3...2.0.4
[2.0.3]: https://github.com/argon-rbx/argon/compare/2.0.2...2.0.3
[2.0.2]: https://github.com/argon-rbx/argon/compare/2.0.1...2.0.2
[2.0.1]: https://github.com/argon-rbx/argon/compare/2.0.0...2.0.1
[2.0.0]: https://github.com/argon-rbx/argon/compare/2.0.0-pre5...2.0.0
[2.0.0-pre5]: https://github.com/argon-rbx/argon/compare/2.0.0-pre4...2.0.0-pre5
[2.0.0-pre4]: https://github.com/argon-rbx/argon/compare/2.0.0-pre3...2.0.0-pre4
[2.0.0-pre3]: https://github.com/argon-rbx/argon/compare/2.0.0-pre2...2.0.0-pre3
[2.0.0-pre2]: https://github.com/argon-rbx/argon/compare/2.0.0-pre1...2.0.0-pre2
[2.0.0-pre1]: https://github.com/argon-rbx/argon/compare/1.3.0...2.0.0-pre1
