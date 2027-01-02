use super::{
    deduplicate_nested_items, platform_cache_dirs, platform_log_dirs, platform_support_dirs,
    push_desktop_cache_dirs_cached, push_dir_item_cached, push_subitems_or_dir, AgentTarget,
};
use crate::fs_safe::{
    extract_external_mountpoint, get_file_size, is_mountpoint_accessible, safe_mtime_ms,
    DirSizeCache,
};
use crate::recommendation::make_item;
use crate::types::{
    CleanRecommendation, CleanerContext, ItemStatus, Language, ScanCategory, ScanItem, ScanResult,
};
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

const BLOATED_JSONL_THRESHOLD: u64 = 10 * 1024 * 1024; // 10 MB

pub struct ClaudeTarget;

fn parse_semver_parts(name: &str) -> Option<Vec<u64>> {
    let trimmed = name.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for seg in trimmed.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse::<u64>().ok()?);
    }
    Some(parts)
}

fn scan_old_claude_code_versions(
    variant_dir: &Path,
    variant_name: &str,
    items: &mut Vec<ScanItem>,
    cache: &mut DirSizeCache,
    exempt_hours: u64,
    now_ms: u64,
    lang: Language,
) {
    let cc_dir = variant_dir.join("claude-code");
    let Ok(entries) = fs::read_dir(&cc_dir) else {
        return;
    };
    let mut versions: Vec<(PathBuf, String, Option<Vec<u64>>, u64)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let semver = parse_semver_parts(&name);
        let mtime = cache.effective_mtime_ms(&path, now_ms);
        versions.push((path, name, semver, mtime));
    }
    if versions.len() <= 1 {
        return;
    }

    versions.sort_by(|a, b| match (&a.2, &b.2) {
        (Some(va), Some(vb)) => match va.cmp(vb) {
            Ordering::Equal => a.3.cmp(&b.3),
            ord => ord,
        },
        _ => a.3.cmp(&b.3),
    });

    // Keep the newest version (last element); mark all older versions as redundant updater artifacts.
    for (old_path, ver_name, _, mtime) in &versions[..versions.len() - 1] {
        let size = cache.entry_size(old_path);
        if size == 0 {
            continue;
        }
        let desc = match lang {
            Language::Zh => format!("{variant_name} 旧版本 Claude Code 二进制冗余 ({ver_name})"),
            Language::En => format!("{variant_name} stale Claude Code binary version ({ver_name})"),
        };
        items.push(make_item(
            "claude",
            ScanCategory::Updater,
            old_path.to_string_lossy().to_string(),
            size,
            *mtime,
            desc,
            ItemStatus::Orphan,
            exempt_hours,
            now_ms,
            lang,
        ));
    }
}

fn extract_cwd_from_jsonl(file_path: &Path, max_lines: usize) -> Option<String> {
    let file = File::open(file_path).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().take(max_lines).flatten() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(cwd) = val.get("cwd").and_then(|v| v.as_str()) {
                if !cwd.is_empty() {
                    return Some(cwd.to_string());
                }
            }
        }
    }
    None
}

fn resolve_cwd_status(cwd: &Path) -> ItemStatus {
    if let Some(mountpoint) = extract_external_mountpoint(cwd) {
        if !is_mountpoint_accessible(&mountpoint) {
            return ItemStatus::Unmounted;
        }
    }
    match fs::metadata(cwd) {
        Ok(_) => ItemStatus::Active,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => ItemStatus::Orphan,
        Err(_) => ItemStatus::Active,
    }
}

fn has_non_empty_memory_dir(session_dir: &Path, cache: &mut DirSizeCache) -> bool {
    let mem_dir = session_dir.join("memory");
    mem_dir.is_dir() && cache.entry_size(&mem_dir) > 0
}

fn discover_claude_cage_variant_dirs(home_dir: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut cage_roots = Vec::new();
    let mut cage_download_dirs = Vec::new();
    let Ok(entries) = fs::read_dir(home_dir) else {
        return (cage_roots, cage_download_dirs);
    };
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(".claude-cage-")
            || name == ".claude-cage-downloads"
            || name == ".claude-cage-workspace"
        {
            continue;
        }
        if name.ends_with("-downloads") {
            cage_download_dirs.push(entry.path());
        } else {
            cage_roots.push(entry.path());
        }
    }
    cage_roots.sort();
    cage_download_dirs.sort();
    (cage_roots, cage_download_dirs)
}

impl AgentTarget for ClaudeTarget {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn claimed_dirs(&self, ctx: &CleanerContext) -> Vec<PathBuf> {
        let app_support = ctx.home_dir.join("Library/Application Support");
        let caches = ctx.home_dir.join("Library/Caches");
        let logs = ctx.home_dir.join("Library/Logs");
        let mut dirs = vec![
            ctx.home_dir.join(".claude"),
            ctx.home_dir.join(".claude.json.backup"),
            ctx.home_dir.join(".claude-cage"),
            ctx.home_dir.join(".claude-cage-downloads"),
            app_support.join("Claude"),
            app_support.join("Claude-3p"),
            app_support.join("Claude-kiro"),
            app_support.join("Claude-qoder-cn-3p"),
            app_support.join("Claude-wb-cn"),
            app_support.join("Claude-wb-cn-3p"),
            app_support.join("MultiClaude"),
            ctx.home_dir.join("AppData/Local/AnthropicClaude"),
            ctx.home_dir.join("AppData/Roaming/Claude"),
            caches.join("claude-cli-nodejs"),
            caches.join("com.anthropic.claudefordesktop"),
            caches.join("com.anthropic.claudefordesktop.ShipIt"),
            caches.join("io.github.lee-xeo.claude-cage"),
            logs.join("Claude"),
            logs.join("Claude-3p"),
        ];
        for variant in [
            "Claude",
            "Claude-3p",
            "Claude-kiro",
            "Claude-qoder-cn-3p",
            "Claude-wb-cn",
            "Claude-wb-cn-3p",
            "MultiClaude",
        ] {
            for d in platform_support_dirs(ctx, variant) {
                if !dirs.contains(&d) {
                    dirs.push(d);
                }
            }
        }
        for d in platform_cache_dirs(ctx, "claude-cli-nodejs")
            .into_iter()
            .chain(platform_log_dirs(ctx, "Claude"))
        {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        let (cage_variants, cage_downloads) = discover_claude_cage_variant_dirs(&ctx.home_dir);
        for d in cage_variants.into_iter().chain(cage_downloads) {
            if !dirs.contains(&d) {
                dirs.push(d);
            }
        }
        dirs
    }

    fn scan_with_cache(
        &self,
        ctx: &CleanerContext,
        exempt_hours: u64,
        lang: Language,
        cache: &mut DirSizeCache,
    ) -> ScanResult {
        let now_ms = ctx.now();
        let usage_dirs = self.claimed_dirs(ctx);
        cache.index_roots(&usage_dirs);

        let claude_dir = ctx.home_dir.join(".claude");
        let projects_dir = claude_dir.join("projects");
        let mut items: Vec<ScanItem> = Vec::new();

        if let Ok(entries) = fs::read_dir(&projects_dir) {
            for entry in entries.flatten() {
                let session_dir = entry.path();
                if !session_dir.is_dir() {
                    continue;
                }

                let mut jsonl_files: Vec<(PathBuf, u64, u64)> = Vec::new();
                let mut bloated_files: Vec<(PathBuf, u64, u64)> = Vec::new();
                if let Ok(files) = fs::read_dir(&session_dir) {
                    for f in files.flatten() {
                        let p = f.path();
                        if !p.is_file() || p.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                            continue;
                        }
                        let size = get_file_size(&p);
                        let mtime = safe_mtime_ms(&p, now_ms);

                        if size > BLOATED_JSONL_THRESHOLD {
                            bloated_files.push((p.clone(), size, mtime));
                        }
                        jsonl_files.push((p, size, mtime));
                    }
                }

                // Check ALL JSONL files in the project directory: if ANY session references an
                // existing or unmounted external cwd, NEVER classify the whole project dir as orphan.
                jsonl_files.sort_by_key(|b| std::cmp::Reverse(b.2));
                let mut seen_cwds: HashSet<String> = HashSet::new();
                let mut latest_missing_cwd: Option<String> = None;
                let mut any_non_orphan_cwd = false;
                for (jsonl_path, _, _) in &jsonl_files {
                    if let Some(cwd) = extract_cwd_from_jsonl(jsonl_path, 30) {
                        if !seen_cwds.insert(cwd.clone()) {
                            continue;
                        }
                        match resolve_cwd_status(Path::new(&cwd)) {
                            ItemStatus::Orphan => {
                                if latest_missing_cwd.is_none() {
                                    latest_missing_cwd = Some(cwd);
                                }
                            }
                            ItemStatus::Active | ItemStatus::Unmounted | ItemStatus::Cold => {
                                any_non_orphan_cwd = true;
                                break;
                            }
                        }
                    }
                }

                let mut is_orphan_session = false;
                if !any_non_orphan_cwd {
                    if let Some(cwd) = latest_missing_cwd {
                        is_orphan_session = true;
                        let dir_size = cache.entry_size(&session_dir);
                        let dir_mtime = cache.effective_mtime_ms(&session_dir, now_ms);
                        let has_memory = has_non_empty_memory_dir(&session_dir, cache);
                        let desc = match (lang, has_memory) {
                            (Language::Zh, true) => {
                                format!(
                                    "Claude 孤儿会话（含项目记忆 memory/）— 原项目目录已不存在: {cwd}"
                                )
                            }
                            (Language::Zh, false) => {
                                format!("Claude 孤儿会话 — 原项目目录已不存在: {cwd}")
                            }
                            (Language::En, true) => {
                                format!(
                                    "Orphan Claude session (contains memory/) — project dir missing: {cwd}"
                                )
                            }
                            (Language::En, false) => {
                                format!("Orphan Claude session — project dir missing: {cwd}")
                            }
                        };
                        let mut item = make_item(
                            "claude",
                            ScanCategory::OrphanSession,
                            session_dir.to_string_lossy().to_string(),
                            dir_size,
                            dir_mtime,
                            desc,
                            ItemStatus::Orphan,
                            exempt_hours,
                            now_ms,
                            lang,
                        );
                        if has_memory && item.recommendation == CleanRecommendation::Recommended {
                            item.recommendation = CleanRecommendation::Optional;
                            item.recommendation_reason = lang
                                .tr(
                                    "原项目目录已不存在，但包含 Claude 项目记忆 (memory/)，清理前请确认",
                                    "Project dir is missing, but this folder contains Claude project memory (memory/); review before deleting",
                                )
                                .to_string();
                        }
                        items.push(item);
                    }
                }

                // Only emit per-file bloated JSONL items when the parent session dir wasn't already
                // emitted as an OrphanSession (avoids nested double-counting and move conflicts).
                if !is_orphan_session {
                    for (p, size, mtime) in bloated_files {
                        let mb = size as f64 / (1024.0 * 1024.0);
                        let desc = match lang {
                            Language::Zh => {
                                format!("Claude 大体积会话记录 ({mb:.1} MB，清理后无法恢复该对话)")
                            }
                            Language::En => {
                                format!(
                                    "Large Claude session transcript ({mb:.1} MB; deleting prevents resuming it)"
                                )
                            }
                        };
                        items.push(make_item(
                            "claude",
                            ScanCategory::BloatedJsonl,
                            p.to_string_lossy().to_string(),
                            size,
                            mtime,
                            desc,
                            ItemStatus::Active,
                            exempt_hours,
                            now_ms,
                            lang,
                        ));
                    }
                }
            }
        }

        for (subdir, category, zh, en, subitems) in [
            (
                "file-history",
                ScanCategory::Archive,
                "Claude 文件修改回滚快照 (file-history)",
                "Claude file-history rewind snapshots",
                true,
            ),
            (
                "shell-snapshots",
                ScanCategory::Cache,
                "Claude 终端快照缓存",
                "Claude shell snapshots cache",
                true,
            ),
            (
                "debug",
                ScanCategory::Log,
                "Claude 调试日志",
                "Claude debug logs",
                false,
            ),
            (
                "paste-cache",
                ScanCategory::Cache,
                "Claude 剪贴板粘贴缓存",
                "Claude paste cache",
                false,
            ),
            (
                "cache",
                ScanCategory::Cache,
                "Claude CLI 模型与更新日志缓存",
                "Claude CLI changelog & model-catalog cache",
                false,
            ),
            (
                "backups",
                ScanCategory::Backup,
                "Claude CLI 历史配置备份",
                "Claude CLI configuration backups",
                true,
            ),
        ] {
            if subitems {
                push_subitems_or_dir(
                    &mut items,
                    cache,
                    "claude",
                    &claude_dir.join(subdir),
                    category,
                    lang.tr(zh, en),
                    ItemStatus::Active,
                    false,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            } else {
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "claude",
                    &claude_dir.join(subdir),
                    category,
                    lang.tr(zh, en),
                    ItemStatus::Active,
                    false,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            }
        }

        let app_support = ctx.home_dir.join("Library/Application Support");
        let claude_wb_3p = app_support.join("Claude-wb-cn-3p");
        let extra_claude_dirs = [
            "Claude",
            "Claude-3p",
            "Claude-kiro",
            "Claude-qoder-cn-3p",
            "Claude-wb-cn",
            "Claude-wb-cn-3p",
            "MultiClaude",
        ];

        let mut extra_support_dirs = Vec::new();
        for variant in extra_claude_dirs {
            for variant_dir in platform_support_dirs(ctx, variant) {
                push_desktop_cache_dirs_cached(
                    &mut items,
                    cache,
                    "claude",
                    &variant_dir,
                    variant,
                    variant,
                    exempt_hours,
                    now_ms,
                    lang,
                );
                scan_old_claude_code_versions(
                    &variant_dir,
                    variant,
                    &mut items,
                    cache,
                    exempt_hours,
                    now_ms,
                    lang,
                );
                extra_support_dirs.push(variant_dir);
            }
        }
        for win_dir in [
            ctx.home_dir.join("AppData/Local/AnthropicClaude"),
            ctx.home_dir.join("AppData/Roaming/Claude"),
        ] {
            if !extra_support_dirs.contains(&win_dir) {
                push_desktop_cache_dirs_cached(
                    &mut items,
                    cache,
                    "claude",
                    &win_dir,
                    "Claude",
                    "Claude",
                    exempt_hours,
                    now_ms,
                    lang,
                );
                extra_support_dirs.push(win_dir);
            }
        }

        // Scan Claude Cage Lima VM disk images (except _config) as Optional Snapshot items
        let lima_dir = ctx.home_dir.join(".claude-cage/state/lima");
        if let Ok(entries) = fs::read_dir(&lima_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if !ft.is_dir() || ft.is_symlink() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name == "_config" {
                    continue;
                }
                let desc = match lang {
                    Language::Zh => format!("Claude Cage Lima 虚拟机磁盘镜像 ({name})"),
                    Language::En => format!("Claude Cage Lima VM disk image ({name})"),
                };
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "claude",
                    &entry.path(),
                    ScanCategory::Snapshot,
                    &desc,
                    ItemStatus::Cold,
                    true,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            }
        }

        let claude_json_bak = ctx.home_dir.join(".claude.json.backup");
        if claude_json_bak.is_file() {
            let size = get_file_size(&claude_json_bak);
            if size > 0 {
                let mtime = safe_mtime_ms(&claude_json_bak, now_ms);
                items.push(make_item(
                    "claude",
                    ScanCategory::Backup,
                    claude_json_bak.to_string_lossy().to_string(),
                    size,
                    mtime,
                    lang.tr(
                        "Claude 全局配置历史备份 (.claude.json.backup)",
                        "Claude global config backup (.claude.json.backup)",
                    ),
                    ItemStatus::Cold,
                    exempt_hours,
                    now_ms,
                    lang,
                ));
            }
        }

        let cage_downloads = ctx.home_dir.join(".claude-cage-downloads");
        let logs_claude = ctx.home_dir.join("Library/Logs/Claude");
        let logs_claude_3p = ctx.home_dir.join("Library/Logs/Claude-3p");

        for (dir, category, zh, en, status) in [
            (
                ctx.home_dir.join("Library/Caches/claude-cli-nodejs"),
                ScanCategory::Cache,
                "Claude CLI Node.js 运行时缓存",
                "Claude CLI Node.js runtime cache",
                ItemStatus::Active,
            ),
            (
                ctx.home_dir
                    .join("Library/Caches/com.anthropic.claudefordesktop"),
                ScanCategory::Cache,
                "Claude Desktop 桌面端应用缓存",
                "Claude for Desktop application cache",
                ItemStatus::Active,
            ),
            (
                ctx.home_dir
                    .join("Library/Caches/com.anthropic.claudefordesktop.ShipIt"),
                ScanCategory::Updater,
                "Claude Desktop 自动更新安装包残留",
                "Claude for Desktop ShipIt updater cache",
                ItemStatus::Cold,
            ),
            (
                claude_wb_3p.join("vm_bundles"),
                ScanCategory::Snapshot,
                "Claude 第三方虚拟机沙盒镜像包 (vm_bundles)",
                "Claude 3rd-party VM sandbox bundles",
                ItemStatus::Cold,
            ),
            (
                claude_wb_3p.join("claude-code-vm"),
                ScanCategory::Cache,
                "Claude 第三方沙盒 VM 运行时缓存",
                "Claude 3rd-party sandbox VM runtime cache",
                ItemStatus::Cold,
            ),
            (
                ctx.home_dir.join(".claude-cage/logs"),
                ScanCategory::Log,
                "Claude Cage 沙盒运行日志",
                "Claude Cage sandbox environment logs",
                ItemStatus::Active,
            ),
            (
                ctx.home_dir.join(".claude-cage/state/cache"),
                ScanCategory::Cache,
                "Claude Cage 沙盒状态缓存",
                "Claude Cage sandbox state cache",
                ItemStatus::Cold,
            ),
            (
                cage_downloads.clone(),
                ScanCategory::Cache,
                "Claude Cage 沙盒下载缓存目录",
                "Claude Cage sandbox downloads cache",
                ItemStatus::Cold,
            ),
            (
                ctx.home_dir
                    .join("Library/Caches/io.github.lee-xeo.claude-cage"),
                ScanCategory::Cache,
                "Claude Cage macOS 应用缓存",
                "Claude Cage macOS application cache",
                ItemStatus::Active,
            ),
            (
                logs_claude.clone(),
                ScanCategory::Log,
                "Claude Desktop macOS 系统运行日志",
                "Claude Desktop macOS Library logs",
                ItemStatus::Active,
            ),
            (
                logs_claude_3p.clone(),
                ScanCategory::Log,
                "Claude 3rd-party macOS 系统运行日志",
                "Claude 3rd-party macOS Library logs",
                ItemStatus::Active,
            ),
        ] {
            push_dir_item_cached(
                &mut items,
                cache,
                "claude",
                &dir,
                category,
                lang.tr(zh, en),
                status,
                true,
                exempt_hours,
                now_ms,
                lang,
            );
        }

        // Also scan `.claude-cage-*` profile variants (e.g. `.claude-cage-us-isp`) under `claude`
        let (cage_variants, cage_variant_downloads) =
            discover_claude_cage_variant_dirs(&ctx.home_dir);
        for variant_root in cage_variants {
            let label = variant_root
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "claude-cage".to_string());
            for (sub, cat, zh_kind, en_kind, status) in [
                (
                    "logs",
                    ScanCategory::Log,
                    "运行日志",
                    "logs",
                    ItemStatus::Active,
                ),
                (
                    "state/cache",
                    ScanCategory::Cache,
                    "状态缓存",
                    "state cache",
                    ItemStatus::Cold,
                ),
            ] {
                let desc = match lang {
                    Language::Zh => format!("Claude Cage ({label}) {zh_kind}"),
                    Language::En => format!("Claude Cage ({label}) {en_kind}"),
                };
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "claude",
                    &variant_root.join(sub),
                    cat,
                    &desc,
                    status,
                    true,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            }
        }
        for dl_dir in cage_variant_downloads {
            let label = dl_dir
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "claude-cage-downloads".to_string());
            let desc = match lang {
                Language::Zh => format!("Claude Cage 沙盒下载缓存 ({label})"),
                Language::En => format!("Claude Cage sandbox downloads cache ({label})"),
            };
            push_dir_item_cached(
                &mut items,
                cache,
                "claude",
                &dl_dir,
                ScanCategory::Cache,
                &desc,
                ItemStatus::Cold,
                true,
                exempt_hours,
                now_ms,
                lang,
            );
        }

        for cache_dir in platform_cache_dirs(ctx, "claude-cli-nodejs") {
            if cache_dir != ctx.home_dir.join("Library/Caches/claude-cli-nodejs") {
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "claude",
                    &cache_dir,
                    ScanCategory::Cache,
                    lang.tr(
                        "Claude CLI Node.js 运行时缓存",
                        "Claude CLI Node.js runtime cache",
                    ),
                    ItemStatus::Active,
                    true,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            }
        }
        for log_dir in platform_log_dirs(ctx, "Claude") {
            if log_dir != logs_claude {
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "claude",
                    &log_dir,
                    ScanCategory::Log,
                    lang.tr(
                        "Claude Desktop 系统运行日志",
                        "Claude for Desktop system logs",
                    ),
                    ItemStatus::Active,
                    true,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            }
        }

        let items = deduplicate_nested_items(items);
        let disk_usage_bytes = cache.total_usage_bytes(&usage_dirs);
        let total_bytes = items.iter().map(|i| i.size_bytes).sum();

        ScanResult {
            agent: "claude".to_string(),
            items,
            total_bytes,
            disk_usage_bytes,
            scanned_at: now_ms,
        }
    }
}
