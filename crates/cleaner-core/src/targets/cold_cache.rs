use super::AgentTarget;
use crate::fs_safe::{safe_atime_ms, DirSizeCache};
use crate::recommendation::make_item;
use crate::types::{
    CleanerContext, ColdCacheEntry, ItemStatus, Language, ScanCategory, ScanItem, ScanResult,
};
use std::fs;
use std::path::{Path, PathBuf};

pub const COLD_THRESHOLD_DAYS: u64 = crate::config::DEFAULT_COLD_THRESHOLD_DAYS;
const MS_PER_DAY: u64 = 86_400_000;

pub struct ColdCacheTarget;

pub(crate) struct ColdCacheFinding {
    pub source: String,
    pub path: PathBuf,
    pub size_bytes: u64,
    pub age_days: u64,
}

fn is_uv_bucket_dir(name: &str) -> bool {
    let Some((_, ver)) = name.rsplit_once("-v") else {
        return false;
    };
    !ver.is_empty() && ver.bytes().all(|b| b.is_ascii_digit())
}

fn maybe_push_cold_entry(
    path: &Path,
    source: &str,
    _label: String,
    cache: &mut DirSizeCache,
    out: &mut Vec<ColdCacheFinding>,
    now_ms: u64,
    threshold_days: u64,
) {
    let atime_ms = safe_atime_ms(path, now_ms);
    let age_days = now_ms.saturating_sub(atime_ms) / MS_PER_DAY;
    if age_days >= threshold_days {
        let size_bytes = cache.entry_size(path);
        if size_bytes > 0 {
            out.push(ColdCacheFinding {
                source: source.to_string(),
                path: path.to_path_buf(),
                size_bytes,
                age_days,
            });
        }
    }
}

fn scan_flat_cold_dir(
    dir: &Path,
    source: &str,
    cache: &mut DirSizeCache,
    out: &mut Vec<ColdCacheFinding>,
    now_ms: u64,
    threshold_days: u64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".DS_Store" {
            continue;
        }
        maybe_push_cold_entry(
            &entry.path(),
            source,
            name,
            cache,
            out,
            now_ms,
            threshold_days,
        );
    }
}

fn scan_uv_cold_dir(
    uv_dir: &Path,
    cache: &mut DirSizeCache,
    out: &mut Vec<ColdCacheFinding>,
    tmp_out: Option<&mut Vec<(PathBuf, String, u64, u64)>>,
    now_ms: u64,
    threshold_days: u64,
) {
    let Ok(entries) = fs::read_dir(uv_dir) else {
        return;
    };
    let mut tmp_out = tmp_out;
    for entry in entries.flatten() {
        let full_path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".DS_Store" || name == ".gitignore" || name == ".lock" || name == "CACHEDIR.TAG"
        {
            continue;
        }
        if name.starts_with(".tmp") {
            if let Some(ref mut tmps) = tmp_out {
                let size = cache.entry_size(&full_path);
                if size > 0 {
                    let mtime_ms = cache.effective_mtime_ms(&full_path, now_ms);
                    tmps.push((full_path, name, size, mtime_ms));
                }
            }
            continue;
        }

        let is_real_dir = entry
            .file_type()
            .map(|ft| ft.is_dir() && !ft.is_symlink())
            .unwrap_or(false);
        if is_real_dir && is_uv_bucket_dir(&name) {
            if let Ok(bucket_entries) = fs::read_dir(&full_path) {
                for sub in bucket_entries.flatten() {
                    let sub_name = sub.file_name().to_string_lossy().to_string();
                    if sub_name == ".DS_Store" {
                        continue;
                    }
                    maybe_push_cold_entry(
                        &sub.path(),
                        "uv",
                        format!("{name}/{sub_name}"),
                        cache,
                        out,
                        now_ms,
                        threshold_days,
                    );
                }
            }
        } else {
            maybe_push_cold_entry(&full_path, "uv", name, cache, out, now_ms, threshold_days);
        }
    }
}

fn scan_puppeteer_cold_dir(
    dir: &Path,
    cache: &mut DirSizeCache,
    out: &mut Vec<ColdCacheFinding>,
    now_ms: u64,
    threshold_days: u64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let full_path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".DS_Store" {
            continue;
        }
        let is_real_dir = entry
            .file_type()
            .map(|ft| ft.is_dir() && !ft.is_symlink())
            .unwrap_or(false);
        if is_real_dir {
            let mut has_children = false;
            if let Ok(sub_entries) = fs::read_dir(&full_path) {
                for sub in sub_entries.flatten() {
                    let sub_name = sub.file_name().to_string_lossy().to_string();
                    if sub_name == ".DS_Store" {
                        continue;
                    }
                    has_children = true;
                    maybe_push_cold_entry(
                        &sub.path(),
                        "puppeteer",
                        format!("{name}/{sub_name}"),
                        cache,
                        out,
                        now_ms,
                        threshold_days,
                    );
                }
            }
            if !has_children {
                maybe_push_cold_entry(
                    &full_path,
                    "puppeteer",
                    name,
                    cache,
                    out,
                    now_ms,
                    threshold_days,
                );
            }
        } else {
            maybe_push_cold_entry(
                &full_path,
                "puppeteer",
                name,
                cache,
                out,
                now_ms,
                threshold_days,
            );
        }
    }
}

pub(crate) fn collect_cold_caches(ctx: &CleanerContext) -> Vec<ColdCacheEntry> {
    let now = ctx.now();
    let threshold_days = crate::config::load_config(ctx).cold_threshold_days;
    let mut cache = DirSizeCache::new();
    let mut findings = Vec::new();
    scan_flat_cold_dir(
        &ctx.home_dir.join(".npm/_npx"),
        "npm/_npx",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_uv_cold_dir(
        &ctx.home_dir.join(".cache/uv"),
        &mut cache,
        &mut findings,
        None,
        now,
        threshold_days,
    );
    scan_flat_cold_dir(
        &ctx.home_dir.join("Library/Caches/pnpm/dlx"),
        "pnpm/dlx",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_flat_cold_dir(
        &ctx.home_dir.join(".cache/pnpm/dlx"),
        "pnpm/dlx",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_puppeteer_cold_dir(
        &ctx.home_dir.join(".cache/puppeteer"),
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_flat_cold_dir(
        &ctx.home_dir.join("Library/Caches/ms-playwright"),
        "ms-playwright",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_flat_cold_dir(
        &ctx.home_dir.join(".cache/ms-playwright"),
        "ms-playwright",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_flat_cold_dir(
        &ctx.home_dir.join("AppData/Local/ms-playwright"),
        "ms-playwright",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_flat_cold_dir(
        &ctx.home_dir.join("AppData/Local/pnpm/dlx"),
        "pnpm/dlx",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_flat_cold_dir(
        &ctx.home_dir.join("AppData/Local/npm-cache/_npx"),
        "npm/_npx",
        &mut cache,
        &mut findings,
        now,
        threshold_days,
    );
    scan_uv_cold_dir(
        &ctx.home_dir.join("AppData/Local/uv/cache"),
        &mut cache,
        &mut findings,
        None,
        now,
        threshold_days,
    );

    findings
        .into_iter()
        .map(|f| ColdCacheEntry {
            source: f.source,
            path: f.path.to_string_lossy().to_string(),
            size_bytes: f.size_bytes,
            last_access_days: f.age_days,
        })
        .collect()
}

pub(crate) struct ColdCandidate {
    pub source: String,
    pub label: String,
    pub path: PathBuf,
    pub atime_ms: u64,
    pub age_days: u64,
}

/// Snapshot of cold-cache candidate paths + `atime` timestamps captured BEFORE recursive directory
/// traversal so Linux `relatime` is never disturbed while allowing full parallel work-stealing
/// size indexing afterwards.
pub(crate) struct ColdCacheSnapshot {
    pub usage_dirs: Vec<PathBuf>,
    pub cold_candidates: Vec<ColdCandidate>,
    pub uv_tmp_candidates: Vec<(PathBuf, String)>,
    pub now_ms: u64,
}

fn collect_flat_cold_candidates(
    dir: &Path,
    source: &str,
    out: &mut Vec<ColdCandidate>,
    now_ms: u64,
    threshold_days: u64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".DS_Store" {
            continue;
        }
        let path = entry.path();
        let atime_ms = safe_atime_ms(&path, now_ms);
        let age_days = now_ms.saturating_sub(atime_ms) / MS_PER_DAY;
        if age_days >= threshold_days {
            out.push(ColdCandidate {
                source: source.to_string(),
                label: name,
                path,
                atime_ms,
                age_days,
            });
        }
    }
}

fn collect_uv_cold_candidates(
    uv_dir: &Path,
    out: &mut Vec<ColdCandidate>,
    tmp_out: &mut Vec<(PathBuf, String)>,
    now_ms: u64,
    threshold_days: u64,
) {
    let Ok(entries) = fs::read_dir(uv_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let full_path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".DS_Store" || name == ".gitignore" || name == ".lock" || name == "CACHEDIR.TAG"
        {
            continue;
        }
        if name.starts_with(".tmp") {
            tmp_out.push((full_path, name));
            continue;
        }
        let is_real_dir = entry
            .file_type()
            .map(|ft| ft.is_dir() && !ft.is_symlink())
            .unwrap_or(false);
        if is_real_dir && is_uv_bucket_dir(&name) {
            if let Ok(bucket_entries) = fs::read_dir(&full_path) {
                for sub in bucket_entries.flatten() {
                    let sub_name = sub.file_name().to_string_lossy().to_string();
                    if sub_name == ".DS_Store" {
                        continue;
                    }
                    let sub_path = sub.path();
                    let atime_ms = safe_atime_ms(&sub_path, now_ms);
                    let age_days = now_ms.saturating_sub(atime_ms) / MS_PER_DAY;
                    if age_days >= threshold_days {
                        out.push(ColdCandidate {
                            source: "uv".to_string(),
                            label: format!("{name}/{sub_name}"),
                            path: sub_path,
                            atime_ms,
                            age_days,
                        });
                    }
                }
            }
        } else {
            let atime_ms = safe_atime_ms(&full_path, now_ms);
            let age_days = now_ms.saturating_sub(atime_ms) / MS_PER_DAY;
            if age_days >= threshold_days {
                out.push(ColdCandidate {
                    source: "uv".to_string(),
                    label: name,
                    path: full_path,
                    atime_ms,
                    age_days,
                });
            }
        }
    }
}

fn collect_puppeteer_cold_candidates(
    dir: &Path,
    out: &mut Vec<ColdCandidate>,
    now_ms: u64,
    threshold_days: u64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let full_path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".DS_Store" {
            continue;
        }
        let is_real_dir = entry
            .file_type()
            .map(|ft| ft.is_dir() && !ft.is_symlink())
            .unwrap_or(false);
        if is_real_dir {
            let mut has_children = false;
            if let Ok(sub_entries) = fs::read_dir(&full_path) {
                for sub in sub_entries.flatten() {
                    let sub_name = sub.file_name().to_string_lossy().to_string();
                    if sub_name == ".DS_Store" {
                        continue;
                    }
                    has_children = true;
                    let sub_path = sub.path();
                    let atime_ms = safe_atime_ms(&sub_path, now_ms);
                    let age_days = now_ms.saturating_sub(atime_ms) / MS_PER_DAY;
                    if age_days >= threshold_days {
                        out.push(ColdCandidate {
                            source: "puppeteer".to_string(),
                            label: format!("{name}/{sub_name}"),
                            path: sub_path,
                            atime_ms,
                            age_days,
                        });
                    }
                }
            }
            if !has_children {
                let atime_ms = safe_atime_ms(&full_path, now_ms);
                let age_days = now_ms.saturating_sub(atime_ms) / MS_PER_DAY;
                if age_days >= threshold_days {
                    out.push(ColdCandidate {
                        source: "puppeteer".to_string(),
                        label: name,
                        path: full_path,
                        atime_ms,
                        age_days,
                    });
                }
            }
        } else {
            let atime_ms = safe_atime_ms(&full_path, now_ms);
            let age_days = now_ms.saturating_sub(atime_ms) / MS_PER_DAY;
            if age_days >= threshold_days {
                out.push(ColdCandidate {
                    source: "puppeteer".to_string(),
                    label: name,
                    path: full_path,
                    atime_ms,
                    age_days,
                });
            }
        }
    }
}

impl ColdCacheSnapshot {
    pub(crate) fn capture(ctx: &CleanerContext) -> Self {
        let now_ms = ctx.now();
        let threshold_days = crate::config::load_config(ctx).cold_threshold_days;
        let usage_dirs = ColdCacheTarget.claimed_dirs(ctx);
        let mut cold_candidates = Vec::new();
        let mut uv_tmp_candidates = Vec::new();

        for (rel, source) in [
            (".npm/_npx", "npm/_npx"),
            ("AppData/Local/npm-cache/_npx", "npm/_npx"),
            ("Library/Caches/pnpm/dlx", "pnpm/dlx"),
            (".cache/pnpm/dlx", "pnpm/dlx"),
            ("AppData/Local/pnpm/dlx", "pnpm/dlx"),
            ("Library/Caches/ms-playwright", "ms-playwright"),
            (".cache/ms-playwright", "ms-playwright"),
            ("AppData/Local/ms-playwright", "ms-playwright"),
        ] {
            collect_flat_cold_candidates(
                &ctx.home_dir.join(rel),
                source,
                &mut cold_candidates,
                now_ms,
                threshold_days,
            );
        }
        collect_uv_cold_candidates(
            &ctx.home_dir.join(".cache/uv"),
            &mut cold_candidates,
            &mut uv_tmp_candidates,
            now_ms,
            threshold_days,
        );
        collect_uv_cold_candidates(
            &ctx.home_dir.join("AppData/Local/uv/cache"),
            &mut cold_candidates,
            &mut uv_tmp_candidates,
            now_ms,
            threshold_days,
        );
        collect_puppeteer_cold_candidates(
            &ctx.home_dir.join(".cache/puppeteer"),
            &mut cold_candidates,
            now_ms,
            threshold_days,
        );

        Self {
            usage_dirs,
            cold_candidates,
            uv_tmp_candidates,
            now_ms,
        }
    }

    pub(crate) fn finalize(
        self,
        cache: &mut DirSizeCache,
        exempt_hours: u64,
        lang: Language,
    ) -> ScanResult {
        let mut items: Vec<ScanItem> = Vec::new();
        for c in self.cold_candidates {
            let size_bytes = cache.entry_size(&c.path);
            if size_bytes == 0 {
                continue;
            }
            let desc = match lang {
                Language::Zh => {
                    format!("{} 冷缓存 ({} 天未访问): {}", c.source, c.age_days, c.label)
                }
                Language::En => format!(
                    "Cold {} cache ({}d unused): {}",
                    c.source, c.age_days, c.label
                ),
            };
            items.push(make_item(
                "pkg-cache",
                ScanCategory::ColdCache,
                c.path.to_string_lossy().to_string(),
                size_bytes,
                c.atime_ms,
                desc,
                ItemStatus::Cold,
                exempt_hours,
                self.now_ms,
                lang,
            ));
        }

        for (tmp_path, name) in self.uv_tmp_candidates {
            let size = cache.entry_size(&tmp_path);
            if size == 0 {
                continue;
            }
            let mtime_ms = cache.effective_mtime_ms(&tmp_path, self.now_ms);
            let desc = match lang {
                Language::Zh => format!("uv 安装中断残留临时目录: {name}"),
                Language::En => format!("Stale uv temporary directory: {name}"),
            };
            items.push(make_item(
                "pkg-cache",
                ScanCategory::Tmp,
                tmp_path.to_string_lossy().to_string(),
                size,
                mtime_ms,
                desc,
                ItemStatus::Orphan,
                exempt_hours,
                self.now_ms,
                lang,
            ));
        }

        let disk_usage_bytes = cache.total_usage_bytes(&self.usage_dirs);
        let total_bytes = items.iter().map(|i| i.size_bytes).sum();

        ScanResult {
            agent: "pkg-cache".to_string(),
            items,
            total_bytes,
            disk_usage_bytes,
            scanned_at: self.now_ms,
        }
    }
}

impl AgentTarget for ColdCacheTarget {
    fn id(&self) -> &'static str {
        "pkg-cache"
    }

    fn supports_parallel_preindex(&self) -> bool {
        false
    }

    fn claimed_dirs(&self, ctx: &CleanerContext) -> Vec<PathBuf> {
        vec![
            ctx.home_dir.join(".npm/_npx"),
            ctx.home_dir.join("AppData/Local/npm-cache/_npx"),
            ctx.home_dir.join(".cache/uv"),
            ctx.home_dir.join("AppData/Local/uv/cache"),
            ctx.home_dir.join("Library/Caches/pnpm/dlx"),
            ctx.home_dir.join(".cache/pnpm/dlx"),
            ctx.home_dir.join("AppData/Local/pnpm/dlx"),
            ctx.home_dir.join(".cache/puppeteer"),
            ctx.home_dir.join("Library/Caches/ms-playwright"),
            ctx.home_dir.join(".cache/ms-playwright"),
            ctx.home_dir.join("AppData/Local/ms-playwright"),
        ]
    }

    fn scan_with_cache(
        &self,
        ctx: &CleanerContext,
        exempt_hours: u64,
        lang: Language,
        cache: &mut DirSizeCache,
    ) -> ScanResult {
        let snapshot = ColdCacheSnapshot::capture(ctx);
        snapshot.finalize(cache, exempt_hours, lang)
    }
}
