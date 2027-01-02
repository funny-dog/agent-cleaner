pub mod config;
pub mod doctor;
pub mod fs_safe;
pub mod mcp_auditor;
pub mod mcp_server;
pub mod recommendation;
pub mod scanner;
pub mod targets;
pub mod trash;
pub mod types;
pub mod work_stealing;

use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use types::{
    CleanRecommendation, CleanerContext, OverviewReport, OverviewSummary, ScanOptions,
    ScanProgress, ScanStreamEvent,
};

pub fn get_overview(ctx: &CleanerContext, options: &ScanOptions) -> OverviewReport {
    get_overview_with_progress(ctx, options, |_| {})
}

pub fn get_overview_with_progress<F>(
    ctx: &CleanerContext,
    options: &ScanOptions,
    on_progress: F,
) -> OverviewReport
where
    F: FnMut(ScanProgress) + Send,
{
    get_overview_streaming(
        ctx,
        options,
        0,
        Arc::new(AtomicBool::new(false)),
        on_progress,
        |_| {},
    )
}

/// Full overview scan that executes agent work-stealing streaming scan concurrently with
/// MCP auditing, config Doctor checks, and trash enumeration.
pub fn get_overview_streaming<FP, FS>(
    ctx: &CleanerContext,
    options: &ScanOptions,
    scan_id: u64,
    cancelled: Arc<AtomicBool>,
    on_progress: FP,
    on_stream: FS,
) -> OverviewReport
where
    FP: FnMut(ScanProgress) + Send,
    FS: FnMut(ScanStreamEvent) + Send,
{
    let (agents, mcp, doctors, batches) = std::thread::scope(|s| {
        let aux_handle = s.spawn(|| {
            let mcp = mcp_auditor::audit_mcp(ctx);
            let doctors = doctor::run_all_doctors(ctx);
            let batches = trash::list_batches(ctx);
            (mcp, doctors, batches)
        });
        let agents =
            scanner::scan_all_streaming(ctx, options, scan_id, cancelled, on_progress, on_stream);
        let (mcp, doctors, batches) = aux_handle
            .join()
            .expect("auxiliary overview thread panicked");
        (agents, mcp, doctors, batches)
    });

    let total_disk_usage_bytes = agents.iter().map(|a| a.disk_usage_bytes).sum();
    let total_reclaimable_bytes = agents.iter().map(|a| a.total_bytes).sum();
    let recommended_bytes = agents
        .iter()
        .flat_map(|a| a.items.iter())
        .filter(|i| i.recommendation == CleanRecommendation::Recommended)
        .map(|i| i.size_bytes)
        .sum();

    let doctor_issue_count = doctors.iter().map(|d| d.issues.len()).sum();

    OverviewReport {
        summary: OverviewSummary {
            total_disk_usage_bytes,
            total_reclaimable_bytes,
            recommended_bytes,
            orphan_mcp_count: mcp.orphan_processes.len(),
            doctor_issue_count,
            trash_batch_count: batches.len(),
            scanned_at: ctx.now(),
        },
        agents,
        mcp,
        doctors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_get_overview_with_progress_emits_stages() {
        let tmp = TempDir::new().unwrap();
        let mut ctx = CleanerContext::with_home(tmp.path().to_path_buf());
        ctx.skip_system_processes = true;

        let mut stages = Vec::new();
        let report = get_overview_with_progress(&ctx, &ScanOptions::default(), |p| {
            stages.push(p);
        });
        assert!(!stages.is_empty());
        assert_eq!(
            stages.last().map(|s| s.completed),
            stages.last().map(|s| s.total)
        );
        assert_eq!(report.summary.trash_batch_count, 0);
    }
}
