use super::{
    deduplicate_nested_items, platform_cache_dirs, platform_log_dirs, platform_support_dirs,
    push_desktop_cache_dirs_cached, push_dir_item_cached, push_subitems_or_dir, AgentTarget,
};
use crate::fs_safe::{get_file_size, safe_mtime_ms, DirSizeCache};
use crate::recommendation::make_item;
use crate::types::{
    CleanRecommendation, CleanerContext, ItemStatus, Language, ScanCategory, ScanItem, ScanResult,
};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

pub struct CodexTarget;

fn sqlite_log_group_key(name: &str) -> Option<&str> {
    if !name.starts_with("logs_") {
        return None;
    }
    name.strip_suffix(".sqlite-wal")
        .or_else(|| name.strip_suffix(".sqlite-shm"))
        .or_else(|| name.strip_suffix(".sqlite"))
}

impl AgentTarget for CodexTarget {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn claimed_dirs(&self, ctx: &CleanerContext) -> Vec<PathBuf> {
        let mut dirs = vec![
            ctx.home_dir.join(".codex"),
            ctx.home_dir.join("Library/Application Support/Codex"),
            ctx.home_dir
                .join("Library/Application Support/com.openai.codex"),
            ctx.home_dir.join("Library/Caches/Codex"),
            ctx.home_dir.join("Library/Caches/com.openai.codex"),
            ctx.home_dir.join("Library/Caches/com.openai.sky.app"),
            ctx.home_dir.join("Library/Logs/com.openai.codex"),
            ctx.home_dir.join(".cache/codex-runtimes"),
        ];
        for d in platform_support_dirs(ctx, "Codex")
            .into_iter()
            .chain(platform_cache_dirs(ctx, "Codex"))
            .chain(platform_log_dirs(ctx, "Codex"))
        {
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

        let codex_dir = ctx.home_dir.join(".codex");
        let mut items: Vec<ScanItem> = Vec::new();

        // NOTE: Do NOT scan `~/.codex/sessions/` as cleanable artifacts!
        // Those `rollout-*.jsonl` files are active, unarchived conversation histories referenced by
        // `state_5.sqlite` and `session_index.jsonl`. Removing them breaks resuming chats in Codex
        // (`failed to resolve rollout path ...: file does not exist`). Only `archived_sessions/` is
        // scanned (as Optional `Archive`).

        if let Ok(entries) = fs::read_dir(&codex_dir) {
            let mut root_files: Vec<(PathBuf, String, u64, u64)> = Vec::new();
            let mut sqlite_group_max_mtime: HashMap<String, u64> = HashMap::new();

            for entry in entries.flatten() {
                let p = entry.path();
                if !p.is_file() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                let size = get_file_size(&p);
                let mtime = safe_mtime_ms(&p, now_ms);
                if let Some(group) = sqlite_log_group_key(&name) {
                    sqlite_group_max_mtime
                        .entry(group.to_string())
                        .and_modify(|cur| *cur = (*cur).max(mtime))
                        .or_insert(mtime);
                }
                root_files.push((p, name, size, mtime));
            }

            for (p, name, size, mtime) in root_files {
                if let Some(group) = sqlite_log_group_key(&name) {
                    // Use the latest mtime across the `.sqlite`/`.sqlite-wal`/`.sqlite-shm` group
                    // so an active WAL write protects the main DB file from partial deletion.
                    // Even when older than `exempt_hours`, keep SQLite log databases as Optional
                    // because Codex may still hold open WAL handles in the background.
                    let effective_mtime =
                        sqlite_group_max_mtime.get(group).copied().unwrap_or(mtime);
                    let desc = match lang {
                        Language::Zh => format!("Codex SQLite 日志数据库: {name}"),
                        Language::En => format!("Codex SQLite log database: {name}"),
                    };
                    let mut item = make_item(
                        "codex",
                        ScanCategory::Log,
                        p.to_string_lossy().to_string(),
                        size,
                        effective_mtime,
                        desc,
                        ItemStatus::Active,
                        exempt_hours,
                        now_ms,
                        lang,
                    );
                    if item.recommendation == CleanRecommendation::Recommended {
                        item.recommendation = CleanRecommendation::Optional;
                        item.recommendation_reason = lang
                            .tr(
                                "Codex SQLite 日志数据库，建议退出 Codex 后连同 -wal/-shm 一并清理，避免破坏活跃连接",
                                "Codex SQLite log database; quit Codex and clean together with -wal/-shm to avoid corrupting live handles",
                            )
                            .to_string();
                    }
                    items.push(item);
                } else if name.ends_with(".log") {
                    let desc = match lang {
                        Language::Zh => format!("Codex 根目录日志文件: {name}"),
                        Language::En => format!("Codex root log file: {name}"),
                    };
                    items.push(make_item(
                        "codex",
                        ScanCategory::Log,
                        p.to_string_lossy().to_string(),
                        size,
                        mtime,
                        desc,
                        ItemStatus::Active,
                        exempt_hours,
                        now_ms,
                        lang,
                    ));
                } else if name.contains(".tmp-") || name.contains(".bak-") || name.ends_with(".bak")
                {
                    let category = if name.contains(".tmp-") {
                        ScanCategory::Tmp
                    } else {
                        ScanCategory::Backup
                    };
                    let desc = match lang {
                        Language::Zh => format!("Codex 残留备份/临时文件: {name}"),
                        Language::En => format!("Codex stale backup/temp file: {name}"),
                    };
                    items.push(make_item(
                        "codex",
                        category,
                        p.to_string_lossy().to_string(),
                        size,
                        mtime,
                        desc,
                        ItemStatus::Cold,
                        exempt_hours,
                        now_ms,
                        lang,
                    ));
                }
            }
        }

        let codex_support = ctx.home_dir.join("Library/Application Support/Codex");
        let codex_bundle_support = ctx
            .home_dir
            .join("Library/Application Support/com.openai.codex");
        let codex_app_cache = ctx.home_dir.join("Library/Caches/com.openai.codex");
        let codex_dir_cache = ctx.home_dir.join("Library/Caches/Codex");
        let codex_logs = ctx.home_dir.join("Library/Logs/com.openai.codex");
        let codex_runtimes = ctx.home_dir.join(".cache/codex-runtimes");

        push_desktop_cache_dirs_cached(
            &mut items,
            cache,
            "codex",
            &codex_support,
            "Codex",
            "Codex",
            exempt_hours,
            now_ms,
            lang,
        );
        push_desktop_cache_dirs_cached(
            &mut items,
            cache,
            "codex",
            &codex_bundle_support,
            "Codex Desktop",
            "Codex Desktop",
            exempt_hours,
            now_ms,
            lang,
        );

        for (dir, category, zh, en, status, subitems) in [
            (
                codex_dir.join("tmp"),
                ScanCategory::Tmp,
                "Codex 临时文件目录 (tmp)",
                "Codex temporary files directory (tmp)",
                ItemStatus::Active,
                false,
            ),
            (
                codex_dir.join(".tmp"),
                ScanCategory::Tmp,
                "Codex 临时文件目录 (.tmp)",
                "Codex temporary files directory (.tmp)",
                ItemStatus::Active,
                false,
            ),
            (
                codex_dir.join("archived_sessions"),
                ScanCategory::Archive,
                "Codex 历史归档会话",
                "Codex archived sessions",
                ItemStatus::Cold,
                true,
            ),
            (
                codex_dir.join("backups"),
                ScanCategory::Backup,
                "Codex 历史配置与状态备份",
                "Codex historical configuration & state backups",
                ItemStatus::Cold,
                true,
            ),
            (
                codex_dir.join("cache"),
                ScanCategory::Cache,
                "Codex 模型与响应缓存",
                "Codex model & response cache",
                ItemStatus::Active,
                false,
            ),
            (
                codex_dir.join("visualizations"),
                ScanCategory::Archive,
                "Codex 生成的可视化产物（图表与页面）",
                "Codex generated visualization artifacts",
                ItemStatus::Active,
                true,
            ),
            (
                codex_dir.join("turn-diff-snapshots"),
                ScanCategory::Snapshot,
                "Codex 历史轮次代码差异快照 (turn-diff-snapshots)",
                "Codex per-turn diff snapshots (turn-diff-snapshots)",
                ItemStatus::Active,
                true,
            ),
            (
                codex_support.join("component_crx_cache"),
                ScanCategory::Cache,
                "Codex 桌面端 Chromium 组件缓存 (component_crx_cache)",
                "Codex desktop Chromium component CRX cache",
                ItemStatus::Active,
                false,
            ),
            (
                codex_app_cache.clone(),
                ScanCategory::Cache,
                "Codex macOS 系统应用缓存",
                "Codex macOS Caches",
                ItemStatus::Active,
                false,
            ),
            (
                ctx.home_dir.join("Library/Caches/com.openai.sky.app"),
                ScanCategory::Cache,
                "OpenAI Sky / Codex 桌面伴侣缓存",
                "OpenAI Sky / Codex companion app cache",
                ItemStatus::Active,
                false,
            ),
            (
                codex_dir_cache.clone(),
                ScanCategory::Cache,
                "Codex macOS 桌面缓存",
                "Codex macOS desktop Caches",
                ItemStatus::Active,
                false,
            ),
            (
                codex_logs.clone(),
                ScanCategory::Log,
                "Codex macOS 系统运行日志",
                "Codex macOS Library logs",
                ItemStatus::Active,
                false,
            ),
            (
                codex_runtimes.clone(),
                ScanCategory::Snapshot,
                "Codex 运行时容器镜像缓存 (~/.cache/codex-runtimes)",
                "Codex runtime bundle cache",
                ItemStatus::Cold,
                true,
            ),
        ] {
            if subitems {
                push_subitems_or_dir(
                    &mut items,
                    cache,
                    "codex",
                    &dir,
                    category,
                    lang.tr(zh, en),
                    status,
                    true,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            } else {
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "codex",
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
        }

        for dir in platform_support_dirs(ctx, "Codex") {
            if dir != codex_support {
                push_desktop_cache_dirs_cached(
                    &mut items,
                    cache,
                    "codex",
                    &dir,
                    "Codex",
                    "Codex",
                    exempt_hours,
                    now_ms,
                    lang,
                );
            }
        }
        for dir in platform_cache_dirs(ctx, "Codex") {
            if dir != codex_dir_cache {
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "codex",
                    &dir,
                    ScanCategory::Cache,
                    lang.tr("Codex 桌面缓存", "Codex desktop cache"),
                    ItemStatus::Active,
                    true,
                    exempt_hours,
                    now_ms,
                    lang,
                );
            }
        }
        for dir in platform_log_dirs(ctx, "Codex") {
            if dir != codex_logs {
                push_dir_item_cached(
                    &mut items,
                    cache,
                    "codex",
                    &dir,
                    ScanCategory::Log,
                    lang.tr("Codex 系统运行日志", "Codex system logs"),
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
            agent: "codex".to_string(),
            items,
            total_bytes,
            disk_usage_bytes,
            scanned_at: now_ms,
        }
    }
}
