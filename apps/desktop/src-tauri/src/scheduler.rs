use crate::commands::refresh_overview_from_config;
use crate::tray::format_compact_bytes;
use cleaner_core::types::Language;
use std::time::Duration;
use tauri::AppHandle;
use tauri_plugin_notification::NotificationExt;

const NOTIFY_RECOMMENDED_BYTES_THRESHOLD: u64 = 500 * 1024 * 1024; // 500 MB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AlertSignature {
    orphan_count: usize,
    recommended_mb_bucket: u64,
}

fn build_patrol_notification(
    lang: Language,
    recommended_bytes: u64,
    orphan_mcp_count: usize,
) -> Option<(String, String, AlertSignature)> {
    let high_space = recommended_bytes >= NOTIFY_RECOMMENDED_BYTES_THRESHOLD;
    if !high_space && orphan_mcp_count == 0 {
        return None;
    }

    let size_str = format_compact_bytes(recommended_bytes);
    let title = "Agent Cleaner".to_string();
    let body = match (lang, high_space, orphan_mcp_count > 0) {
        (Language::Zh, true, true) => {
            format!("发现 {size_str} 推荐可清理缓存，以及 {orphan_mcp_count} 个孤儿 MCP 进程")
        }
        (Language::Zh, true, false) => format!("发现 {size_str} 推荐可安全清理的 Agent 缓存"),
        (Language::Zh, false, true) => format!("检测到 {orphan_mcp_count} 个孤儿 MCP 僵尸进程"),
        (Language::En, true, true) => {
            format!("Found {size_str} safe to clean and {orphan_mcp_count} orphan MCP process(es)")
        }
        (Language::En, true, false) => format!("Found {size_str} of safe reclaimable agent cache"),
        (Language::En, false, true) => {
            format!("Detected {orphan_mcp_count} orphan stdio MCP process(es)")
        }
        (_, false, false) => return None,
    };

    // Bucket recommended space in 100 MB steps to avoid repeating notifications for tiny deltas.
    let sig = AlertSignature {
        orphan_count: orphan_mcp_count,
        recommended_mb_bucket: recommended_bytes / (100 * 1024 * 1024),
    };
    Some((title, body, sig))
}

pub fn start_background_scheduler(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let period = Duration::from_secs(60 * 60);
        // Skip immediate tick at t=0 so background patrol does not collide with initial UI scan.
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        let mut last_alert: Option<AlertSignature> = None;

        loop {
            interval.tick().await;
            if let Ok((cfg, overview)) = refresh_overview_from_config(&app, false).await {
                if let Some((title, body, sig)) = build_patrol_notification(
                    cfg.lang,
                    overview.summary.recommended_bytes,
                    overview.summary.orphan_mcp_count,
                ) {
                    if last_alert != Some(sig) {
                        last_alert = Some(sig);
                        let _ = app.notification().builder().title(title).body(body).show();
                    }
                } else {
                    last_alert = None;
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patrol_notification_triggers_only_above_threshold_or_orphans() {
        assert!(build_patrol_notification(Language::Zh, 100 * 1024 * 1024, 0).is_none());

        let (title, body, sig) =
            build_patrol_notification(Language::Zh, 600 * 1024 * 1024, 2).unwrap();
        assert_eq!(title, "Agent Cleaner");
        assert!(body.contains("600.0 MB"));
        assert!(body.contains("2"));
        assert_eq!(sig.orphan_count, 2);
        assert_eq!(sig.recommended_mb_bucket, 6);

        let (_, en_body, _) = build_patrol_notification(Language::En, 0, 1).unwrap();
        assert!(en_body.contains("1 orphan"));
    }
}
