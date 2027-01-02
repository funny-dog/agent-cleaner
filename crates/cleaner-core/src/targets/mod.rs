pub mod claude;
pub mod codex;
pub mod cold_cache;
pub mod discovery;
pub mod dsh;
pub mod ecosystem;
pub mod opencode;

use crate::fs_safe::{
    is_os_metadata_name, is_same_or_descendant, normalized_path_depth, DirSizeCache,
};
use crate::recommendation::make_item;
use crate::types::{CleanerContext, ItemStatus, Language, ScanCategory, ScanItem, ScanResult};
use std::cmp::Reverse;
use std::fs;
use std::path::{Path, PathBuf};

pub trait AgentTarget: Send + Sync {
    fn id(&self) -> &'static str;
    fn claimed_dirs(&self, _ctx: &CleanerContext) -> Vec<PathBuf> {
        Vec::new()
    }
    /// Whether this target's `claimed_dirs` can be pre-indexed in the shared work-stealing pool
    /// before `scan_with_cache` runs. Targets that inspect directory `atime` first (like
    /// `ColdCacheTarget`) return `false` to avoid disturbing Linux `relatime`.
    fn supports_parallel_preindex(&self) -> bool {
        true
    }
    fn scan(&self, ctx: &CleanerContext, exempt_hours: u64, lang: Language) -> ScanResult {
        let mut cache = DirSizeCache::new();
        if self.supports_parallel_preindex() {
            let roots = self.claimed_dirs(ctx);
            cache.index_roots(&roots);
        }
        self.scan_with_cache(ctx, exempt_hours, lang, &mut cache)
    }
    fn scan_with_cache(
        &self,
        ctx: &CleanerContext,
        exempt_hours: u64,
        lang: Language,
        cache: &mut DirSizeCache,
    ) -> ScanResult;
}

fn is_os_metadata_noise(name: &str) -> bool {
    is_os_metadata_name(name)
}

/// Remove any `ScanItem` whose path is identical to or strictly nested inside another `ScanItem`
/// in the same list, ensuring `total_bytes` and `clean()` never double-count nested paths.
pub(crate) fn deduplicate_nested_items(items: Vec<ScanItem>) -> Vec<ScanItem> {
    if items.len() <= 1 {
        return items;
    }
    let mut indexed: Vec<(usize, usize, ScanItem)> = items
        .into_iter()
        .enumerate()
        .map(|(orig_idx, item)| {
            let depth = normalized_path_depth(Path::new(&item.path));
            (depth, orig_idx, item)
        })
        .collect();
    indexed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

    let mut kept: Vec<(usize, ScanItem)> = Vec::with_capacity(indexed.len());
    for (_, orig_idx, item) in indexed {
        let cand_path = Path::new(&item.path);
        if kept
            .iter()
            .any(|(_, existing)| is_same_or_descendant(cand_path, Path::new(&existing.path)))
        {
            continue;
        }
        kept.push((orig_idx, item));
    }
    kept.sort_by_key(|(orig_idx, _)| *orig_idx);
    kept.into_iter().map(|(_, item)| item).collect()
}

/// Shared helper: add a directory (or file) as a `ScanItem` using a single-pass `DirSizeCache`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_dir_item_cached(
    items: &mut Vec<ScanItem>,
    cache: &mut DirSizeCache,
    agent: &str,
    dir: &Path,
    category: ScanCategory,
    description: &str,
    status: ItemStatus,
    require_non_empty: bool,
    exempt_hours: u64,
    now_ms: u64,
    lang: Language,
) {
    if !dir.exists() {
        return;
    }
    let size_bytes = cache.entry_size(dir);
    if require_non_empty && size_bytes == 0 {
        return;
    }
    let mtime_ms = cache.effective_mtime_ms(dir, now_ms);
    items.push(make_item(
        agent,
        category,
        dir.to_string_lossy().to_string(),
        size_bytes,
        mtime_ms,
        description,
        status,
        exempt_hours,
        now_ms,
        lang,
    ));
}

/// Sub-item level scanner for high-frequency bloated container directories (archives, projects,
/// snapshots, file-history, sessions, etc.).
///
/// When the directory contains 2+ non-empty immediate children (ignoring OS metadata files like
/// `.DS_Store`), each child is emitted as an independent `ScanItem` with its own size and
/// effective modification time. This prevents a single recently modified active session from
/// marking an entire multi-GB archive/projects/snapshots directory as `Exempt`, and prevents
/// cleaning older entries from wiping active sessions.
///
/// When the directory has 0 or 1 meaningful child, falls back to emitting the directory itself
/// so single-entry directories stay concise and preserve backward compatibility.
#[allow(clippy::too_many_arguments)]
pub(crate) fn push_subitems_or_dir(
    items: &mut Vec<ScanItem>,
    cache: &mut DirSizeCache,
    agent: &str,
    dir: &Path,
    category: ScanCategory,
    description: &str,
    status: ItemStatus,
    require_non_empty: bool,
    exempt_hours: u64,
    now_ms: u64,
    lang: Language,
) {
    if !dir.exists() {
        return;
    }
    if !dir.is_dir() {
        push_dir_item_cached(
            items,
            cache,
            agent,
            dir,
            category,
            description,
            status,
            require_non_empty,
            exempt_hours,
            now_ms,
            lang,
        );
        return;
    }

    let Ok(entries) = fs::read_dir(dir) else {
        push_dir_item_cached(
            items,
            cache,
            agent,
            dir,
            category,
            description,
            status,
            require_non_empty,
            exempt_hours,
            now_ms,
            lang,
        );
        return;
    };

    let mut total_meaningful_entries = 0usize;
    let mut children: Vec<(PathBuf, String, u64, u64)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if is_os_metadata_noise(&name) {
            continue;
        }
        total_meaningful_entries += 1;
        let path = entry.path();
        let size = cache.entry_size(&path);
        if size == 0 {
            continue;
        }
        let mtime = cache.effective_mtime_ms(&path, now_ms);
        children.push((path, name, size, mtime));
    }

    if total_meaningful_entries <= 1 {
        push_dir_item_cached(
            items,
            cache,
            agent,
            dir,
            category,
            description,
            status,
            require_non_empty,
            exempt_hours,
            now_ms,
            lang,
        );
        return;
    }

    children.sort_by(|a, b| Reverse(a.2).cmp(&Reverse(b.2)).then_with(|| a.0.cmp(&b.0)));

    for (child_path, child_name, child_size, child_mtime) in children {
        let child_desc = format!("{description}: {child_name}");
        items.push(make_item(
            agent,
            category.clone(),
            child_path.to_string_lossy().to_string(),
            child_size,
            child_mtime,
            child_desc,
            status.clone(),
            exempt_hours,
            now_ms,
            lang,
        ));
    }
}

pub(crate) const DESKTOP_CACHE_SUBDIRS: &[(&str, ScanCategory, &str, &str)] = &[
    (
        "Cache",
        ScanCategory::Cache,
        "桌面端 HTTP 缓存",
        "desktop HTTP cache",
    ),
    (
        "Cache.noindex",
        ScanCategory::Cache,
        "桌面端 HTTP 缓存 (Cache.noindex)",
        "desktop HTTP cache (Cache.noindex)",
    ),
    (
        "Code Cache",
        ScanCategory::Cache,
        "桌面端 JS 字节码缓存",
        "desktop JS code cache",
    ),
    (
        "GPUCache",
        ScanCategory::Cache,
        "桌面端 GPU 缓存",
        "desktop GPU cache",
    ),
    (
        "CachedData",
        ScanCategory::Cache,
        "桌面端扩展编译缓存",
        "desktop CachedData",
    ),
    (
        "GraphiteDawnCache",
        ScanCategory::Cache,
        "桌面端 GraphiteDawn 图形缓存",
        "desktop GraphiteDawn cache",
    ),
    (
        "DawnWebGPUCache",
        ScanCategory::Cache,
        "桌面端 DawnWebGPU 图形缓存",
        "desktop DawnWebGPU cache",
    ),
    (
        "DawnGraphiteCache",
        ScanCategory::Cache,
        "桌面端 DawnGraphite 图形缓存",
        "desktop DawnGraphite cache",
    ),
    (
        "Shared Dictionary",
        ScanCategory::Cache,
        "桌面端 HTTP 压缩字典缓存",
        "desktop HTTP shared dictionary cache",
    ),
    (
        "Service Worker/CacheStorage",
        ScanCategory::Cache,
        "桌面端 Service Worker 缓存",
        "desktop Service Worker cache",
    ),
    (
        "Crashpad",
        ScanCategory::Log,
        "桌面端崩溃转储日志",
        "desktop crashpad logs",
    ),
    (
        "logs",
        ScanCategory::Log,
        "桌面端运行日志",
        "desktop runtime logs",
    ),
];

/// Strictly cache-only subdirectories safe to scan inside Chromium `Default/` or `Partitions/<id>/`
/// profiles (never touches Local Storage, Session Storage, IndexedDB, Cookies, or Login Data).
pub(crate) const PARTITION_SAFE_CACHE_SUBDIRS: &[(&str, &str, &str)] = &[
    ("Cache", "HTTP 缓存", "HTTP cache"),
    ("Cache.noindex", "HTTP 缓存", "HTTP cache"),
    ("Code Cache", "JS 字节码缓存", "JS code cache"),
    ("GPUCache", "GPU 缓存", "GPU cache"),
    (
        "GraphiteDawnCache",
        "GraphiteDawn 图形缓存",
        "GraphiteDawn cache",
    ),
    ("DawnWebGPUCache", "DawnWebGPU 图形缓存", "DawnWebGPU cache"),
    (
        "DawnGraphiteCache",
        "DawnGraphite 图形缓存",
        "DawnGraphite cache",
    ),
    (
        "Shared Dictionary",
        "HTTP 压缩字典缓存",
        "HTTP shared dictionary cache",
    ),
    (
        "Service Worker/CacheStorage",
        "Service Worker 缓存",
        "Service Worker cache",
    ),
];

/// Collect safe cache subdirectories inside `<support_dir>/Default/` and `<support_dir>/Partitions/<name>/`.
pub(crate) fn collect_partition_cache_dirs(
    support_dir: &Path,
) -> Vec<(PathBuf, String, &'static str, &'static str)> {
    let mut out = Vec::new();
    let default_dir = support_dir.join("Default");
    if default_dir.is_dir() {
        for &(sub, zh_kind, en_kind) in PARTITION_SAFE_CACHE_SUBDIRS {
            let p = default_dir.join(sub);
            if p.exists() {
                out.push((p, "Default".to_string(), zh_kind, en_kind));
            }
        }
        // Also scan nested `Default/Partitions/<part>/` if present (e.g. Codex Chromium shell)
        let nested_parts = default_dir.join("Partitions");
        if let Ok(entries) = fs::read_dir(&nested_parts) {
            for entry in entries.flatten() {
                let part_dir = entry.path();
                if !part_dir.is_dir() || entry.file_type().map(|t| t.is_symlink()).unwrap_or(false)
                {
                    continue;
                }
                let part_name = entry.file_name().to_string_lossy().to_string();
                for &(sub, zh_kind, en_kind) in PARTITION_SAFE_CACHE_SUBDIRS {
                    let p = part_dir.join(sub);
                    if p.exists() {
                        out.push((p, format!("Default/{part_name}"), zh_kind, en_kind));
                    }
                }
            }
        }
    }

    let partitions_dir = support_dir.join("Partitions");
    if let Ok(entries) = fs::read_dir(&partitions_dir) {
        for entry in entries.flatten() {
            let part_dir = entry.path();
            if !part_dir.is_dir() || entry.file_type().map(|t| t.is_symlink()).unwrap_or(false) {
                continue;
            }
            let part_name = entry.file_name().to_string_lossy().to_string();
            for &(sub, zh_kind, en_kind) in PARTITION_SAFE_CACHE_SUBDIRS {
                let p = part_dir.join(sub);
                if p.exists() {
                    out.push((p, part_name.clone(), zh_kind, en_kind));
                }
            }
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn push_desktop_cache_dirs_cached(
    items: &mut Vec<ScanItem>,
    cache: &mut DirSizeCache,
    agent: &str,
    support_dir: &Path,
    zh_app: &str,
    en_app: &str,
    exempt_hours: u64,
    now_ms: u64,
    lang: Language,
) {
    for (sub, cat, zh_kind, en_kind) in DESKTOP_CACHE_SUBDIRS {
        let desc = match lang {
            Language::Zh => format!("{zh_app} {zh_kind}"),
            Language::En => format!("{en_app} {en_kind}"),
        };
        push_dir_item_cached(
            items,
            cache,
            agent,
            &support_dir.join(sub),
            cat.clone(),
            &desc,
            ItemStatus::Active,
            true,
            exempt_hours,
            now_ms,
            lang,
        );
    }
    for (path, part_label, zh_kind, en_kind) in collect_partition_cache_dirs(support_dir) {
        let desc = match lang {
            Language::Zh => format!("{zh_app} 分区 ({part_label}) {zh_kind}"),
            Language::En => format!("{en_app} partition ({part_label}) {en_kind}"),
        };
        push_dir_item_cached(
            items,
            cache,
            agent,
            &path,
            ScanCategory::Cache,
            &desc,
            ItemStatus::Active,
            true,
            exempt_hours,
            now_ms,
            lang,
        );
    }
}

fn push_unique_path(out: &mut Vec<PathBuf>, p: PathBuf) {
    if !out.contains(&p) {
        out.push(p);
    }
}

/// Resolve cross-platform application support/config directories for desktop AI tools
/// (`Library/Application Support/<App>` on macOS, `AppData/Roaming` & `AppData/Local` on Windows,
/// `.config` & `.local/share` on Linux).
pub(crate) fn platform_support_dirs(ctx: &CleanerContext, app_name: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    push_unique_path(
        &mut dirs,
        ctx.home_dir
            .join("Library/Application Support")
            .join(app_name),
    );
    push_unique_path(
        &mut dirs,
        ctx.home_dir.join("AppData/Roaming").join(app_name),
    );
    push_unique_path(&mut dirs, ctx.home_dir.join("AppData/Local").join(app_name));
    push_unique_path(&mut dirs, ctx.home_dir.join(".config").join(app_name));
    push_unique_path(&mut dirs, ctx.home_dir.join(".local/share").join(app_name));
    let lower = app_name.to_ascii_lowercase().replace(' ', "-");
    if lower != app_name {
        push_unique_path(&mut dirs, ctx.home_dir.join(".config").join(&lower));
        push_unique_path(&mut dirs, ctx.home_dir.join(".local/share").join(&lower));
    }
    dirs
}

/// Resolve cross-platform cache directories (`Library/Caches/<App>`, `AppData/Local/<App>/Cache`, `.cache/<app>`).
pub(crate) fn platform_cache_dirs(ctx: &CleanerContext, app_name: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    push_unique_path(
        &mut dirs,
        ctx.home_dir.join("Library/Caches").join(app_name),
    );
    push_unique_path(
        &mut dirs,
        ctx.home_dir
            .join("AppData/Local")
            .join(app_name)
            .join("Cache"),
    );
    push_unique_path(&mut dirs, ctx.home_dir.join(".cache").join(app_name));
    let lower = app_name.to_ascii_lowercase().replace(' ', "-");
    if lower != app_name {
        push_unique_path(&mut dirs, ctx.home_dir.join(".cache").join(&lower));
    }
    dirs
}

/// Resolve cross-platform log directories (`Library/Logs/<App>`, `AppData/Local/<App>/logs`, `.local/state/<app>/logs`).
pub(crate) fn platform_log_dirs(ctx: &CleanerContext, app_name: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    push_unique_path(&mut dirs, ctx.home_dir.join("Library/Logs").join(app_name));
    push_unique_path(
        &mut dirs,
        ctx.home_dir
            .join("AppData/Local")
            .join(app_name)
            .join("logs"),
    );
    push_unique_path(
        &mut dirs,
        ctx.home_dir
            .join(".local/state")
            .join(app_name)
            .join("logs"),
    );
    let lower = app_name.to_ascii_lowercase().replace(' ', "-");
    if lower != app_name {
        push_unique_path(
            &mut dirs,
            ctx.home_dir.join(".local/state").join(&lower).join("logs"),
        );
    }
    dirs
}

pub fn all_targets() -> Vec<Box<dyn AgentTarget>> {
    vec![
        Box::new(claude::ClaudeTarget),
        Box::new(opencode::OpenCodeTarget),
        Box::new(codex::CodexTarget),
        Box::new(dsh::DshTarget),
        Box::new(ecosystem::GeminiTarget),
        Box::new(ecosystem::WorkbuddyTarget),
        Box::new(ecosystem::QoderTarget),
        Box::new(ecosystem::KimiTarget),
        Box::new(ecosystem::KiroTarget),
        Box::new(ecosystem::OllamaTarget),
        Box::new(ecosystem::AiderTarget),
        Box::new(ecosystem::CursorTarget),
        Box::new(ecosystem::WindsurfTarget),
        Box::new(ecosystem::TraeTarget),
        Box::new(ecosystem::CodeBuddyTarget),
        Box::new(ecosystem::ZCodeTarget),
        Box::new(ecosystem::DevinTarget),
        Box::new(ecosystem::ContinueTarget),
        Box::new(ecosystem::CopilotTarget),
        Box::new(ecosystem::ZedTarget),
        Box::new(cold_cache::ColdCacheTarget),
    ]
}
