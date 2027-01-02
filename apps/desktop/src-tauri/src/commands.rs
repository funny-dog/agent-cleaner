use cleaner_core::config::{
    add_ignored_agent, add_ignored_path, load_config, remove_ignored_agent, remove_ignored_path,
    save_config as core_save_config, CleanerConfig,
};
use cleaner_core::doctor::{fix_doctor_issues, run_all_doctors};
use cleaner_core::get_overview_streaming;
use cleaner_core::mcp_auditor::{audit_mcp as core_audit_mcp, kill_orphan_process};
use cleaner_core::scanner::{clean as core_clean, scan_all_streaming as core_scan_all_streaming};
use cleaner_core::trash::{
    delete_backup as core_delete_backup, list_backups as core_list_backups, list_batches,
    prune_backups as core_prune_backups, prune_trash as core_prune_trash, purge_all, purge_batch,
    restore_backup as core_restore_backup, restore_batch,
};
use cleaner_core::types::{
    BackupEntry, BackupRestoreReport, CleanOptions, CleanRecommendation, CleanReport,
    CleanerContext, DoctorFixReport, DoctorReport, KillProcessResult, Language, McpAuditReport,
    OverviewReport, PruneBackupsReport, PruneTrashReport, RestoreReport, ScanOptions, ScanProgress,
    ScanResult, ScanStreamEvent, TrashManifest,
};
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};

use crate::tray::{open_dashboard_window, update_tray_menu, update_tray_summary};

pub const SCAN_PROGRESS_EVENT: &str = "cleaner://scan-progress";
pub const SCAN_STREAM_EVENT: &str = "cleaner://scan-stream";
pub const OVERVIEW_UPDATED_EVENT: &str = "cleaner://overview-updated";
pub const CONFIG_UPDATED_EVENT: &str = "cleaner://config-updated";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheKey {
    pub exempt_hours: u64,
    pub lang: Language,
    pub cold_threshold_days: u64,
    pub ignored_agents: Vec<String>,
    pub ignored_paths: Vec<String>,
    pub agent_filter: Option<Vec<String>>,
}

#[derive(Default)]
pub struct OverviewCacheState {
    pub epoch: u64,
    pub entry: Option<(CacheKey, OverviewReport)>,
}

#[derive(Default)]
pub struct OverviewCache(pub Mutex<OverviewCacheState>);

impl OverviewCache {
    pub fn bump_epoch(&self) -> u64 {
        if let Ok(mut guard) = self.0.lock() {
            guard.epoch = guard.epoch.wrapping_add(1);
            guard.epoch
        } else {
            0
        }
    }

    pub fn invalidate(&self) {
        if let Ok(mut guard) = self.0.lock() {
            guard.epoch = guard.epoch.wrapping_add(1);
            guard.entry = None;
        }
    }

    pub fn get_if_matching(&self, key: &CacheKey) -> Option<OverviewReport> {
        if key.agent_filter.is_some() {
            return None;
        }
        let guard = self.0.lock().ok()?;
        let (cached_key, cached_report) = guard.entry.as_ref()?;
        if cached_key == key {
            Some(cached_report.clone())
        } else {
            None
        }
    }

    /// Store an unfiltered overview only if no newer scan or mutation occurred since `expected_epoch`.
    pub fn store_if_current(
        &self,
        expected_epoch: u64,
        key: CacheKey,
        report: OverviewReport,
    ) -> bool {
        if key.agent_filter.is_some() {
            return false;
        }
        if let Ok(mut guard) = self.0.lock() {
            if guard.epoch == expected_epoch {
                guard.entry = Some((key, report));
                return true;
            }
        }
        false
    }

    /// Bump epoch (invalidating any in-flight scan) and mutate the cached unfiltered overview in place.
    pub fn mutate_unfiltered<F>(&self, f: F) -> Option<OverviewReport>
    where
        F: FnOnce(&mut OverviewReport),
    {
        let mut guard = self.0.lock().ok()?;
        guard.epoch = guard.epoch.wrapping_add(1);
        if let Some((key, ov)) = guard.entry.as_mut() {
            if key.agent_filter.is_none() {
                f(ov);
                return Some(ov.clone());
            }
        }
        None
    }
}

#[derive(Default)]
pub struct ScanProgressInner {
    pub active_scan_id: u64,
    pub cancel_flag: Option<Arc<AtomicBool>>,
    pub progress: Option<ScanProgress>,
    pub stream: Option<ScanStreamEvent>,
}

#[derive(Default)]
pub struct ScanProgressState(pub Mutex<ScanProgressInner>);

fn ctx() -> CleanerContext {
    CleanerContext::default()
}

pub fn invalidate_overview_cache(cache: &OverviewCache) {
    cache.invalidate();
}

fn normalize_agent_filter(filter: Option<&[String]>) -> Option<Vec<String>> {
    let mut normalized: Vec<String> = filter?
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if normalized.is_empty() {
        return None;
    }
    normalized.sort();
    normalized.dedup();
    Some(normalized)
}

fn cache_key_from_config(
    cfg: &CleanerConfig,
    exempt_hours: u64,
    lang: Language,
    agent_filter: Option<Vec<String>>,
) -> CacheKey {
    CacheKey {
        exempt_hours,
        lang,
        cold_threshold_days: cfg.cold_threshold_days,
        ignored_agents: cfg.ignored_agents.clone(),
        ignored_paths: cfg.ignored_paths.clone(),
        agent_filter,
    }
}

pub fn effective_scan_options(
    ctx: &CleanerContext,
    options: Option<ScanOptions>,
) -> (ScanOptions, CacheKey) {
    let cfg = load_config(ctx);
    let mut opts = options.unwrap_or_default();
    let exempt_hours = opts.exempt_hours.unwrap_or(cfg.exempt_hours);
    let lang = opts.lang.unwrap_or(cfg.lang);
    let agent_filter = normalize_agent_filter(opts.agent_filter.as_deref());
    opts.exempt_hours = Some(exempt_hours);
    opts.lang = Some(lang);
    opts.agent_filter = agent_filter.clone();
    let key = cache_key_from_config(&cfg, exempt_hours, lang, agent_filter);
    (opts, key)
}

fn recompute_summary(report: &mut OverviewReport) {
    report.summary.total_disk_usage_bytes = report.agents.iter().map(|a| a.disk_usage_bytes).sum();
    report.summary.total_reclaimable_bytes = report.agents.iter().map(|a| a.total_bytes).sum();
    report.summary.recommended_bytes = report
        .agents
        .iter()
        .flat_map(|a| &a.items)
        .filter(|i| i.recommendation == CleanRecommendation::Recommended)
        .map(|i| i.size_bytes)
        .sum();
    report.summary.orphan_mcp_count = report.mcp.orphan_processes.len();
    report.summary.doctor_issue_count = report.doctors.iter().map(|d| d.issues.len()).sum();
}

fn apply_clean_to_overview(
    report: &mut OverviewReport,
    clean_report: &CleanReport,
    actual_trash_batch_count: Option<usize>,
) {
    let succeeded_ids: HashSet<&str> = clean_report
        .items
        .iter()
        .filter(|item| {
            !clean_report
                .errors
                .iter()
                .any(|e| e == &item.path || e.starts_with(&format!("{}:", item.path)))
        })
        .map(|item| item.id.as_str())
        .collect();

    if !succeeded_ids.is_empty() {
        for agent in &mut report.agents {
            let mut removed_bytes = 0u64;
            agent.items.retain(|item| {
                if succeeded_ids.contains(item.id.as_str()) {
                    removed_bytes = removed_bytes.saturating_add(item.size_bytes);
                    false
                } else {
                    true
                }
            });
            agent.total_bytes = agent.total_bytes.saturating_sub(removed_bytes);
            agent.disk_usage_bytes = agent.disk_usage_bytes.saturating_sub(removed_bytes);
        }
        recompute_summary(report);
    }

    if let Some(count) = actual_trash_batch_count {
        report.summary.trash_batch_count = count;
    } else if clean_report.batch_id.is_some() {
        report.summary.trash_batch_count += 1;
    }
}

fn begin_progress_scan(app: &AppHandle) -> (u64, Arc<AtomicBool>) {
    let cancel_flag = Arc::new(AtomicBool::new(false));
    if let Ok(mut guard) = app.state::<ScanProgressState>().0.lock() {
        if let Some(prev_cancel) = guard.cancel_flag.take() {
            prev_cancel.store(true, Ordering::Relaxed);
        }
        guard.active_scan_id = guard.active_scan_id.wrapping_add(1);
        guard.cancel_flag = Some(Arc::clone(&cancel_flag));
        guard.progress = None;
        guard.stream = None;
        (guard.active_scan_id, cancel_flag)
    } else {
        (0, cancel_flag)
    }
}

fn emit_progress(app: &AppHandle, scan_id: u64, progress: &ScanProgress) {
    let is_active = if let Ok(mut guard) = app.state::<ScanProgressState>().0.lock() {
        if guard.active_scan_id == scan_id {
            guard.progress = Some(progress.clone());
            true
        } else {
            false
        }
    } else {
        false
    };
    if is_active {
        let _ = app.emit(SCAN_PROGRESS_EVENT, progress);
    }
}

fn emit_stream(app: &AppHandle, scan_id: u64, event: &ScanStreamEvent) {
    let is_active = if let Ok(mut guard) = app.state::<ScanProgressState>().0.lock() {
        if guard.active_scan_id == scan_id {
            guard.stream = Some(event.clone());
            true
        } else {
            false
        }
    } else {
        false
    };
    if is_active {
        let _ = app.emit(SCAN_STREAM_EVENT, event);
    }
}

fn clear_progress(app: &AppHandle, scan_id: u64) {
    if let Ok(mut guard) = app.state::<ScanProgressState>().0.lock() {
        if guard.active_scan_id == scan_id {
            guard.progress = None;
            guard.stream = None;
            guard.cancel_flag = None;
        }
    }
}

pub async fn refresh_overview_from_config(
    app: &AppHandle,
    emit_progress_events: bool,
) -> Result<(CleanerConfig, OverviewReport), String> {
    let scan_epoch = app.state::<OverviewCache>().bump_epoch();
    let (scan_id, cancel_flag) = if emit_progress_events {
        let (id, flag) = begin_progress_scan(app);
        (Some(id), flag)
    } else {
        (None, Arc::new(AtomicBool::new(false)))
    };
    let app_for_progress = app.clone();
    let app_for_stream = app.clone();
    let cancel_for_scan = Arc::clone(&cancel_flag);
    let (cfg, report) = tokio::task::spawn_blocking(move || {
        let context = ctx();
        let cfg = load_config(&context);
        let opts = ScanOptions {
            exempt_hours: Some(cfg.exempt_hours),
            agent_filter: None,
            lang: Some(cfg.lang),
        };
        let mut overview = get_overview_streaming(
            &context,
            &opts,
            scan_id.unwrap_or(0),
            cancel_for_scan,
            |progress| {
                if let Some(id) = scan_id {
                    emit_progress(&app_for_progress, id, &progress);
                }
            },
            |event| {
                if let Some(id) = scan_id {
                    emit_stream(&app_for_stream, id, &event);
                }
            },
        );
        if cfg.auto_prune_trash {
            if let Ok(pruned) = core_prune_trash(
                &context,
                cfg.trash_max_age_days,
                cfg.trash_max_size_mb,
                None,
            ) {
                if pruned.pruned_batches > 0 {
                    overview.summary.trash_batch_count = list_batches(&context).len();
                }
            }
        }
        (cfg, overview)
    })
    .await
    .map_err(|e| e.to_string())?;

    if let Some(id) = scan_id {
        clear_progress(app, id);
    }

    let key = cache_key_from_config(&cfg, cfg.exempt_hours, cfg.lang, None);
    if app
        .state::<OverviewCache>()
        .store_if_current(scan_epoch, key, report.clone())
    {
        update_tray_summary(
            app,
            report.summary.total_reclaimable_bytes,
            report.summary.orphan_mcp_count,
        );
        let _ = app.emit(OVERVIEW_UPDATED_EVENT, &report);
    }

    Ok((cfg, report))
}

#[tauri::command]
#[specta::specta]
pub async fn get_overview(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    options: Option<ScanOptions>,
    force: Option<bool>,
) -> Result<OverviewReport, String> {
    let force_refresh = force.unwrap_or(false);
    let (opts, cache_key) = effective_scan_options(&ctx(), options);
    let is_unfiltered = cache_key.agent_filter.is_none();

    if !force_refresh && is_unfiltered {
        if let Some(cached_report) = cache.get_if_matching(&cache_key) {
            update_tray_summary(
                &app,
                cached_report.summary.total_reclaimable_bytes,
                cached_report.summary.orphan_mcp_count,
            );
            return Ok(cached_report);
        }
    }

    let scan_epoch = if is_unfiltered {
        Some(cache.bump_epoch())
    } else {
        None
    };
    let (scan_id, cancel_flag) = begin_progress_scan(&app);
    let app_for_progress = app.clone();
    let app_for_stream = app.clone();
    let report = tokio::task::spawn_blocking(move || {
        get_overview_streaming(
            &ctx(),
            &opts,
            scan_id,
            cancel_flag,
            |progress| {
                emit_progress(&app_for_progress, scan_id, &progress);
            },
            |event| {
                emit_stream(&app_for_stream, scan_id, &event);
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?;

    clear_progress(&app, scan_id);

    if let Some(epoch) = scan_epoch {
        if cache.store_if_current(epoch, cache_key, report.clone()) {
            update_tray_summary(
                &app,
                report.summary.total_reclaimable_bytes,
                report.summary.orphan_mcp_count,
            );
            let _ = app.emit(OVERVIEW_UPDATED_EVENT, &report);
        }
    }
    Ok(report)
}

#[tauri::command]
#[specta::specta]
pub fn get_scan_progress(
    progress: tauri::State<'_, ScanProgressState>,
) -> Result<Option<ScanProgress>, String> {
    progress
        .0
        .lock()
        .map(|g| g.progress.clone())
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub fn get_scan_stream(
    progress: tauri::State<'_, ScanProgressState>,
) -> Result<Option<ScanStreamEvent>, String> {
    progress
        .0
        .lock()
        .map(|g| g.stream.clone())
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn scan(app: AppHandle, options: Option<ScanOptions>) -> Result<Vec<ScanResult>, String> {
    let (opts, _) = effective_scan_options(&ctx(), options);
    let (scan_id, cancel_flag) = begin_progress_scan(&app);
    let app_for_progress = app.clone();
    let app_for_stream = app.clone();
    let res = tokio::task::spawn_blocking(move || {
        core_scan_all_streaming(
            &ctx(),
            &opts,
            scan_id,
            cancel_flag,
            |progress| {
                emit_progress(&app_for_progress, scan_id, &progress);
            },
            |event| {
                emit_stream(&app_for_stream, scan_id, &event);
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?;
    clear_progress(&app, scan_id);
    Ok(res)
}

#[tauri::command]
#[specta::specta]
pub async fn clean(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    options: CleanOptions,
) -> Result<CleanReport, String> {
    let (report, actual_trash_count) = tokio::task::spawn_blocking(move || {
        let context = ctx();
        let report = core_clean(&context, &options).map_err(|e| e.to_string())?;
        let count = if !report.dry_run {
            Some(list_batches(&context).len())
        } else {
            None
        };
        Ok::<_, String>((report, count))
    })
    .await
    .map_err(|e| e.to_string())??;

    if !report.dry_run {
        if let Some(ov) = cache.mutate_unfiltered(|ov| {
            apply_clean_to_overview(ov, &report, actual_trash_count);
        }) {
            update_tray_summary(
                &app,
                ov.summary.total_reclaimable_bytes,
                ov.summary.orphan_mcp_count,
            );
            let _ = app.emit(OVERVIEW_UPDATED_EVENT, &ov);
        }
    }

    Ok(report)
}

#[tauri::command]
#[specta::specta]
pub async fn list_trash() -> Result<Vec<TrashManifest>, String> {
    tokio::task::spawn_blocking(move || list_batches(&ctx()))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn restore_trash_batch(
    cache: tauri::State<'_, OverviewCache>,
    batch_id: String,
) -> Result<RestoreReport, String> {
    let res = tokio::task::spawn_blocking(move || restore_batch(&ctx(), &batch_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if res.restored > 0 {
        invalidate_overview_cache(&cache);
    }
    Ok(res)
}

#[tauri::command]
#[specta::specta]
pub async fn purge_trash_batch(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    batch_id: String,
) -> Result<(), String> {
    let remaining = tokio::task::spawn_blocking(move || {
        let context = ctx();
        purge_batch(&context, &batch_id).map_err(|e| e.to_string())?;
        Ok::<_, String>(list_batches(&context).len())
    })
    .await
    .map_err(|e| e.to_string())??;
    if let Some(ov) = cache.mutate_unfiltered(|ov| {
        ov.summary.trash_batch_count = remaining;
    }) {
        let _ = app.emit(OVERVIEW_UPDATED_EVENT, &ov);
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn purge_all_trash(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
) -> Result<u32, String> {
    let count = tokio::task::spawn_blocking(move || purge_all(&ctx()))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if let Some(ov) = cache.mutate_unfiltered(|ov| {
        ov.summary.trash_batch_count = 0;
    }) {
        let _ = app.emit(OVERVIEW_UPDATED_EVENT, &ov);
    }
    Ok(count as u32)
}

#[tauri::command]
#[specta::specta]
pub async fn prune_trash(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    max_age_days: Option<u32>,
    max_size_mb: Option<u32>,
) -> Result<PruneTrashReport, String> {
    let (report, remaining) = tokio::task::spawn_blocking(move || {
        let context = ctx();
        let cfg = load_config(&context);
        let age = max_age_days
            .map(u64::from)
            .unwrap_or(cfg.trash_max_age_days);
        let size = max_size_mb.map(u64::from).unwrap_or(cfg.trash_max_size_mb);
        let report = core_prune_trash(&context, age, size, None).map_err(|e| e.to_string())?;
        let remaining = list_batches(&context).len();
        Ok::<_, String>((report, remaining))
    })
    .await
    .map_err(|e| e.to_string())??;

    if let Some(ov) = cache.mutate_unfiltered(|ov| {
        ov.summary.trash_batch_count = remaining;
    }) {
        let _ = app.emit(OVERVIEW_UPDATED_EVENT, &ov);
    }
    Ok(report)
}

#[tauri::command]
#[specta::specta]
pub async fn run_doctor() -> Result<Vec<DoctorReport>, String> {
    tokio::task::spawn_blocking(move || run_all_doctors(&ctx()))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn fix_doctors(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    issue_ids: Option<Vec<String>>,
) -> Result<DoctorFixReport, String> {
    let res = tokio::task::spawn_blocking(move || fix_doctor_issues(&ctx(), issue_ids.as_deref()))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if let Some(ov) = cache.mutate_unfiltered(|ov| {
        ov.doctors = res.reports.clone();
        recompute_summary(ov);
    }) {
        let _ = app.emit(OVERVIEW_UPDATED_EVENT, &ov);
    }
    Ok(res)
}

#[tauri::command]
#[specta::specta]
pub async fn list_backups() -> Result<Vec<BackupEntry>, String> {
    tokio::task::spawn_blocking(move || core_list_backups(&ctx()))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn restore_backup(
    cache: tauri::State<'_, OverviewCache>,
    backup_id: String,
) -> Result<BackupRestoreReport, String> {
    let res = tokio::task::spawn_blocking(move || core_restore_backup(&ctx(), &backup_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if res.restored {
        invalidate_overview_cache(&cache);
    }
    Ok(res)
}

#[tauri::command]
#[specta::specta]
pub async fn delete_backup(backup_id: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || core_delete_backup(&ctx(), &backup_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn prune_backups(keep_count: Option<u32>) -> Result<PruneBackupsReport, String> {
    tokio::task::spawn_blocking(move || {
        let context = ctx();
        let cfg = load_config(&context);
        let keep = keep_count.unwrap_or(cfg.backup_max_count) as usize;
        core_prune_backups(&context, keep)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn get_config() -> Result<CleanerConfig, String> {
    tokio::task::spawn_blocking(move || load_config(&ctx()))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn save_config(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    config: CleanerConfig,
) -> Result<CleanerConfig, String> {
    let (prev_lang, saved) = tokio::task::spawn_blocking(move || {
        let context = ctx();
        let prev_lang = load_config(&context).lang;
        core_save_config(&context, &config).map_err(|e| e.to_string())?;
        Ok::<_, String>((prev_lang, load_config(&context)))
    })
    .await
    .map_err(|e| e.to_string())??;

    invalidate_overview_cache(&cache);
    if saved.lang != prev_lang {
        update_tray_menu(&app, saved.lang);
    }
    let _ = app.emit(CONFIG_UPDATED_EVENT, &saved);
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
pub async fn ignore_path(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    pattern: String,
) -> Result<CleanerConfig, String> {
    let saved = tokio::task::spawn_blocking(move || add_ignored_path(&ctx(), &pattern))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    invalidate_overview_cache(&cache);
    let _ = app.emit(CONFIG_UPDATED_EVENT, &saved);
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
pub async fn unignore_path(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    pattern: String,
) -> Result<CleanerConfig, String> {
    let saved = tokio::task::spawn_blocking(move || remove_ignored_path(&ctx(), &pattern))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    invalidate_overview_cache(&cache);
    let _ = app.emit(CONFIG_UPDATED_EVENT, &saved);
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
pub async fn ignore_agent(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    agent: String,
) -> Result<CleanerConfig, String> {
    let saved = tokio::task::spawn_blocking(move || add_ignored_agent(&ctx(), &agent))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    invalidate_overview_cache(&cache);
    let _ = app.emit(CONFIG_UPDATED_EVENT, &saved);
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
pub async fn unignore_agent(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    agent: String,
) -> Result<CleanerConfig, String> {
    let saved = tokio::task::spawn_blocking(move || remove_ignored_agent(&ctx(), &agent))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    invalidate_overview_cache(&cache);
    let _ = app.emit(CONFIG_UPDATED_EVENT, &saved);
    Ok(saved)
}

#[tauri::command]
#[specta::specta]
pub async fn audit_mcp() -> Result<McpAuditReport, String> {
    tokio::task::spawn_blocking(move || core_audit_mcp(&ctx()))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn kill_orphan_mcp(
    app: AppHandle,
    cache: tauri::State<'_, OverviewCache>,
    pid: u32,
) -> Result<KillProcessResult, String> {
    let res = tokio::task::spawn_blocking(move || kill_orphan_process(pid))
        .await
        .map_err(|e| e.to_string())?;
    if res.success {
        if let Some(ov) = cache.mutate_unfiltered(|ov| {
            ov.mcp.orphan_processes.retain(|p| p.pid != pid);
            recompute_summary(ov);
        }) {
            update_tray_summary(
                &app,
                ov.summary.total_reclaimable_bytes,
                ov.summary.orphan_mcp_count,
            );
            let _ = app.emit(OVERVIEW_UPDATED_EVENT, &ov);
        }
    }
    Ok(res)
}

#[tauri::command]
#[specta::specta]
pub fn set_tray_language(app: AppHandle, lang: Language) -> Result<(), String> {
    update_tray_menu(&app, lang);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn open_dashboard(app: AppHandle) -> Result<(), String> {
    open_dashboard_window(&app).map_err(|e| e.to_string())
}

#[tauri::command]
#[specta::specta]
pub async fn hide_tray_window(app: AppHandle) -> Result<(), String> {
    if let Some(win) = app.get_webview_window("tray") {
        let _ = win.hide();
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn reveal_in_file_manager(path: String) -> Result<(), String> {
    let trimmed = path.trim().to_string();
    if trimmed.is_empty() {
        return Err("Empty path".to_string());
    }
    tokio::task::spawn_blocking(move || reveal_path_native(Path::new(&trimmed)))
        .await
        .map_err(|e| e.to_string())?
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn format_windows_explorer_select_arg(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Empty path".to_string());
    }
    if trimmed.chars().any(|c| c == '"' || c.is_control()) {
        return Err("Invalid path characters".to_string());
    }
    let normalized = trimmed.replace('/', "\\");
    let stripped = if let Some(rest) = normalized
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| normalized.strip_prefix(r"\\?\unc\"))
    {
        format!(r"\\{rest}")
    } else if let Some(rest) = normalized.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        normalized
    };

    let bytes = stripped.as_bytes();
    let is_drive_root = bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && stripped[2..].chars().all(|c| c == '\\');
    if is_drive_root {
        return Ok(format!("{}:\\", bytes[0] as char));
    }

    let cleaned = stripped.trim_end_matches('\\');
    if cleaned.is_empty() {
        return Err("Invalid path".to_string());
    }
    Ok(format!("/select,\"{cleaned}\""))
}

fn reveal_path_native(target: &Path) -> Result<(), String> {
    let resolved = if target.is_relative() {
        std::env::current_dir()
            .map(|cwd| cwd.join(target))
            .unwrap_or_else(|_| target.to_path_buf())
    } else {
        target.to_path_buf()
    };
    if resolved.symlink_metadata().is_err() {
        return Err(format!("Path does not exist: {}", resolved.display()));
    }

    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg("-R")
            .arg(&resolved)
            .spawn()
            .map_err(|e| format!("Failed to open Finder: {e}"))?;
        Ok(())
    }

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        let arg = format_windows_explorer_select_arg(&resolved.to_string_lossy())?;
        std::process::Command::new("explorer")
            .raw_arg(arg)
            .spawn()
            .map_err(|e| format!("Failed to open Explorer: {e}"))?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let open_target = if resolved.is_dir() {
            resolved.as_path()
        } else {
            resolved.parent().unwrap_or(resolved.as_path())
        };
        std::process::Command::new("xdg-open")
            .arg(open_target)
            .spawn()
            .map_err(|e| format!("Failed to open file manager: {e}"))?;
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct DiskSpace {
    #[specta(type = f64)]
    pub total_bytes: u64,
    #[specta(type = f64)]
    pub available_bytes: u64,
}

fn normalize_mount_cmp(raw: &str) -> String {
    let stripped = raw
        .strip_prefix(r"\\?\UNC\")
        .map(|r| format!("//{r}"))
        .or_else(|| raw.strip_prefix(r"\\?\").map(|r| r.to_string()))
        .unwrap_or_else(|| raw.to_string());
    let slashes = stripped.replace('\\', "/");
    let trimmed = slashes.trim_end_matches('/');
    if trimmed.is_empty() && slashes.starts_with('/') {
        "/".to_string()
    } else {
        trimmed.to_string()
    }
}

fn path_matches_mount(home: &Path, mount: &Path) -> bool {
    if home.starts_with(mount) {
        return true;
    }
    let home_norm = normalize_mount_cmp(&home.to_string_lossy());
    let mount_norm = normalize_mount_cmp(&mount.to_string_lossy());
    if mount_norm.is_empty() {
        return false;
    }
    let is_win_drive = |s: &str| {
        let b = s.as_bytes();
        b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
    };
    let case_insensitive = cfg!(windows) || is_win_drive(&home_norm) || is_win_drive(&mount_norm);
    let (h, m) = if case_insensitive {
        (
            home_norm.to_ascii_lowercase(),
            mount_norm.to_ascii_lowercase(),
        )
    } else {
        (home_norm, mount_norm)
    };
    if m == "/" {
        return h.starts_with('/');
    }
    h == m || h.starts_with(&format!("{m}/"))
}

/// Disk space of the volume that holds the user's home directory.
#[tauri::command]
#[specta::specta]
pub fn get_disk_space() -> Result<DiskSpace, String> {
    let home = CleanerContext::default().home_dir;
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .list()
        .iter()
        .filter(|d| path_matches_mount(&home, d.mount_point()))
        .max_by_key(|d| d.mount_point().as_os_str().len())
        .map(|d| DiskSpace {
            total_bytes: d.total_space(),
            available_bytes: d.available_space(),
        })
        .ok_or_else(|| "disk not found".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn reports_sane_disk_space() {
        let d = get_disk_space().expect("disk space");
        assert!(d.total_bytes > 0);
        assert!(d.available_bytes <= d.total_bytes);
    }

    #[test]
    fn path_matches_mount_handles_unix_and_windows_drives() {
        assert!(path_matches_mount(
            Path::new("/Users/alice"),
            Path::new("/")
        ));
        assert!(path_matches_mount(
            Path::new("/Volumes/Data/Users/alice"),
            Path::new("/Volumes/Data")
        ));
        assert!(!path_matches_mount(
            Path::new("/Users/alice"),
            Path::new("/Volumes/Data")
        ));
        assert!(path_matches_mount(
            Path::new(r"C:\Users\Alice"),
            Path::new(r"c:\")
        ));
        assert!(path_matches_mount(
            Path::new(r"\\?\C:\Users\Alice"),
            Path::new(r"C:\")
        ));
        assert!(!path_matches_mount(
            Path::new(r"D:\Users\Alice"),
            Path::new(r"C:\")
        ));
    }

    #[test]
    fn effective_scan_options_inherits_config_toml_defaults() {
        let tmp = TempDir::new().unwrap();
        let ctx = CleanerContext::with_home(tmp.path().to_path_buf());
        let cfg = CleanerConfig {
            exempt_hours: 72,
            cold_threshold_days: 30,
            lang: Language::En,
            ignored_agents: vec!["ollama".into()],
            ignored_paths: vec!["~/vip".into()],
            ..CleanerConfig::default()
        };
        core_save_config(&ctx, &cfg).unwrap();

        let (opts, key) = effective_scan_options(&ctx, None);
        assert_eq!(opts.exempt_hours, Some(72));
        assert_eq!(opts.lang, Some(Language::En));
        assert_eq!(
            key,
            CacheKey {
                exempt_hours: 72,
                lang: Language::En,
                cold_threshold_days: 30,
                ignored_agents: vec!["ollama".into()],
                ignored_paths: vec!["~/vip".into()],
                agent_filter: None,
            }
        );

        let override_opts = ScanOptions {
            exempt_hours: Some(12),
            agent_filter: Some(vec!["Codex".into(), "claude".into(), "codex".into()]),
            lang: Some(Language::Zh),
        };
        let (opts2, key2) = effective_scan_options(&ctx, Some(override_opts));
        assert_eq!(opts2.exempt_hours, Some(12));
        assert_eq!(opts2.lang, Some(Language::Zh));
        assert_eq!(
            opts2.agent_filter,
            Some(vec!["claude".to_string(), "codex".to_string()])
        );
        assert_eq!(
            key2,
            CacheKey {
                exempt_hours: 12,
                lang: Language::Zh,
                cold_threshold_days: 30,
                ignored_agents: vec!["ollama".into()],
                ignored_paths: vec!["~/vip".into()],
                agent_filter: Some(vec!["claude".to_string(), "codex".to_string()]),
            }
        );
    }

    #[test]
    fn overview_cache_prevents_stale_scan_overwrite_and_filtered_pollution() {
        let cache = OverviewCache::default();
        let empty_report = || OverviewReport {
            summary: cleaner_core::types::OverviewSummary {
                total_disk_usage_bytes: 0,
                total_reclaimable_bytes: 0,
                recommended_bytes: 0,
                orphan_mcp_count: 0,
                doctor_issue_count: 0,
                trash_batch_count: 0,
                scanned_at: 0,
            },
            agents: Vec::new(),
            mcp: McpAuditReport {
                entries: Vec::new(),
                dead_links: Vec::new(),
                duplicates: Vec::new(),
                conflicts: Vec::new(),
                orphan_processes: Vec::new(),
                cold_caches: Vec::new(),
            },
            doctors: Vec::new(),
        };
        let unfiltered_key = CacheKey {
            exempt_hours: 24,
            lang: Language::Zh,
            cold_threshold_days: 14,
            ignored_agents: Vec::new(),
            ignored_paths: Vec::new(),
            agent_filter: None,
        };
        let filtered_key = CacheKey {
            agent_filter: Some(vec!["claude".into()]),
            ..unfiltered_key.clone()
        };

        // Start scan A, then invalidate (simulating save_config / clean while A is in flight).
        let epoch_a = cache.bump_epoch();
        cache.invalidate();
        assert!(!cache.store_if_current(epoch_a, unfiltered_key.clone(), empty_report()));
        assert!(cache.get_if_matching(&unfiltered_key).is_none());

        // Start scan B and store while current.
        let epoch_b = cache.bump_epoch();
        let mut report_b = empty_report();
        report_b.summary.trash_batch_count = 3;
        assert!(cache.store_if_current(epoch_b, unfiltered_key.clone(), report_b));
        assert_eq!(
            cache
                .get_if_matching(&unfiltered_key)
                .unwrap()
                .summary
                .trash_batch_count,
            3
        );

        // Filtered query must never overwrite unfiltered cache.
        let epoch_c = cache.bump_epoch();
        assert!(!cache.store_if_current(epoch_c, filtered_key.clone(), empty_report()));
        assert!(cache.get_if_matching(&filtered_key).is_none());
        assert_eq!(
            cache
                .get_if_matching(&unfiltered_key)
                .unwrap()
                .summary
                .trash_batch_count,
            3
        );

        // Mutation bumps epoch so a concurrent scan started before mutation cannot revert it.
        let epoch_d = cache.bump_epoch();
        let mutated = cache
            .mutate_unfiltered(|ov| {
                ov.summary.trash_batch_count = 0;
            })
            .unwrap();
        assert_eq!(mutated.summary.trash_batch_count, 0);
        let mut stale_report = empty_report();
        stale_report.summary.trash_batch_count = 99;
        assert!(!cache.store_if_current(epoch_d, unfiltered_key.clone(), stale_report));
        assert_eq!(
            cache
                .get_if_matching(&unfiltered_key)
                .unwrap()
                .summary
                .trash_batch_count,
            0
        );
    }

    #[test]
    fn reveal_path_native_rejects_missing_path() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("does-not-exist-agent-cleaner");
        assert!(reveal_path_native(&missing).is_err());
    }

    #[test]
    fn format_windows_explorer_select_arg_handles_prefixes_spaces_and_roots() {
        assert_eq!(
            format_windows_explorer_select_arg(r"C:\Users\Alice\My Folder\cache.bin").unwrap(),
            r#"/select,"C:\Users\Alice\My Folder\cache.bin""#
        );
        assert_eq!(
            format_windows_explorer_select_arg("C:/Users/Alice/foo,bar/dir/").unwrap(),
            r#"/select,"C:\Users\Alice\foo,bar\dir""#
        );
        assert_eq!(
            format_windows_explorer_select_arg(r"\\?\C:\Users\Alice\cache\").unwrap(),
            r#"/select,"C:\Users\Alice\cache""#
        );
        assert_eq!(
            format_windows_explorer_select_arg(r"\\?\UNC\server\share\logs\").unwrap(),
            r#"/select,"\\server\share\logs""#
        );
        assert_eq!(format_windows_explorer_select_arg(r"C:\").unwrap(), r"C:\");
        assert_eq!(
            format_windows_explorer_select_arg(r"\\?\C:\").unwrap(),
            r"C:\"
        );
        assert!(format_windows_explorer_select_arg(r#"C:\Users\"bad""#).is_err());
        assert!(format_windows_explorer_select_arg("C:\\Users\\bad\npath").is_err());
        assert!(format_windows_explorer_select_arg("C:\\Users\\bad\tpath").is_err());
        assert!(format_windows_explorer_select_arg("   ").is_err());
    }
}
