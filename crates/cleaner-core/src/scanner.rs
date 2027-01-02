use crate::config::{is_agent_ignored, is_path_ignored, load_config};
use crate::fs_safe::{deduplicate_nested_paths, DirSizeCache};
use crate::targets::cold_cache::ColdCacheSnapshot;
use crate::targets::discovery::{
    custom_target_claimed_dirs, custom_target_usage_roots_by_agent, plan_custom_targets,
    plan_unknown_agent_targets, PlannedCustomTarget, PlannedDiscoveredTarget,
};
use crate::targets::{all_targets, deduplicate_nested_items, AgentTarget};
use crate::trash;
use crate::types::{
    ActiveAgentProgress, CleanOptions, CleanRecommendation, CleanReport, CleanerContext, ScanItem,
    ScanOptions, ScanProgress, ScanResult, ScanStreamEvent, ScanStreamPhase,
};
use crate::work_stealing::{
    process_index_work_item, AgentIndexGroup, IndexWorkItem, WorkStealingPool,
    DEFAULT_SCAN_CONCURRENCY, DEFAULT_STREAM_INTERVAL_MS,
};
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn scan_all(ctx: &CleanerContext, options: &ScanOptions) -> Vec<ScanResult> {
    scan_all_with_progress(ctx, options, |_| {})
}

pub fn scan_all_with_progress<F>(
    ctx: &CleanerContext,
    options: &ScanOptions,
    on_progress: F,
) -> Vec<ScanResult>
where
    F: FnMut(ScanProgress) + Send,
{
    scan_all_streaming(
        ctx,
        options,
        0,
        Arc::new(AtomicBool::new(false)),
        on_progress,
        |_| {},
    )
}

enum PlannedTask {
    Builtin(Box<dyn AgentTarget>),
    ColdCache(ColdCacheSnapshot),
    Custom(PlannedCustomTarget),
    Discovered(PlannedDiscoveredTarget),
}

impl PlannedTask {
    fn agent_id(&self) -> String {
        match self {
            PlannedTask::Builtin(t) => t.id().to_string(),
            PlannedTask::ColdCache(_) => "pkg-cache".to_string(),
            PlannedTask::Custom(c) => c.agent_id.clone(),
            PlannedTask::Discovered(d) => d.agent_id.clone(),
        }
    }

    fn index_roots(&self, ctx: &CleanerContext) -> Vec<PathBuf> {
        match self {
            PlannedTask::Builtin(t) => t.claimed_dirs(ctx),
            PlannedTask::ColdCache(snap) => snap.usage_dirs.clone(),
            PlannedTask::Custom(c) => c.index_roots(),
            PlannedTask::Discovered(d) => d.roots(),
        }
    }

    fn finalize(
        self,
        ctx: &CleanerContext,
        exempt_hours: u64,
        lang: crate::types::Language,
        cache: &mut DirSizeCache,
    ) -> Option<ScanResult> {
        match self {
            PlannedTask::Builtin(t) => {
                let res = t.scan_with_cache(ctx, exempt_hours, lang, cache);
                if res.disk_usage_bytes > 0 || !res.items.is_empty() {
                    Some(res)
                } else {
                    None
                }
            }
            PlannedTask::ColdCache(snap) => {
                let res = snap.finalize(cache, exempt_hours, lang);
                if res.disk_usage_bytes > 0 || !res.items.is_empty() {
                    Some(res)
                } else {
                    None
                }
            }
            PlannedTask::Custom(c) => c.finalize_with_cache(ctx, exempt_hours, lang, cache),
            PlannedTask::Discovered(d) => d.finalize_with_cache(ctx, exempt_hours, lang, cache),
        }
    }
}

struct TaskMeta {
    agent_id: String,
    task: Mutex<Option<PlannedTask>>,
}

struct StreamState {
    scan_id: u64,
    sequence: u64,
    completed: usize,
    total: usize,
    current_agent: String,
    active_partials: HashMap<String, u64>,
    active_partial_total: u64,
    completed_disk_bytes: u64,
    completed_reclaimable_bytes: u64,
    completed_recommended_bytes: u64,
    max_reported_disk_bytes: u64,
    buffered_completed_agents: Vec<ScanResult>,
    has_emitted_first_data: bool,
    last_emit_at: Instant,
    is_emitting: bool,
    has_pending_emission: bool,
    finished: bool,
}

struct StreamCoordinator<FP, FS> {
    state: Mutex<StreamState>,
    interval: Duration,
    cancelled: Arc<AtomicBool>,
    on_progress: Mutex<FP>,
    on_stream: Mutex<FS>,
}

impl<FP, FS> StreamCoordinator<FP, FS>
where
    FP: FnMut(ScanProgress) + Send,
    FS: FnMut(ScanStreamEvent) + Send,
{
    fn new(
        scan_id: u64,
        total: usize,
        interval: Duration,
        cancelled: Arc<AtomicBool>,
        on_progress: FP,
        on_stream: FS,
    ) -> Self {
        Self {
            state: Mutex::new(StreamState {
                scan_id,
                sequence: 0,
                completed: 0,
                total,
                current_agent: String::new(),
                active_partials: HashMap::new(),
                active_partial_total: 0,
                completed_disk_bytes: 0,
                completed_reclaimable_bytes: 0,
                completed_recommended_bytes: 0,
                max_reported_disk_bytes: 0,
                buffered_completed_agents: Vec::new(),
                has_emitted_first_data: false,
                last_emit_at: Instant::now()
                    .checked_sub(interval)
                    .unwrap_or_else(Instant::now),
                is_emitting: false,
                has_pending_emission: false,
                finished: false,
            }),
            interval,
            cancelled,
            on_progress: Mutex::new(on_progress),
            on_stream: Mutex::new(on_stream),
        }
    }

    fn register_active(&self, agent: &str) {
        let mut st = self.state.lock().unwrap();
        st.active_partials.entry(agent.to_string()).or_insert(0);
    }

    fn emit_started(&self) {
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let payload = {
            let mut st = self.state.lock().unwrap();
            st.sequence = st.sequence.wrapping_add(1);
            let active_agents = Self::snapshot_active_agents(&st.active_partials);
            ScanStreamEvent {
                scan_id: st.scan_id,
                sequence: st.sequence,
                phase: ScanStreamPhase::Started,
                completed: 0,
                total: st.total,
                current_agent: String::new(),
                completed_agents: Vec::new(),
                active_agents,
                accumulated_disk_bytes: 0,
                accumulated_reclaimable_bytes: 0,
                accumulated_recommended_bytes: 0,
            }
        };
        if let Ok(mut cb) = self.on_stream.lock() {
            cb(payload);
        }
    }

    fn record_partial(&self, agent: &str, partial_bytes: u64) {
        if self.cancelled.load(Ordering::Relaxed) || partial_bytes == 0 {
            return;
        }
        let should_drain = {
            let mut st = self.state.lock().unwrap();
            if st.finished {
                return;
            }
            let Some(prev) = st.active_partials.get_mut(agent) else {
                return;
            };
            if partial_bytes <= *prev {
                return;
            }
            let diff = partial_bytes - *prev;
            *prev = partial_bytes;
            st.active_partial_total = st.active_partial_total.saturating_add(diff);
            st.current_agent = agent.to_string();
            st.has_pending_emission = true;
            !st.has_emitted_first_data || st.last_emit_at.elapsed() >= self.interval
        };
        if should_drain {
            self.drain_stream_emissions(false);
        }
    }

    fn record_agent_completed(&self, agent_id: &str, result: Option<ScanResult>) {
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        let (prog_payload, should_drain) = {
            let mut st = self.state.lock().unwrap();
            if let Some(old_partial) = st.active_partials.remove(agent_id) {
                st.active_partial_total = st.active_partial_total.saturating_sub(old_partial);
            }
            st.completed += 1;
            st.current_agent = agent_id.to_string();

            let mut stage_bytes = 0u64;
            if let Some(res) = result {
                stage_bytes = res.total_bytes;
                st.completed_disk_bytes =
                    st.completed_disk_bytes.saturating_add(res.disk_usage_bytes);
                st.completed_reclaimable_bytes = st
                    .completed_reclaimable_bytes
                    .saturating_add(res.total_bytes);
                let rec_bytes: u64 = res
                    .items
                    .iter()
                    .filter(|i| i.recommendation == CleanRecommendation::Recommended)
                    .map(|i| i.size_bytes)
                    .sum();
                st.completed_recommended_bytes =
                    st.completed_recommended_bytes.saturating_add(rec_bytes);
                st.buffered_completed_agents.push(res);
            }
            st.has_pending_emission = true;
            let ready = !st.has_emitted_first_data || st.last_emit_at.elapsed() >= self.interval;
            (
                ScanProgress {
                    completed: st.completed,
                    total: st.total,
                    agent: agent_id.to_string(),
                    current_bytes: stage_bytes,
                },
                ready,
            )
        };

        if let Ok(mut cb) = self.on_progress.lock() {
            cb(prog_payload);
        }
        if should_drain {
            self.drain_stream_emissions(false);
        }
    }

    fn emit_finished(&self, final_results: &[ScanResult]) {
        if self.cancelled.load(Ordering::Relaxed) {
            return;
        }
        // Flush any trailing buffered completions as the final `Finished` event with exact totals.
        let payload = {
            let mut st = self.state.lock().unwrap();
            st.finished = true;
            st.active_partials.clear();
            st.active_partial_total = 0;
            st.has_pending_emission = false;
            st.sequence = st.sequence.wrapping_add(1);
            let trailing = std::mem::take(&mut st.buffered_completed_agents);
            let total_disk: u64 = final_results.iter().map(|r| r.disk_usage_bytes).sum();
            let total_reclaim: u64 = final_results.iter().map(|r| r.total_bytes).sum();
            let total_rec: u64 = final_results
                .iter()
                .flat_map(|r| &r.items)
                .filter(|i| i.recommendation == CleanRecommendation::Recommended)
                .map(|i| i.size_bytes)
                .sum();
            ScanStreamEvent {
                scan_id: st.scan_id,
                sequence: st.sequence,
                phase: ScanStreamPhase::Finished,
                completed: st.total,
                total: st.total,
                current_agent: st.current_agent.clone(),
                completed_agents: trailing,
                active_agents: Vec::new(),
                accumulated_disk_bytes: total_disk,
                accumulated_reclaimable_bytes: total_reclaim,
                accumulated_recommended_bytes: total_rec,
            }
        };
        if let Ok(mut cb) = self.on_stream.lock() {
            cb(payload);
        }
    }

    fn snapshot_active_agents(active: &HashMap<String, u64>) -> Vec<ActiveAgentProgress> {
        let mut list: Vec<ActiveAgentProgress> = active
            .iter()
            .map(|(agent, &partial_bytes)| ActiveAgentProgress {
                agent: agent.clone(),
                partial_bytes,
            })
            .collect();
        list.sort_by(|a, b| {
            b.partial_bytes
                .cmp(&a.partial_bytes)
                .then_with(|| a.agent.cmp(&b.agent))
        });
        list
    }

    /// Serialized non-locking drain loop: guarantees monotonic `sequence` order and never holds
    /// the coordinator mutex while invoking external callbacks.
    fn drain_stream_emissions(&self, force: bool) {
        loop {
            let payload = {
                let mut st = self.state.lock().unwrap();
                if st.is_emitting
                    || st.finished
                    || self.cancelled.load(Ordering::Relaxed)
                    || !st.has_pending_emission
                {
                    return;
                }
                if !force && st.has_emitted_first_data && st.last_emit_at.elapsed() < self.interval
                {
                    return;
                }
                st.is_emitting = true;
                st.has_pending_emission = false;
                st.has_emitted_first_data = true;
                st.last_emit_at = Instant::now();
                st.sequence = st.sequence.wrapping_add(1);

                let completed_agents = std::mem::take(&mut st.buffered_completed_agents);
                let active_agents = Self::snapshot_active_agents(&st.active_partials);
                let live_disk = st.max_reported_disk_bytes.max(
                    st.completed_disk_bytes
                        .saturating_add(st.active_partial_total),
                );
                st.max_reported_disk_bytes = live_disk;

                ScanStreamEvent {
                    scan_id: st.scan_id,
                    sequence: st.sequence,
                    phase: ScanStreamPhase::Update,
                    completed: st.completed,
                    total: st.total,
                    current_agent: st.current_agent.clone(),
                    completed_agents,
                    active_agents,
                    accumulated_disk_bytes: live_disk,
                    accumulated_reclaimable_bytes: st.completed_reclaimable_bytes,
                    accumulated_recommended_bytes: st.completed_recommended_bytes,
                }
            };

            if !self.cancelled.load(Ordering::Relaxed) {
                if let Ok(mut cb) = self.on_stream.lock() {
                    cb(payload);
                }
            }

            let has_more = {
                let mut st = self.state.lock().unwrap();
                st.is_emitting = false;
                st.has_pending_emission
                    && !st.finished
                    && !self.cancelled.load(Ordering::Relaxed)
                    && (force || st.last_emit_at.elapsed() >= self.interval)
            };
            if !has_more {
                return;
            }
        }
    }
}

fn apply_ignored_paths(
    ctx: &CleanerContext,
    res: &mut ScanResult,
    ignored_paths: &[String],
    lang: crate::types::Language,
) {
    if ignored_paths.is_empty() {
        return;
    }
    let protected_reason = lang
        .tr(
            "命中用户忽略白名单，默认受保护",
            "Protected by user ignore list",
        )
        .to_string();
    for item in &mut res.items {
        if is_path_ignored(ctx, &item.path, ignored_paths) {
            item.recommendation = CleanRecommendation::Exempt;
            item.recommendation_reason = protected_reason.clone();
        }
    }
}

/// Unified streaming scanner powered by a shared 4-worker work-stealing pool and 140 ms
/// producer-side throttling. All built-in targets, custom targets, and heuristically discovered
/// unknown agents share the same bounded worker pool with shallow-end subtree stealing.
pub fn scan_all_streaming<FP, FS>(
    ctx: &CleanerContext,
    options: &ScanOptions,
    scan_id: u64,
    cancelled: Arc<AtomicBool>,
    on_progress: FP,
    on_stream: FS,
) -> Vec<ScanResult>
where
    FP: FnMut(ScanProgress) + Send,
    FS: FnMut(ScanStreamEvent) + Send,
{
    let cfg = load_config(ctx);
    let exempt_hours = options.exempt_hours.unwrap_or(cfg.exempt_hours);
    let lang = options.lang.unwrap_or(cfg.lang);
    let targets = all_targets();

    let mut builtin_usage_roots: HashMap<String, Vec<PathBuf>> = HashMap::new();
    let mut claimed_dirs: Vec<PathBuf> = Vec::new();
    for t in &targets {
        let dirs = t.claimed_dirs(ctx);
        claimed_dirs.extend(dirs.iter().cloned());
        builtin_usage_roots.insert(t.id().to_string(), dirs);
    }
    claimed_dirs.extend(custom_target_claimed_dirs(ctx));

    let has_explicit_filter = options.agent_filter.as_ref().is_some_and(|f| !f.is_empty());

    let mut planned: Vec<PlannedTask> = Vec::new();
    for target in targets {
        let keep = if has_explicit_filter {
            options
                .agent_filter
                .as_ref()
                .is_none_or(|f| f.iter().any(|a| a == target.id()))
        } else {
            !is_agent_ignored(target.id(), &cfg.ignored_agents)
        };
        if !keep {
            continue;
        }
        if !target.supports_parallel_preindex() && target.id() == "pkg-cache" {
            // Capture cold-cache atimes BEFORE recursive traversal so Linux relatime is preserved,
            // then index all `pkg-cache` directories inside the shared work-stealing pool!
            let snap = ColdCacheSnapshot::capture(ctx);
            planned.push(PlannedTask::ColdCache(snap));
        } else {
            planned.push(PlannedTask::Builtin(target));
        }
    }

    for custom in plan_custom_targets(ctx, lang, options.agent_filter.as_deref()) {
        if has_explicit_filter || !is_agent_ignored(&custom.agent_id, &cfg.ignored_agents) {
            planned.push(PlannedTask::Custom(custom));
        }
    }

    for disc in plan_unknown_agent_targets(ctx, &claimed_dirs, options.agent_filter.as_deref()) {
        if has_explicit_filter || !is_agent_ignored(&disc.agent_id, &cfg.ignored_agents) {
            planned.push(PlannedTask::Discovered(disc));
        }
    }

    let total_stages = planned.len();
    let stream_interval = Duration::from_millis(DEFAULT_STREAM_INTERVAL_MS);
    let coordinator = Arc::new(StreamCoordinator::new(
        scan_id,
        total_stages,
        stream_interval,
        Arc::clone(&cancelled),
        on_progress,
        on_stream,
    ));

    let raw_results: Arc<Mutex<Vec<ScanResult>>> = Arc::new(Mutex::new(Vec::new()));
    let ctx_owned = ctx.clone();
    let ignored_paths_owned = cfg.ignored_paths.clone();

    // Pre-split planned tasks into:
    //  - immediate tasks (0 existing real directories — finish instantaneously)
    //  - pooled tasks (1+ existing real directories — indexed via shared work-stealing pool)
    let mut immediate_tasks: Vec<PlannedTask> = Vec::new();
    let mut initial_work_items: Vec<IndexWorkItem<TaskMeta>> = Vec::new();

    for task in planned {
        let agent_id = task.agent_id();
        let dedup_roots = deduplicate_nested_paths(&task.index_roots(ctx));
        let existing_dirs: Vec<PathBuf> = dedup_roots
            .into_iter()
            .filter(|p| {
                fs::symlink_metadata(p)
                    .map(|m| m.is_dir() && !m.file_type().is_symlink())
                    .unwrap_or(false)
            })
            .collect();

        if existing_dirs.is_empty() {
            immediate_tasks.push(task);
        } else {
            coordinator.register_active(&agent_id);
            let group =
                AgentIndexGroup::new(agent_id.clone(), existing_dirs.clone(), existing_dirs.len());
            let meta = Arc::new(TaskMeta {
                agent_id,
                task: Mutex::new(Some(task)),
            });
            for dir in existing_dirs {
                initial_work_items.push(IndexWorkItem {
                    group: Arc::clone(&group),
                    meta: Arc::clone(&meta),
                    dir,
                });
            }
        }
    }

    coordinator.emit_started();

    // Run the shared 4-worker work-stealing pool via scoped threads (no `'static` needed on callbacks).
    let pool = WorkStealingPool::new(DEFAULT_SCAN_CONCURRENCY, Arc::clone(&cancelled));
    pool.run_scoped(
        initial_work_items,
        |item, pool| {
            process_index_work_item(
                item,
                pool,
                stream_interval,
                &|agent_id, partial_bytes| {
                    coordinator.record_partial(agent_id, partial_bytes);
                },
                &|meta, mut cache| {
                    let task_opt = meta.task.lock().unwrap().take();
                    let res = task_opt
                        .and_then(|t| t.finalize(&ctx_owned, exempt_hours, lang, &mut cache));
                    let res = res.map(|mut r| {
                        apply_ignored_paths(&ctx_owned, &mut r, &ignored_paths_owned, lang);
                        r
                    });
                    if let Some(ref r) = res {
                        raw_results.lock().unwrap().push(r.clone());
                    }
                    coordinator.record_agent_completed(&meta.agent_id, res);
                },
            );
        },
        || {
            // Process immediate (0-dir) tasks on the calling thread while workers are already scanning.
            for task in immediate_tasks {
                if cancelled.load(Ordering::Relaxed) {
                    break;
                }
                let agent_id = task.agent_id();
                let mut empty_cache = DirSizeCache::new();
                let res = task
                    .finalize(&ctx_owned, exempt_hours, lang, &mut empty_cache)
                    .map(|mut r| {
                        apply_ignored_paths(&ctx_owned, &mut r, &ignored_paths_owned, lang);
                        r
                    });
                if let Some(ref r) = res {
                    raw_results.lock().unwrap().push(r.clone());
                }
                coordinator.record_agent_completed(&agent_id, res);
            }
        },
    );

    let collected = std::mem::take(&mut *raw_results.lock().unwrap());

    // Merge results with the same agent ID (e.g. custom rules augmenting an existing agent).
    let mut merged: HashMap<String, ScanResult> = HashMap::new();
    let mut merged_agents: HashSet<String> = HashSet::new();
    for res in collected {
        if !has_explicit_filter && is_agent_ignored(&res.agent, &cfg.ignored_agents) {
            continue;
        }
        let agent_id = res.agent.clone();
        merged
            .entry(agent_id.clone())
            .and_modify(|existing| {
                merged_agents.insert(agent_id.clone());
                let seen_ids: HashSet<String> =
                    existing.items.iter().map(|i| i.id.clone()).collect();
                for item in &res.items {
                    if !seen_ids.contains(&item.id) {
                        existing.items.push(item.clone());
                    }
                }
                let deduped = deduplicate_nested_items(std::mem::take(&mut existing.items));
                existing.total_bytes = deduped.iter().map(|i| i.size_bytes).sum();
                existing.items = deduped;
                existing.disk_usage_bytes = existing
                    .disk_usage_bytes
                    .saturating_add(res.disk_usage_bytes)
                    .max(existing.total_bytes);
            })
            .or_insert(res);
    }

    // Recompute deduplicated disk_usage_bytes for any merged agents so overlapping built-in and
    // custom usage_dirs / cleanable paths are never double-counted.
    if !merged_agents.is_empty() {
        let custom_usage_roots = custom_target_usage_roots_by_agent(ctx);
        for agent_id in merged_agents {
            if let Some(res) = merged.get_mut(&agent_id) {
                let mut roots: Vec<PathBuf> = Vec::new();
                if let Some(b) = builtin_usage_roots.get(&agent_id) {
                    roots.extend(b.iter().cloned());
                }
                if let Some(c) = custom_usage_roots.get(&agent_id) {
                    roots.extend(c.iter().cloned());
                }
                for item in &res.items {
                    roots.push(PathBuf::from(&item.path));
                }
                if !roots.is_empty() {
                    let mut cache = DirSizeCache::new();
                    res.disk_usage_bytes = cache.total_usage_bytes(&roots).max(res.total_bytes);
                }
            }
        }
    }

    let mut results: Vec<ScanResult> = merged.into_values().collect();
    results.sort_by_key(|r| std::cmp::Reverse(r.total_bytes));

    coordinator.emit_finished(&results);
    results
}

pub fn clean(ctx: &CleanerContext, options: &CleanOptions) -> Result<CleanReport> {
    let scan_opts = ScanOptions {
        exempt_hours: options.exempt_hours,
        agent_filter: options.agent_filter.clone(),
        lang: options.lang,
    };
    let results = scan_all(ctx, &scan_opts);

    let selected_set: Option<HashSet<&str>> = options
        .selected_ids
        .as_ref()
        .filter(|ids| !ids.is_empty())
        .map(|ids| ids.iter().map(|s| s.as_str()).collect());

    let mut candidates: Vec<ScanItem> = Vec::new();
    for res in results {
        for item in res.items {
            if let Some(ref set) = selected_set {
                if !set.contains(item.id.as_str()) {
                    continue;
                }
            } else {
                // Without explicit IDs, never touch Exempt items.
                if item.recommendation == CleanRecommendation::Exempt {
                    continue;
                }
                if options.only_recommended
                    && item.recommendation != CleanRecommendation::Recommended
                {
                    continue;
                }
            }
            candidates.push(item);
        }
    }

    let freed_bytes: u64 = candidates.iter().map(|i| i.size_bytes).sum();

    if options.dry_run || candidates.is_empty() {
        return Ok(CleanReport {
            batch_id: None,
            dry_run: options.dry_run,
            cleaned_count: candidates.len(),
            freed_bytes,
            items: candidates,
            errors: Vec::new(),
        });
    }

    if options.permanent {
        let mut cleaned_count = 0usize;
        let mut actual_freed_bytes = 0u64;
        let mut errors = Vec::new();
        for item in &candidates {
            match crate::fs_safe::remove_path(std::path::Path::new(&item.path)) {
                Ok(()) => {
                    cleaned_count += 1;
                    actual_freed_bytes += item.size_bytes;
                }
                Err(err) => {
                    errors.push(format!("{}: {err}", item.path));
                }
            }
        }
        return Ok(CleanReport {
            batch_id: None,
            dry_run: false,
            cleaned_count,
            freed_bytes: actual_freed_bytes,
            items: candidates,
            errors,
        });
    }

    let batch_id = trash::begin_batch(ctx)?;
    let (manifest, errors) = trash::move_to_trash(ctx, &batch_id, &candidates)?;
    let cfg = load_config(ctx);
    if cfg.auto_prune_trash {
        let _ = trash::prune_trash(
            ctx,
            cfg.trash_max_age_days,
            cfg.trash_max_size_mb,
            Some(&batch_id),
        );
    }

    Ok(CleanReport {
        batch_id: Some(batch_id),
        dry_run: false,
        cleaned_count: manifest.items.len(),
        freed_bytes: manifest.total_bytes,
        items: candidates,
        errors,
    })
}
