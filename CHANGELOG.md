# Changelog

## 0.4.4

- perf(core): introduce a bounded 4-worker shared work-stealing pool (`WorkStealingPool`, Local-First LIFO DFS + shallow-end subtree stealing with 8-directory saturation cooldown and strict non-nested locking) plus macOS `getattrlistbulk` batch directory reading with hardlink deduplication, cutting real-world full scan latency by ~3× while eliminating hardlink size inflation (e.g. `~/.cache/uv`).
- feat(core,cli,desktop,dsh): add 140ms producer/consumer throttled streaming scan events (`ScanStreamEvent` with monotonic `sequence`, active agent partial byte growth, incremental completed batches, and anti-double-counting totals) across `cleaner-core`, `ac scan --progress-json`, Tauri `cleaner://scan-stream`, and DSH SSE `/agent-cleaner/api/progress?stream=1`, with automatic cancellation of superseded scans and concurrent MCP/Doctor execution in `get_overview_streaming`.
- feat(desktop,dsh): replace blocking full-screen scan overlays with a 3-stage progressive reveal UI — static aligned skeleton rows + diagonal cursor status pill (zero 30fps shimmer timers), live climbing leaderboard with inline continuous-row dashed/solid selection frames (`none/single/top/middle/bottom`) and `>500`-item sort protection, plus natural 450ms/280ms settle fade-out (skipped on instant cache hits and respecting `prefers-reduced-motion`).
- fix(targets,discovery): audit all built-in and heuristic probes to eliminate false positives and recover missed caches — exclude Agent Cleaner self caches (`dev.agentcleaner.desktop`), tighten `Library/Caches` & `Library/Logs` heuristic discovery so unrelated apps with generic `sessions/` dirs (e.g. `MacEven`) are never flagged, add Electron/Chromium `Cache.noindex`, `Shared Dictionary`, `Service Worker/CacheStorage`, and `Default/` / `Partitions/*` safe cache-only scanning (never touching `Local Storage`, `IndexedDB`, or `Cookies`), consolidate companion directories into parent targets (`claude`, `kimi`, `workbuddy`, `dsh`), and cover missing caches/snapshots/logs across Claude, Codex, Gemini/Antigravity, Kimi, Qoder, WorkBuddy, OpenCode, DSH, and Zed.

## 0.4.3

- fix(dsh): verify `--version` on external `agent-cleaner` binaries (`~/.local/bin`, `~/.cargo/bin`, `PATH`) before reuse — rejects outdated local binaries older than `PLUGIN_VERSION` (e.g. stale `v0.3.0` CLI) and automatically downloads the matching managed binary into `~/.agent-cleaner/bin/agent-cleaner`, preventing upgraded plugins from silently invoking older unsafe binaries.
- fix(safety): reclassify user-visible AI generated artifacts (`~/.codex/visualizations`, `~/.zcode/v2/visualizations`, `~/.zcode/cli/artifacts`) from `Cache` (`Recommended`) to `Archive` (`Optional`), downgrade `~/.codex/logs_*.sqlite*` from `Recommended` to `Optional` (while keeping WAL-sibling `Exempt` protection) to avoid breaking live SQLite handles, and clarify Antigravity (`brain`/`conversations`) and Kimi (`sessions`) descriptions to warn that they include unarchived active sessions.

## 0.4.2

- fix(codex): stop scanning active unarchived Codex sessions (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`) as cleanable logs — prevents deleting live chat histories referenced by `state_5.sqlite` / `session_index.jsonl` (only `archived_sessions/` is scanned as `Optional`). Synchronize effective mtime across `logs_*.sqlite` / `-wal` / `-shm` sibling groups so active WAL writes protect the main DB from partial deletion.
- fix(recommendation): enforce the `exempt_hours` active modification guard uniformly across all categories (including `Tmp`, `Updater`, `OrphanSession`, and `NodeModules`), fix `NodeModules` being shadowed into `Recommended` by `ItemStatus::Orphan`, and downgrade `BloatedJsonl` (large active Claude transcripts) from `Recommended` to `Optional`.
- fix(targets): harden Claude orphan project detection to check all session JSONLs before flagging a directory and downgrade orphan projects containing non-empty `memory/` to `Optional`; reclassify active/user-data directories as `Optional` instead of `Recommended` (`opencode/storage`, `opencode/bin`, `zcode/cli/rollout`, `cursor/projects`, `continue/dev_data`, Claude/WorkBuddy/Qoder `file-history`, and unmatched non-tmp DSH workspace session directories).
- fix(cli,mcp): default non-interactive `ac clean --yes`/`--json` and MCP `cleaner_clean` (without explicit `selectedIds`) to `only_recommended = true` unless `--include-optional` or `onlyRecommended: false` is explicitly passed.

## 0.4.1

- fix(dsh): support DeepSeek Harness `0.2.3+` / `0.3.0` `connection.admit(facts)` request gate (with scoped `['connection', 'connection.authentication']` injection) alongside legacy `connection.requestRejection(req)`, fixing `HTTP 404` on `/agent-cleaner/api/*` routes after upgrading to DSH `0.3.0`.

## 0.4.0

- feat(desktop,ci): achieve full Desktop app parity with `cleaner-core` (`CleanupTab`, `McpTab` with cross-agent conflicts, `DoctorTab` with selective per-issue fix & config backup history/rollback, `TrashTab` with retention pruning, `SettingsTab` for global `config.toml`/whitelists, live scan progress, native file manager reveal, single-instance lock, cross-platform macOS/Windows tray positioning & background patrol), upgrade GitHub Actions to Node 24-native versions, and add macOS (`darwin-arm64`/`darwin-x64` `.dmg`/`.app.tar.gz`) & Windows (`win32-x64` NSIS `-setup.exe`/`.msi`) release packaging.
- feat(doctor,mcp): add argument-level dead-link detection for stdio MCP servers across JSON/JSONC, Codex TOML, and DSH YAML — detects missing local scripts and project directories referenced by runners (`node`, `tsx`, `bun`, `deno`, `python`/`python3`/`py`, `uv`/`uvx` `--directory`/`--project`/`--from`/`--with-editable`, `npm`/`pnpm`/`yarn`/`npx`, `sh`/`bash`/`pwsh`/`cmd /c`, `env`, `java -jar`, `dotnet`, `cargo`) across Unix & Windows paths while ignoring unresolved IDE template variables (`${workspaceFolder}`, `%VAR%`, `$VAR`), container/remote runners (`docker`, `ssh`), module invocations (`-m`), and unmounted external drives.
- feat(scanner): add sub-item level scanning for high-frequency bloated Agent directories (Claude `file-history`/`shell-snapshots`, Codex `archived_sessions`/`backups`/`visualizations`/`codex-runtimes`, OpenCode `snapshot`/`storage`, DSH `attachments`/`backups`, Gemini/Antigravity `brain`/`conversations`/`tasks`/`scratch`, Cursor `projects`/`ai-tracking`, Kimi `sessions`, WorkBuddy `file-history`/`clipboard-images`, Qoder `file-history`/`shell-snapshots`, ZCode `rollout`/`artifacts`/`backup`) so a single active session never marks an entire multi-GB archive/projects/snapshots directory as `Exempt` or risks wiping active sessions.
- perf(scanner): introduce single-pass iterative directory size & effective-mtime indexing (`DirSizeCache`) and nested path/item deduplication across all built-in, custom, and auto-discovered targets, eliminating redundant directory tree traversals and preventing nested size double-counting (e.g. Claude `OrphanSession` + `BloatedJsonl` overlap and Windows `AppData/Local/<App>` + `Cache`/`logs` overlap).
- refactor: consolidate duplicated directory-size traversal (`get_dir_size`), OS metadata noise checks, byte formatting (`format_bytes`), and default threshold constants across workspace crates, and prune unused DSH i18n keys.
- docs: update `README.md` and `README.zh-CN.md` with `v0.4.0` core capabilities.

## 0.3.0

- feat(core,cli,mcp): add global config/whitelist (`~/.agent-cleaner/config.toml`), trash retention pruning (`restore --prune`), selective doctor repair (`doctor --fix --ids`), config backup list/restore/delete/prune, cross-agent MCP conflict detection (`conflicts`), `scan --progress-json` NDJSON streaming, and `overview` subcommand / `cleaner_overview` / `cleaner_config` / `cleaner_backups` MCP tools.
- feat(dsh): add `/agent-cleaner/api/config`, `/backups`, `/backup-restore`, `/backup-delete`, `/backup-prune`, `/trash-prune`, `/progress` (JSON + SSE stream), `issueIds` support on `/doctor-fix`, and register 8 Cordis tools (`agent_cleaner_overview`, `agent_cleaner_config`, `agent_cleaner_backups`, etc.).
- feat(dsh-ui): add live scan progress bar in radar overlay, Settings / Whitelist tab, ScanTab "Ignore Path" quick button, DoctorTab per-issue Fix button and Config Backup History & Rollback section, McpTab cross-agent conflicts breakdown, and TrashTab retention policy + Prune Expired Batches button.
- fix(windows): harden cross-platform Windows support across Rust core, Desktop Tauri, and DSH plugin — drive-safe trash/backup relative path sanitization, case-insensitive path/claim checks, read-only & NTFS junction removal handling, Windows exited-parent orphan MCP process detection & `taskkill /T` cleanup, `PATHEXT`/quoted command resolution, `AppData/Roaming` & `AppData/Local` scanning & MCP discovery, pure-Node ZIP extraction for `.zip` CLI auto-download, and `windows-latest` CI matrix.
- docs: synchronize `plugins/universal`, `skills/agent-cleaner`, `plugins/dsh/src/setup.ts`, and bilingual READMEs.

## 0.2.5

- feat(desktop): Claude-style UI refresh for dashboard and tray.
- feat(desktop): show free disk space (new `get_disk_space` command); warns when below 10%.
- feat(dsh): panel shows free disk space (`disk` field in `/agent-cleaner/api/overview`); removed the combined MCP/Config/Trash KPI card; highlighted Trash tab.
- test: cover `get_disk_space` and the overview `disk` field.

## 0.2.4

See git history (`v0.2.4`).
