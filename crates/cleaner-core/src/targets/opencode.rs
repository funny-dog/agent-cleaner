use super::{deduplicate_nested_items, push_dir_item_cached, push_subitems_or_dir, AgentTarget};
use crate::fs_safe::DirSizeCache;
use crate::types::{
    CleanRecommendation, CleanerContext, ItemStatus, Language, ScanCategory, ScanItem, ScanResult,
};
use std::path::PathBuf;

pub struct OpenCodeTarget;

impl AgentTarget for OpenCodeTarget {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn claimed_dirs(&self, ctx: &CleanerContext) -> Vec<PathBuf> {
        vec![
            ctx.home_dir.join(".opencode"),
            ctx.home_dir.join(".local/share/opencode"),
            ctx.home_dir.join(".config/opencode"),
            ctx.home_dir.join(".cache/opencode"),
            ctx.home_dir.join("AppData/Roaming/opencode"),
            ctx.home_dir.join("AppData/Local/opencode"),
        ]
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

        let dot_dir = ctx.home_dir.join(".opencode");
        let share_dir = ctx.home_dir.join(".local/share/opencode");
        let cache_dir = ctx.home_dir.join(".cache/opencode");
        let win_roaming_dir = ctx.home_dir.join("AppData/Roaming/opencode");
        let win_local_dir = ctx.home_dir.join("AppData/Local/opencode");
        let mut items: Vec<ScanItem> = Vec::new();

        for (dir, category, zh, en, subitems) in [
            (
                share_dir.join("snapshot"),
                ScanCategory::Snapshot,
                "OpenCode Shadow Git 快照仓库",
                "OpenCode shadow Git snapshots",
                true,
            ),
            (
                share_dir.join("storage"),
                ScanCategory::Archive,
                "OpenCode 历史会话与本地存储归档",
                "OpenCode historical sessions & local storage archive",
                true,
            ),
            (
                share_dir.join("log"),
                ScanCategory::Log,
                "OpenCode 运行日志",
                "OpenCode application logs",
                false,
            ),
            (
                share_dir.join("tool-output"),
                ScanCategory::Cache,
                "OpenCode 工具输出落盘缓存 (tool-output)",
                "OpenCode tool output disk cache",
                false,
            ),
            (
                share_dir.join("bin"),
                ScanCategory::Snapshot,
                "OpenCode 语言服务与工具二进制目录（删除后需重新下载）",
                "OpenCode language server & tool binaries (will re-download if removed)",
                false,
            ),
            (
                cache_dir.clone(),
                ScanCategory::Cache,
                "OpenCode XDG 缓存目录",
                "OpenCode XDG cache directory",
                false,
            ),
            (
                dot_dir.join("logs"),
                ScanCategory::Log,
                "OpenCode 本地运行日志",
                "OpenCode dotdir runtime logs",
                false,
            ),
            (
                dot_dir.join("cache"),
                ScanCategory::Cache,
                "OpenCode 本地缓存目录",
                "OpenCode dotdir cache",
                false,
            ),
            (
                dot_dir.join("tmp"),
                ScanCategory::Tmp,
                "OpenCode 临时文件目录",
                "OpenCode dotdir temporary files",
                false,
            ),
        ] {
            if subitems {
                push_subitems_or_dir(
                    &mut items,
                    cache,
                    "opencode",
                    &dir,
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
                    "opencode",
                    &dir,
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

        for win_root in [&win_roaming_dir, &win_local_dir] {
            for (sub, category, zh, en, subitems) in [
                (
                    "snapshot",
                    ScanCategory::Snapshot,
                    "OpenCode Shadow Git 快照仓库",
                    "OpenCode shadow Git snapshots",
                    true,
                ),
                (
                    "storage",
                    ScanCategory::Archive,
                    "OpenCode 历史会话与本地存储归档",
                    "OpenCode historical sessions & local storage archive",
                    true,
                ),
                (
                    "cache",
                    ScanCategory::Cache,
                    "OpenCode 本地缓存目录",
                    "OpenCode local cache",
                    false,
                ),
                (
                    "logs",
                    ScanCategory::Log,
                    "OpenCode 运行日志",
                    "OpenCode runtime logs",
                    false,
                ),
                (
                    "log",
                    ScanCategory::Log,
                    "OpenCode 运行日志",
                    "OpenCode application logs",
                    false,
                ),
                (
                    "tmp",
                    ScanCategory::Tmp,
                    "OpenCode 临时文件目录",
                    "OpenCode temporary files",
                    false,
                ),
            ] {
                if subitems {
                    push_subitems_or_dir(
                        &mut items,
                        cache,
                        "opencode",
                        &win_root.join(sub),
                        category,
                        lang.tr(zh, en),
                        ItemStatus::Active,
                        true,
                        exempt_hours,
                        now_ms,
                        lang,
                    );
                } else {
                    push_dir_item_cached(
                        &mut items,
                        cache,
                        "opencode",
                        &win_root.join(sub),
                        category,
                        lang.tr(zh, en),
                        ItemStatus::Active,
                        true,
                        exempt_hours,
                        now_ms,
                        lang,
                    );
                }
            }
        }

        for item in &mut items {
            if item.path.ends_with("/opencode/bin") || item.path.ends_with("\\opencode\\bin") {
                if item.recommendation == CleanRecommendation::Recommended {
                    item.recommendation = CleanRecommendation::Optional;
                }
                if item.recommendation == CleanRecommendation::Optional {
                    item.recommendation_reason = lang
                        .tr(
                            "OpenCode 下载的语言服务与工具二进制，清理后下次使用需重新下载",
                            "Downloaded OpenCode LSP/tool binaries; will be re-downloaded on next use",
                        )
                        .to_string();
                }
            }
        }

        let items = deduplicate_nested_items(items);
        let disk_usage_bytes = cache.total_usage_bytes(&usage_dirs);
        let total_bytes = items.iter().map(|i| i.size_bytes).sum();

        ScanResult {
            agent: "opencode".to_string(),
            items,
            total_bytes,
            disk_usage_bytes,
            scanned_at: now_ms,
        }
    }
}
