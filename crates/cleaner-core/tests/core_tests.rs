use cleaner_core::config::{add_ignored_path, load_config, save_config};
use cleaner_core::doctor::{fix_all_doctors, fix_doctor_issues, run_all_doctors};
use cleaner_core::fs_safe::{assert_safe_child, extract_external_mountpoint};
use cleaner_core::mcp_auditor::audit_mcp;
use cleaner_core::mcp_server::handle_rpc_line;
use cleaner_core::scanner::{clean, scan_all, scan_all_with_progress};
use cleaner_core::trash::{list_backups, list_batches, purge_batch, restore_backup, restore_batch};
use cleaner_core::types::{
    CleanOptions, CleanRecommendation, CleanerContext, Language, ScanCategory, ScanOptions,
};
use serde_json::json;
use std::fs;
use std::path::Path;
use tempfile::TempDir;

fn old_ctx(home: &Path) -> CleanerContext {
    // Set "now" far in the future (year 2030) so newly created test files are >24h old
    let year_2030_ms: u64 = 1_900_000_000_000;
    CleanerContext {
        home_dir: home.to_path_buf(),
        now_ms: Some(year_2030_ms),
        skip_system_processes: true,
    }
}

fn path_ends_with(path: &str, suffix: &str) -> bool {
    Path::new(path).ends_with(suffix)
}

#[test]
fn test_path_traversal_guard() {
    let root = Path::new("/tmp/trash");
    assert!(assert_safe_child(root, Path::new("/tmp/trash/batch-1")).is_ok());
    assert!(assert_safe_child(root, Path::new("/tmp/trash")).is_err());
    assert!(assert_safe_child(root, Path::new("/tmp/trash/../etc/passwd")).is_err());
}

#[test]
fn test_claude_hyphen_protection_and_unmounted_guard() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. Existing hyphenated project (must NOT be flagged as orphan)
    let real_proj = home.join("codes/my-hyphen-app");
    fs::create_dir_all(&real_proj).unwrap();

    let claude_real = home.join(".claude/projects/-Users-me-codes-my-hyphen-app");
    fs::create_dir_all(&claude_real).unwrap();
    fs::write(
        claude_real.join("session.jsonl"),
        format!("{}\n", json!({ "cwd": real_proj.to_string_lossy() })),
    )
    .unwrap();

    // 2. Orphan project (cwd does not exist)
    let missing_proj = home.join("codes/deleted-project");
    let claude_orphan = home.join(".claude/projects/-Users-me-codes-deleted-project");
    fs::create_dir_all(&claude_orphan).unwrap();
    fs::write(
        claude_orphan.join("session.jsonl"),
        format!("{}\n", json!({ "cwd": missing_proj.to_string_lossy() })),
    )
    .unwrap();

    // 3. Unmounted external volume (must be protected/skipped)
    let claude_unmounted = home.join(".claude/projects/-Volumes-ExternalSSD-secret");
    fs::create_dir_all(&claude_unmounted).unwrap();
    fs::write(
        claude_unmounted.join("session.jsonl"),
        "{\"cwd\":\"/Volumes/DefinitelyNotMountedDrive_XYZ/secret\"}\n",
    )
    .unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: Some(vec!["claude".to_string()]),
            lang: Some(Language::En),
        },
    );

    assert_eq!(results.len(), 1);
    let claude_res = &results[0];
    assert_eq!(claude_res.items.len(), 1);
    assert_eq!(claude_res.items[0].category, ScanCategory::OrphanSession);
    assert!(claude_res.items[0]
        .path
        .ends_with("-Users-me-codes-deleted-project"));
}

#[test]
fn test_dsh_undeclared_modules_and_clean_restore_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // Create DSH profile with declared + undeclared scoped/unscoped packages
    let profile = home.join(".dsh/profiles/default");
    fs::create_dir_all(profile.join("node_modules/declared-pkg")).unwrap();
    fs::write(profile.join("node_modules/declared-pkg/index.js"), "ok").unwrap();

    fs::create_dir_all(profile.join("node_modules/orphan-pkg")).unwrap();
    fs::write(profile.join("node_modules/orphan-pkg/index.js"), "dead").unwrap();

    fs::create_dir_all(profile.join("node_modules/@scope/orphan-scoped")).unwrap();
    fs::write(
        profile.join("node_modules/@scope/orphan-scoped/index.js"),
        "dead",
    )
    .unwrap();

    fs::write(
        profile.join("package.json"),
        r#"{"dependencies":{"declared-pkg":"^1.0.0"}}"#,
    )
    .unwrap();

    // Also add OpenCode cache & Codex tmp
    fs::create_dir_all(home.join(".local/share/opencode/log")).unwrap();
    fs::write(home.join(".local/share/opencode/log/app.log"), "hello").unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(&ctx, &ScanOptions::default());
    let dsh = results.iter().find(|r| r.agent == "dsh").unwrap();
    assert_eq!(dsh.items.len(), 2);
    assert!(dsh.items.iter().all(|i| {
        i.category == ScanCategory::NodeModules && i.recommendation == CleanRecommendation::Optional
    }));

    // Clean only recommended items: must clean opencode log while protecting Optional DSH node_modules
    let rec_report = clean(
        &ctx,
        &CleanOptions {
            exempt_hours: Some(24),
            dry_run: false,
            agent_filter: None,
            selected_ids: None,
            only_recommended: true,
            lang: Some(Language::En),
            permanent: false,
        },
    )
    .unwrap();
    assert_eq!(rec_report.cleaned_count, 1);
    assert!(profile.join("node_modules/orphan-pkg").exists());
    let rec_batch_id = rec_report.batch_id.expect("rec_batch_id");
    restore_batch(&ctx, &rec_batch_id).unwrap();
    purge_batch(&ctx, &rec_batch_id).unwrap();

    // Explicit opt-in clean (including Optional items) moves all 3 items to trash and restores cleanly
    let report = clean(
        &ctx,
        &CleanOptions {
            exempt_hours: Some(24),
            dry_run: false,
            agent_filter: None,
            selected_ids: None,
            only_recommended: false,
            lang: Some(Language::En),
            permanent: false,
        },
    )
    .unwrap();

    assert_eq!(report.cleaned_count, 3);
    let batch_id = report.batch_id.expect("batch_id");
    assert!(!profile.join("node_modules/orphan-pkg").exists());
    assert!(profile.join("node_modules/declared-pkg").exists());

    let batches = list_batches(&ctx);
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].items.len(), 3);

    // Restore batch
    let restored = restore_batch(&ctx, &batch_id).unwrap();
    assert_eq!(restored.restored, 3);
    assert!(restored.failed.is_empty());
    assert!(profile.join("node_modules/orphan-pkg/index.js").exists());

    // Purge batch
    purge_batch(&ctx, &batch_id).unwrap();
    assert!(list_batches(&ctx).is_empty());
}

#[test]
fn test_active_24h_protection_exempts_recent_cache() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    fs::create_dir_all(home.join(".claude/debug")).unwrap();
    fs::write(home.join(".claude/debug/latest.log"), "active session").unwrap();

    // Use real current time so mtime is within 24h
    let mut ctx = CleanerContext::with_home(home.to_path_buf());
    ctx.skip_system_processes = true;

    let results = scan_all(&ctx, &ScanOptions::default());
    let claude = results.iter().find(|r| r.agent == "claude").unwrap();
    assert_eq!(claude.items[0].recommendation, CleanRecommendation::Exempt);

    // Clean should skip exempt items
    let clean_report = clean(&ctx, &CleanOptions::default()).unwrap();
    assert_eq!(clean_report.cleaned_count, 0);
    assert!(home.join(".claude/debug/latest.log").exists());
}

#[test]
fn test_doctor_preserves_comments_across_jsonc_toml_yaml() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // OpenCode JSONC with comments
    let opencode_cfg = home.join(".config/opencode/opencode.jsonc");
    fs::create_dir_all(opencode_cfg.parent().unwrap()).unwrap();
    fs::write(
        &opencode_cfg,
        r#"{
  // Keep this top comment!
  "theme": "dark",
  "mcpServers": {
    // Keep alive server
    "alive": { "command": "sh" },
    // Dead server to remove
    "dead_srv": { "command": "/nonexistent/binary/xyz_12345" }
  }
}
"#,
    )
    .unwrap();

    // Codex TOML with comments
    let codex_cfg = home.join(".codex/config.toml");
    fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
    fs::write(
        &codex_cfg,
        r#"# Global Codex comment
model = "o3"

[mcp.servers.alive]
command = "sh"

[mcp.servers.dead_toml]
command = "/nonexistent/toml/cmd_999"
"#,
    )
    .unwrap();

    // DSH YAML with comments
    let dsh_cfg = home.join(".dsh/settings.yaml");
    fs::create_dir_all(dsh_cfg.parent().unwrap()).unwrap();
    fs::write(
        &dsh_cfg,
        r#"# DSH header comment
plugins:
  - demo-plugin
mcpServers:
  # Alive entry
  alive:
    command: sh
  dead_yaml:
    command: /nonexistent/yaml/cmd_999
    args:
      - --stdio
"#,
    )
    .unwrap();

    let ctx = old_ctx(home);

    // Audit MCP should find dead links and duplicates across agents (alive on 3 agents!)
    let mcp = audit_mcp(&ctx);
    assert_eq!(mcp.dead_links.len(), 3);
    assert_eq!(mcp.duplicates.len(), 1); // "alive::sh" appears across opencode/codex/dsh

    let initial = run_all_doctors(&ctx);
    assert_eq!(initial.iter().map(|r| r.issues.len()).sum::<usize>(), 3);

    let fix_report = fix_all_doctors(&ctx).unwrap();
    assert_eq!(fix_report.fixed_count, 3);
    assert_eq!(fix_report.backup_paths.len(), 3);
    assert!(fix_report.reports.iter().all(|r| r.healthy));

    let fixed_jsonc = fs::read_to_string(&opencode_cfg).unwrap();
    assert!(fixed_jsonc.contains("// Keep this top comment!"));
    assert!(!fixed_jsonc.contains("dead_srv"));
    assert!(fixed_jsonc.contains("alive"));

    let fixed_toml = fs::read_to_string(&codex_cfg).unwrap();
    assert!(fixed_toml.contains("# Global Codex comment"));
    assert!(!fixed_toml.contains("dead_toml"));
    assert!(fixed_toml.contains("alive"));

    let fixed_yaml = fs::read_to_string(&dsh_cfg).unwrap();
    assert!(fixed_yaml.contains("# DSH header comment"));
    assert!(!fixed_yaml.contains("dead_yaml"));
    assert!(fixed_yaml.contains("alive:"));
}

#[test]
fn test_mcp_server_jsonrpc_protocol() {
    let tmp = TempDir::new().unwrap();
    let ctx = old_ctx(tmp.path());

    let init_req = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}).to_string();
    let init_resp: serde_json::Value =
        serde_json::from_str(&handle_rpc_line(&ctx, &init_req).unwrap()).unwrap();
    assert_eq!(init_resp["result"]["serverInfo"]["name"], "agent-cleaner");

    let list_req = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}).to_string();
    let list_resp: serde_json::Value =
        serde_json::from_str(&handle_rpc_line(&ctx, &list_req).unwrap()).unwrap();
    let tools = list_resp["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 8);

    // Notification has no id -> no reply
    let notif = json!({"jsonrpc":"2.0","method":"notifications/initialized"}).to_string();
    assert!(handle_rpc_line(&ctx, &notif).is_none());

    for (id, tool_name, arguments) in [
        (3, "cleaner_scan", json!({})),
        (4, "cleaner_overview", json!({})),
        (5, "cleaner_config", json!({"action": "get"})),
        (6, "cleaner_backups", json!({"action": "list"})),
    ] {
        let call_req = json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"tools/call",
            "params":{"name":tool_name,"arguments":arguments}
        })
        .to_string();
        let call_resp: serde_json::Value =
            serde_json::from_str(&handle_rpc_line(&ctx, &call_req).unwrap()).unwrap();
        assert!(call_resp["result"]["content"][0]["text"].is_string());
    }
}

#[test]
fn test_bilingual_scan_descriptions_and_stable_ids() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    fs::create_dir_all(home.join(".claude/debug")).unwrap();
    fs::write(home.join(".claude/debug/run.log"), "abc").unwrap();

    let ctx = old_ctx(home);
    let zh = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: Some(vec!["claude".to_string()]),
            lang: Some(Language::Zh),
        },
    );
    let en = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: Some(vec!["claude".to_string()]),
            lang: Some(Language::En),
        },
    );

    let zh_item = &zh[0].items[0];
    let en_item = &en[0].items[0];
    assert_eq!(zh_item.id, en_item.id);
    assert!(zh_item.description.contains("调试日志"));
    assert!(en_item.description.contains("debug logs"));
    assert_ne!(zh_item.recommendation_reason, en_item.recommendation_reason);
}

#[test]
fn test_dynamic_discovery_custom_rules_and_mcp_doctor() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. Newly supported built-in target (ZCode)
    fs::create_dir_all(home.join(".zcode/v2/logs")).unwrap();
    fs::write(home.join(".zcode/v2/logs/zcode.log"), "zcode log").unwrap();

    // 2. Unknown AI agent with marker (mcp.json + skills/) + safe logs + sensitive credentials
    fs::create_dir_all(home.join(".novacode/skills")).unwrap();
    fs::write(home.join(".novacode/skills/review.md"), "# skill").unwrap();
    fs::write(
        home.join(".novacode/credentials.json"),
        "{\"token\":\"secret\"}",
    )
    .unwrap();
    fs::create_dir_all(home.join(".novacode/logs")).unwrap();
    fs::write(home.join(".novacode/logs/agent.log"), "nova log").unwrap();
    fs::write(
        home.join(".novacode/mcp.json"),
        r#"{
  // NovaCode MCP config
  "mcpServers": {
    "alive": { "command": "sh" },
    "dead_nova": { "command": "/nonexistent/nova_mcp_bin_xyz" }
  }
}
"#,
    )
    .unwrap();

    // 3. Unrelated non-agent dotdir and Apple system caches (must NOT be flagged)
    fs::create_dir_all(home.join(".randomtool/logs")).unwrap();
    fs::write(home.join(".randomtool/logs/app.log"), "ignore me").unwrap();
    fs::create_dir_all(home.join("Library/Caches/com.apple.icloudmailagent")).unwrap();
    fs::write(
        home.join("Library/Caches/com.apple.icloudmailagent/Cache.db"),
        "apple cache",
    )
    .unwrap();
    fs::create_dir_all(home.join("Library/Caches/com.apple.campo")).unwrap();
    fs::write(home.join("Library/Caches/com.apple.campo/data"), "apple").unwrap();

    // 4. Custom user rule in ~/.agent-cleaner/targets.toml
    fs::create_dir_all(home.join(".agent-cleaner")).unwrap();
    fs::create_dir_all(home.join(".customclaw/cache")).unwrap();
    fs::write(home.join(".customclaw/cache/blob.bin"), "123456").unwrap();
    fs::write(
        home.join(".agent-cleaner/targets.toml"),
        r#"
[[targets]]
id = "customclaw"
usage_dirs = ["~/.customclaw"]

[[targets.cleanable]]
path = "~/.customclaw/cache"
category = "cache"
description = "CustomClaw cache"
"#,
    )
    .unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(&ctx, &ScanOptions::default());

    assert!(results.iter().any(|r| r.agent == "zcode"));
    assert!(results.iter().any(|r| r.agent == "customclaw"));
    assert!(!results.iter().any(|r| r.agent == "randomtool"));
    assert!(!results.iter().any(|r| r.agent.contains("apple")));

    let nova = results
        .iter()
        .find(|r| r.agent == "novacode")
        .expect("unknown agent novacode should be auto-discovered");
    assert_eq!(nova.items.len(), 1);
    assert!(nova.items[0].path.ends_with("logs"));
    // Heuristic discovery must never auto-recommend deletion without human review.
    assert_eq!(nova.items[0].recommendation, CleanRecommendation::Optional);

    // MCP auditor & Doctor should also pick up .novacode/mcp.json and fix it while preserving comments.
    let mcp = audit_mcp(&ctx);
    assert_eq!(mcp.dead_links.len(), 1);
    assert_eq!(mcp.dead_links[0].agent, "novacode");

    let fix_report = fix_all_doctors(&ctx).unwrap();
    assert_eq!(fix_report.fixed_count, 1);
    let fixed_nova = fs::read_to_string(home.join(".novacode/mcp.json")).unwrap();
    assert!(fixed_nova.contains("// NovaCode MCP config"));
    assert!(!fixed_nova.contains("dead_nova"));
    assert!(fixed_nova.contains("alive"));
}

#[test]
fn test_dsh_deep_scan_transitive_deps_sessions_and_doctor() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. DSH profile with pnpm v5 .modules.yaml (hoistedLocations + injectedDeps) + transitive dep + true orphan
    let profile = home.join(".dsh/profiles/desktop");
    fs::create_dir_all(profile.join("node_modules/declared-pkg")).unwrap();
    fs::write(
        profile.join("node_modules/declared-pkg/package.json"),
        r#"{"name":"declared-pkg","dependencies":{"transitive-pkg":"^1.0.0"}}"#,
    )
    .unwrap();
    fs::create_dir_all(profile.join("node_modules/transitive-pkg")).unwrap();
    fs::write(profile.join("node_modules/transitive-pkg/index.js"), "ok").unwrap();
    fs::create_dir_all(profile.join("node_modules/@scope/hoisted-pkg")).unwrap();
    fs::write(
        profile.join("node_modules/@scope/hoisted-pkg/index.js"),
        "ok",
    )
    .unwrap();
    fs::create_dir_all(profile.join("node_modules/injected-pkg")).unwrap();
    fs::write(profile.join("node_modules/injected-pkg/index.js"), "ok").unwrap();
    fs::create_dir_all(profile.join("node_modules/truly-orphan-pkg")).unwrap();
    fs::write(
        profile.join("node_modules/truly-orphan-pkg/index.js"),
        "dead",
    )
    .unwrap();

    fs::write(
        profile.join("node_modules/.modules.yaml"),
        r#"hoistedDependencies: {}
injectedDeps:
  ../../../local/injected:
    - node_modules/injected-pkg
hoistedLocations:
  "@scope/hoisted-pkg@1.0.0":
    - node_modules/@scope/hoisted-pkg
"#,
    )
    .unwrap();

    fs::write(
        profile.join("package.json"),
        r#"{
  "dependencies": {
    "declared-pkg": "^1.0.0"
  },
  "dsh": {
    "profile": {
      "bundles": [
        "@deepseek-ai/dsh-base",
        "declared-pkg",
        "missing-bundle-plugin"
      ]
    }
  }
}"#,
    )
    .unwrap();
    fs::write(
        profile.join("cordis.patch.yml"),
        "- id: agent-cleaner\n  name: dsh-agent-cleaner\n",
    )
    .unwrap();

    // 2. DSH Desktop Webview cache
    let desktop_code_cache =
        home.join("Library/Application Support/@deepseek-ai/dsh-desktop/Code Cache");
    fs::create_dir_all(&desktop_code_cache).unwrap();
    fs::write(desktop_code_cache.join("data_0"), "cached-bytecode").unwrap();

    // 3. DSH sessions + workspace.json (active, archived, missing workspace, unmounted external drive)
    let active_ws = home.join("workspaces/active-app");
    fs::create_dir_all(&active_ws).unwrap();
    let missing_ws = home.join("workspaces/deleted-app");

    let encode_ws = |p: &Path| {
        format!(
            "--{}--",
            p.to_string_lossy()
                .trim_matches(['/', '\\'])
                .replace(['/', '\\'], "-")
                .replace(':', "")
        )
    };
    let active_encoded = encode_ws(&active_ws);
    let missing_encoded = encode_ws(&missing_ws);

    let active_sess_dir = home.join(".dsh/sessions").join(&active_encoded);
    fs::create_dir_all(active_sess_dir.join("session-active-1")).unwrap();
    fs::write(
        active_sess_dir.join("session-active-1/session.v4.jsonl.zstd"),
        "active",
    )
    .unwrap();
    fs::create_dir_all(active_sess_dir.join("session-archived-1")).unwrap();
    fs::write(
        active_sess_dir.join("session-archived-1/session.v4.jsonl.zstd"),
        "archived",
    )
    .unwrap();

    let missing_sess_dir = home.join(".dsh/sessions").join(&missing_encoded);
    fs::create_dir_all(missing_sess_dir.join("session-orphan-1")).unwrap();
    fs::write(
        missing_sess_dir.join("session-orphan-1/session.v4.jsonl.zstd"),
        "orphan",
    )
    .unwrap();

    let unmounted_sess_dir =
        home.join(".dsh/sessions/--Volumes-DefinitelyUnmountedDrive_XYZ-app--");
    fs::create_dir_all(unmounted_sess_dir.join("session-ext-1")).unwrap();
    fs::write(
        unmounted_sess_dir.join("session-ext-1/session.v4.jsonl.zstd"),
        "external",
    )
    .unwrap();

    fs::create_dir_all(home.join(".dsh/storages")).unwrap();
    fs::write(
        home.join(".dsh/storages/workspace.json"),
        serde_json::to_string_pretty(&json!({
            "global": {
                "archivedSessionIds": ["session-archived-1"]
            },
            "tables": {
                "workspaces": {
                    "ws-1": {
                        "path": active_ws.to_string_lossy(),
                        "sessionIds": ["session-active-1", "session-archived-1"]
                    },
                    "ws-2": {
                        "path": missing_ws.to_string_lossy(),
                        "sessionIds": ["session-orphan-1"]
                    },
                    "ws-3": {
                        "path": "/Volumes/DefinitelyUnmountedDrive_XYZ/app",
                        "sessionIds": ["session-ext-1"]
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: Some(vec!["dsh".to_string()]),
            lang: Some(Language::En),
        },
    );
    assert_eq!(results.len(), 1);
    let dsh = &results[0];
    let paths: Vec<&str> = dsh.items.iter().map(|i| i.path.as_str()).collect();

    // Transitive, hoisted, and injected deps must NOT be flagged
    assert!(!paths.iter().any(|p| p.ends_with("declared-pkg")));
    assert!(!paths.iter().any(|p| p.ends_with("transitive-pkg")));
    assert!(!paths.iter().any(|p| p.ends_with("hoisted-pkg")));
    assert!(!paths.iter().any(|p| p.ends_with("injected-pkg")));
    // True orphan module IS flagged
    assert!(paths.iter().any(|p| p.ends_with("truly-orphan-pkg")));

    // Desktop cache, archived session, and missing workspace session ARE flagged
    assert!(paths.iter().any(|p| p.ends_with("Code Cache")));
    assert!(paths.iter().any(|p| p.ends_with("session-archived-1")));
    assert!(paths.iter().any(|p| p.ends_with(&missing_encoded)));

    // Active session and unmounted external drive sessions MUST NOT be flagged
    assert!(!paths.iter().any(|p| p.ends_with("session-active-1")));
    assert!(!paths
        .iter()
        .any(|p| p.contains("DefinitelyUnmountedDrive_XYZ")));

    // Doctor checks DSH profile cordis.patch.yml + package.json missing bundle and auto-heals it
    let doctors = run_all_doctors(&ctx);
    let pkg_report = doctors
        .iter()
        .find(|r| path_ends_with(&r.path, "profiles/desktop/package.json"))
        .expect("DSH profile package.json should be inspected by doctor");
    assert!(!pkg_report.healthy);
    assert_eq!(pkg_report.issues.len(), 1);
    assert!(pkg_report.issues[0]
        .message
        .contains("missing-bundle-plugin"));

    let fix = fix_all_doctors(&ctx).unwrap();
    assert_eq!(fix.fixed_count, 1);
    let updated_pkg = fs::read_to_string(profile.join("package.json")).unwrap();
    assert!(!updated_pkg.contains("missing-bundle-plugin"));
    assert!(updated_pkg.contains("@deepseek-ai/dsh-base"));
    assert!(updated_pkg.contains("declared-pkg"));
}

#[test]
fn test_brand_variants_claude_versions_and_lima_snapshots() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // Variant dirs for Qoder, WorkBuddy, Kimi
    fs::create_dir_all(home.join(".qoder-cn/logs")).unwrap();
    fs::write(home.join(".qoder-cn/logs/app.log"), "qoder cn log").unwrap();
    fs::create_dir_all(home.join(".workbuddy-ai/logs")).unwrap();
    fs::write(home.join(".workbuddy-ai/logs/wb.log"), "wb ai log").unwrap();
    fs::create_dir_all(home.join(".kimi-code/sessions")).unwrap();
    fs::write(home.join(".kimi-code/sessions/s1.json"), "{}").unwrap();
    fs::create_dir_all(home.join(".kimi-code/search-index")).unwrap();
    fs::write(home.join(".kimi-code/search-index/idx.bin"), "123").unwrap();

    // Claude 3rd-party variant desktop cache & multiple claude-code binary versions
    let wb_3p = home.join("Library/Application Support/Claude-wb-cn-3p");
    fs::create_dir_all(wb_3p.join("Code Cache")).unwrap();
    fs::write(wb_3p.join("Code Cache/data"), "bytecode").unwrap();
    fs::create_dir_all(wb_3p.join("claude-code/2.1.317")).unwrap();
    fs::write(wb_3p.join("claude-code/2.1.317/claude"), "old bin").unwrap();
    fs::create_dir_all(wb_3p.join("claude-code/2.1.321")).unwrap();
    fs::write(wb_3p.join("claude-code/2.1.321/claude"), "new bin").unwrap();

    // Claude Cage Lima VM instances + _config
    let lima = home.join(".claude-cage/state/lima");
    fs::create_dir_all(lima.join("_config")).unwrap();
    fs::write(lima.join("_config/user"), "key").unwrap();
    fs::create_dir_all(lima.join("base")).unwrap();
    fs::write(lima.join("base/disk"), "base vm").unwrap();
    fs::create_dir_all(lima.join("claude-cage-workspace-1")).unwrap();
    fs::write(lima.join("claude-cage-workspace-1/disk"), "ws vm").unwrap();

    // Backup file
    fs::write(home.join(".claude.json.backup"), "{}").unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            lang: Some(Language::En),
            ..Default::default()
        },
    );

    let qoder = results.iter().find(|r| r.agent == "qoder").unwrap();
    assert!(qoder
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".qoder-cn/logs")));

    let wb = results.iter().find(|r| r.agent == "workbuddy").unwrap();
    assert!(wb
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".workbuddy-ai/logs")));

    let kimi = results.iter().find(|r| r.agent == "kimi").unwrap();
    assert!(kimi
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".kimi-code/sessions")));
    assert!(kimi
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".kimi-code/search-index")));

    let claude = results.iter().find(|r| r.agent == "claude").unwrap();
    assert!(claude
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "Claude-wb-cn-3p/Code Cache")));
    assert!(claude.items.iter().any(|i| {
        path_ends_with(&i.path, "claude-code/2.1.317") && i.category == ScanCategory::Updater
    }));
    assert!(!claude
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "claude-code/2.1.321")));
    assert!(!claude
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "lima/_config")));
    let base_vm = claude
        .items
        .iter()
        .find(|i| path_ends_with(&i.path, "lima/base"))
        .unwrap();
    assert_eq!(base_vm.category, ScanCategory::Snapshot);
    assert_eq!(base_vm.recommendation, CleanRecommendation::Optional);
    assert!(claude
        .items
        .iter()
        .any(|i| { path_ends_with(&i.path, ".claude-cage/state/lima/claude-cage-workspace-1") }));
    assert!(claude
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".claude.json.backup")
            && i.category == ScanCategory::Backup));
}

#[test]
fn test_high_usage_subdirs_and_library_logs() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // Gemini / Antigravity subdirs
    fs::create_dir_all(home.join(".gemini/antigravity/log")).unwrap();
    fs::write(home.join(".gemini/antigravity/log/ag.log"), "log").unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity/scratch")).unwrap();
    fs::write(home.join(".gemini/antigravity/scratch/tmp.txt"), "scratch").unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity/brain/conv-1")).unwrap();
    fs::write(
        home.join(".gemini/antigravity/brain/conv-1/note.md"),
        "brain",
    )
    .unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity/conversations")).unwrap();
    fs::write(home.join(".gemini/antigravity/conversations/c1.db"), "db").unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-cli/brain/conv-2")).unwrap();
    fs::write(
        home.join(".gemini/antigravity-cli/brain/conv-2/note.md"),
        "cli brain",
    )
    .unwrap();
    fs::create_dir_all(home.join(".gemini/antigravity-browser-profile/Default/Code Cache"))
        .unwrap();
    fs::write(
        home.join(".gemini/antigravity-browser-profile/Default/Code Cache/js"),
        "js",
    )
    .unwrap();
    fs::create_dir_all(home.join("Library/Logs/Antigravity")).unwrap();
    fs::write(home.join("Library/Logs/Antigravity/main.log"), "ag mac log").unwrap();

    // ZCode CLI, Codex SQLite & Logs, OpenCode dotdir, DSH Library logs
    fs::create_dir_all(home.join(".zcode/cli/rollout")).unwrap();
    fs::write(home.join(".zcode/cli/rollout/r1.jsonl"), "rollout").unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(home.join(".codex/logs_2.sqlite"), "sqlite").unwrap();
    fs::create_dir_all(home.join("Library/Logs/com.openai.codex")).unwrap();
    fs::write(
        home.join("Library/Logs/com.openai.codex/codex.log"),
        "codex log",
    )
    .unwrap();
    fs::create_dir_all(home.join(".opencode/logs")).unwrap();
    fs::write(home.join(".opencode/logs/opencode.log"), "oc log").unwrap();
    fs::create_dir_all(home.join("Library/Logs/DeepSeek Harness")).unwrap();
    fs::write(
        home.join("Library/Logs/DeepSeek Harness/dsh.log"),
        "dsh log",
    )
    .unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            lang: Some(Language::En),
            ..Default::default()
        },
    );

    let gemini = results.iter().find(|r| r.agent == "gemini").unwrap();
    assert!(gemini
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".gemini/antigravity/log")));
    assert!(gemini
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".gemini/antigravity/scratch")));
    assert!(gemini.items.iter().any(|i| {
        path_ends_with(&i.path, ".gemini/antigravity/brain")
            && i.recommendation == CleanRecommendation::Optional
    }));
    assert!(gemini.items.iter().any(|i| {
        path_ends_with(&i.path, ".gemini/antigravity/conversations")
            && i.recommendation == CleanRecommendation::Optional
    }));
    assert!(gemini
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".gemini/antigravity-cli/brain")));
    assert!(gemini
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "Default/Code Cache")));
    assert!(gemini
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "Library/Logs/Antigravity")));

    let zcode = results.iter().find(|r| r.agent == "zcode").unwrap();
    assert!(zcode
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".zcode/cli/rollout")));

    let codex = results.iter().find(|r| r.agent == "codex").unwrap();
    assert!(codex
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".codex/logs_2.sqlite")));
    assert!(codex
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "Library/Logs/com.openai.codex")));

    let opencode = results.iter().find(|r| r.agent == "opencode").unwrap();
    assert!(opencode
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".opencode/logs")));

    let dsh = results.iter().find(|r| r.agent == "dsh").unwrap();
    assert!(dsh
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "Library/Logs/DeepSeek Harness")));
}

#[test]
fn test_uv_bucketed_cold_cache_and_xdg_cache_library_logs_discovery() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. uv bucketed cache + .tmp* + empty .tmp*
    fs::create_dir_all(home.join(".cache/uv/archive-v0/pkg-hash-1")).unwrap();
    fs::write(
        home.join(".cache/uv/archive-v0/pkg-hash-1/data.whl"),
        "wheel bytes",
    )
    .unwrap();
    fs::create_dir_all(home.join(".cache/uv/.tmp14EAgl")).unwrap();
    fs::write(home.join(".cache/uv/.tmp14EAgl/part"), "partial").unwrap();
    fs::create_dir_all(home.join(".cache/uv/.tmpEmpty")).unwrap();

    // 2. Puppeteer browser cache (should be claimed by pkg-cache, not unknown discovery)
    fs::create_dir_all(home.join(".cache/puppeteer/chrome/mac_arm-156")).unwrap();
    fs::write(
        home.join(".cache/puppeteer/chrome/mac_arm-156/chrome"),
        "browser",
    )
    .unwrap();

    // 3. Unknown agent caches under ~/.cache and ~/Library/Logs, plus root .log file
    fs::create_dir_all(home.join(".cache/oh-my-opencode/bin")).unwrap();
    fs::write(home.join(".cache/oh-my-opencode/bin/omo"), "binary").unwrap();
    fs::create_dir_all(home.join("Library/Logs/SuperAgent")).unwrap();
    fs::write(home.join("Library/Logs/SuperAgent/app.log"), "super agent").unwrap();
    fs::create_dir_all(home.join(".myagent")).unwrap();
    fs::write(home.join(".myagent/daemon.log"), "daemon log").unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            lang: Some(Language::En),
            ..Default::default()
        },
    );

    let pkg_cache = results.iter().find(|r| r.agent == "pkg-cache").unwrap();
    assert!(pkg_cache.items.iter().any(|i| {
        path_ends_with(&i.path, "archive-v0/pkg-hash-1") && i.category == ScanCategory::ColdCache
    }));
    assert!(pkg_cache
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".tmp14EAgl") && i.category == ScanCategory::Tmp));
    assert!(!pkg_cache
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".tmpEmpty")));
    assert!(pkg_cache.items.iter().any(|i| {
        path_ends_with(&i.path, "chrome/mac_arm-156") && i.category == ScanCategory::ColdCache
    }));

    let omo = results
        .iter()
        .find(|r| r.agent == "oh-my-opencode")
        .unwrap();
    assert_eq!(omo.items.len(), 1);
    assert_eq!(omo.items[0].category, ScanCategory::Cache);
    assert_eq!(omo.items[0].recommendation, CleanRecommendation::Optional);

    let superagent = results.iter().find(|r| r.agent == "superagent").unwrap();
    assert_eq!(superagent.items.len(), 1);
    assert_eq!(superagent.items[0].category, ScanCategory::Log);
    assert_eq!(
        superagent.items[0].recommendation,
        CleanRecommendation::Optional
    );

    let myagent = results.iter().find(|r| r.agent == "myagent").unwrap();
    assert!(myagent
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "daemon.log") && i.category == ScanCategory::Log));
}

#[test]
fn test_mcp_and_doctor_extended_schemas() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. Codex official [mcp_servers.<name>]
    let codex_cfg = home.join(".codex/config.toml");
    fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
    fs::write(
        &codex_cfg,
        r#"# Keep Codex comment
[mcp_servers.alive]
command = "sh"

[mcp_servers.exa]
url = "https://mcp.exa.ai/mcp"

[mcp_servers.dead_codex]
command = "/nonexistent/codex_mcp_xyz"
"#,
    )
    .unwrap();

    // 2. Claude Desktop claude_desktop_config.json
    let desktop_cfg =
        home.join("Library/Application Support/Claude-qoder-cn-3p/claude_desktop_config.json");
    fs::create_dir_all(desktop_cfg.parent().unwrap()).unwrap();
    fs::write(
        &desktop_cfg,
        r#"{
  "mcpServers": {
    "alive_desktop": { "command": "sh" },
    "dead_desktop": { "command": "/nonexistent/desktop_mcp_xyz" }
  }
}"#,
    )
    .unwrap();

    // 3. ~/.claude.json nested projects.<path>.mcpServers
    let claude_json = home.join(".claude.json");
    fs::write(
        &claude_json,
        r#"{
  "projects": {
    "/Users/test/my-app": {
      "mcpServers": {
        "alive_proj": { "command": "sh" },
        "dead_proj": { "command": "/nonexistent/proj_mcp_xyz" }
      }
    }
  }
}"#,
    )
    .unwrap();

    // 4. OpenCode "mcp" with array command & remote entry
    let opencode_cfg = home.join(".config/opencode/opencode.jsonc");
    fs::create_dir_all(opencode_cfg.parent().unwrap()).unwrap();
    fs::write(
        &opencode_cfg,
        r#"{
  // OpenCode comment
  "mcp": {
    "alive_arr": { "type": "local", "command": ["sh", "-c"] },
    "dead_arr": { "type": "local", "command": ["/nonexistent/opencode_arr_xyz", "--stdio"] },
    "remote_srv": { "type": "remote", "url": "https://example.com/mcp" }
  }
}"#,
    )
    .unwrap();

    // 5. Zed context_servers with object command
    let zed_cfg = home.join("Library/Application Support/Zed/settings.json");
    fs::create_dir_all(zed_cfg.parent().unwrap()).unwrap();
    fs::write(
        &zed_cfg,
        r#"{
  // Zed comment
  "context_servers": {
    "alive_zed": { "command": { "path": "sh" } },
    "dead_zed": { "command": { "path": "/nonexistent/zed_mcp_xyz", "args": [] } }
  }
}"#,
    )
    .unwrap();

    let ctx = old_ctx(home);
    let mcp = audit_mcp(&ctx);
    let dead_names: Vec<&str> = mcp.dead_links.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(mcp.dead_links.len(), 5, "dead_links: {dead_names:?}");
    assert!(dead_names.contains(&"dead_codex"));
    assert!(dead_names.contains(&"dead_desktop"));
    assert!(dead_names.contains(&"dead_proj"));
    assert!(dead_names.contains(&"dead_arr"));
    assert!(dead_names.contains(&"dead_zed"));

    let fix = fix_all_doctors(&ctx).unwrap();
    assert_eq!(fix.fixed_count, 5);
    assert!(fix.reports.iter().all(|r| r.healthy));

    let fixed_codex = fs::read_to_string(&codex_cfg).unwrap();
    assert!(fixed_codex.contains("# Keep Codex comment"));
    assert!(fixed_codex.contains("[mcp_servers.alive]"));
    assert!(fixed_codex.contains("[mcp_servers.exa]"));
    assert!(!fixed_codex.contains("dead_codex"));

    let fixed_desktop = fs::read_to_string(&desktop_cfg).unwrap();
    assert!(fixed_desktop.contains("alive_desktop"));
    assert!(!fixed_desktop.contains("dead_desktop"));

    let fixed_claude_json = fs::read_to_string(&claude_json).unwrap();
    assert!(fixed_claude_json.contains("alive_proj"));
    assert!(!fixed_claude_json.contains("dead_proj"));

    let fixed_opencode = fs::read_to_string(&opencode_cfg).unwrap();
    assert!(fixed_opencode.contains("// OpenCode comment"));
    assert!(fixed_opencode.contains("alive_arr"));
    assert!(fixed_opencode.contains("remote_srv"));
    assert!(!fixed_opencode.contains("dead_arr"));

    let fixed_zed = fs::read_to_string(&zed_cfg).unwrap();
    assert!(fixed_zed.contains("// Zed comment"));
    assert!(fixed_zed.contains("alive_zed"));
    assert!(!fixed_zed.contains("dead_zed"));
}

#[test]
fn test_permanent_clean_bypasses_trash() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    let log_dir = home.join(".claude/debug");
    fs::create_dir_all(&log_dir).unwrap();
    let log_file = log_dir.join("old.log");
    fs::write(&log_file, "old debug log").unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: Some(vec!["claude".to_string()]),
            lang: Some(Language::En),
        },
    );
    let item_id = results[0].items[0].id.clone();

    let report = clean(
        &ctx,
        &CleanOptions {
            exempt_hours: Some(24),
            dry_run: false,
            agent_filter: None,
            selected_ids: Some(vec![item_id]),
            only_recommended: false,
            lang: Some(Language::En),
            permanent: true,
        },
    )
    .unwrap();

    assert!(report.batch_id.is_none());
    assert_eq!(report.cleaned_count, 1);
    assert!(report.freed_bytes > 0);
    assert!(report.errors.is_empty());
    assert!(!log_dir.exists() && !log_file.exists());
    assert!(list_batches(&ctx).is_empty());
}

#[test]
fn test_config_ignore_whitelist_and_progress_callback() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    let claude_debug = home.join(".claude/debug");
    let claude_paste = home.join(".claude/paste-cache");
    fs::create_dir_all(&claude_debug).unwrap();
    fs::create_dir_all(&claude_paste).unwrap();
    fs::write(claude_debug.join("a.log"), "debug").unwrap();
    fs::write(claude_paste.join("b.txt"), "paste").unwrap();

    // Ignore debug directory & hide opencode agent entirely
    let ctx = old_ctx(home);
    fs::create_dir_all(home.join(".local/share/opencode/log")).unwrap();
    fs::write(home.join(".local/share/opencode/log/app.log"), "ignored").unwrap();

    add_ignored_path(&ctx, "~/.claude/debug").unwrap();
    let mut cfg = load_config(&ctx);
    cfg.ignored_agents = vec!["opencode".to_string()];
    save_config(&ctx, &cfg).unwrap();

    let mut progress_events = Vec::new();
    let results = scan_all_with_progress(&ctx, &ScanOptions::default(), |p| {
        progress_events.push(p);
    });
    assert!(!progress_events.is_empty());
    assert!(progress_events.iter().all(|p| p.total >= p.completed));
    assert!(!results.iter().any(|r| r.agent == "opencode"));

    let claude = results.iter().find(|r| r.agent == "claude").unwrap();
    let debug_item = claude
        .items
        .iter()
        .find(|i| i.path.ends_with("debug"))
        .unwrap();
    assert_eq!(debug_item.recommendation, CleanRecommendation::Exempt);
    let paste_item = claude
        .items
        .iter()
        .find(|i| i.path.ends_with("paste-cache"))
        .unwrap();
    assert_eq!(paste_item.recommendation, CleanRecommendation::Recommended);
}

#[test]
fn test_selective_doctor_fix_backup_restore_and_mcp_conflicts() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    fs::create_dir_all(home.join(".claude")).unwrap();
    let claude_cfg = home.join(".claude/settings.json");
    fs::write(
        &claude_cfg,
        r#"{
  "mcpServers": {
    "dead_one": { "command": "nonexistent_cmd_alpha_111" },
    "dead_two": { "command": "nonexistent_cmd_beta_222" },
    "shared_srv": { "command": "sh", "args": ["-c", "echo claude"] }
  }
}"#,
    )
    .unwrap();

    fs::create_dir_all(home.join(".cursor")).unwrap();
    fs::write(
        home.join(".cursor/mcp.json"),
        r#"{
  "mcpServers": {
    "shared_srv": { "command": "sh", "args": ["-c", "echo cursor"] }
  }
}"#,
    )
    .unwrap();

    let ctx = old_ctx(home);
    let mcp = audit_mcp(&ctx);
    assert_eq!(mcp.conflicts.len(), 1);
    assert_eq!(mcp.conflicts[0].len(), 2);

    // Fix only dead_one, leaving dead_two intact
    let fix = fix_doctor_issues(&ctx, Some(&["claude:dead_mcp:dead_one".to_string()])).unwrap();
    assert_eq!(fix.fixed_count, 1);
    let after_partial = fs::read_to_string(&claude_cfg).unwrap();
    assert!(!after_partial.contains("dead_one"));
    assert!(after_partial.contains("dead_two"));

    // Restore from backup and confirm dead_one returns
    let backups = list_backups(&ctx);
    assert_eq!(backups.len(), 1);
    let restore_rep = restore_backup(&ctx, &backups[0].id).unwrap();
    assert!(restore_rep.restored);
    assert!(fs::read_to_string(&claude_cfg)
        .unwrap()
        .contains("dead_one"));
}

#[test]
fn test_cross_platform_paths_and_mountpoints() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // Windows AppData Cursor cache & Linux XDG Zed cache
    let win_cursor_cache = home.join("AppData/Roaming/Cursor/Cache");
    fs::create_dir_all(&win_cursor_cache).unwrap();
    fs::write(win_cursor_cache.join("data_0"), "win-cache").unwrap();

    let linux_zed_cache = home.join(".cache/Zed");
    fs::create_dir_all(&linux_zed_cache).unwrap();
    fs::write(linux_zed_cache.join("shader.bin"), "linux-cache").unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(&ctx, &ScanOptions::default());
    assert!(results
        .iter()
        .any(|r| r.agent == "cursor" && !r.items.is_empty()));
    assert!(results
        .iter()
        .any(|r| r.agent == "zed" && !r.items.is_empty()));

    assert_eq!(
        extract_external_mountpoint(Path::new("/run/media/alice/SSD/proj"))
            .unwrap()
            .to_string_lossy(),
        "/run/media/alice/SSD"
    );
    assert_eq!(
        extract_external_mountpoint(Path::new("E:\\Projects\\app"))
            .unwrap()
            .to_string_lossy(),
        "E:\\"
    );
}

#[test]
fn test_windows_appdata_mcp_and_agent_discovery() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // Windows AppData/Roaming dynamic MCP configs: Claude Desktop, Cursor User/mcp.json, and Cline extension
    let claude_desktop = home.join("AppData/Roaming/Claude/claude_desktop_config.json");
    fs::create_dir_all(claude_desktop.parent().unwrap()).unwrap();
    fs::write(
        &claude_desktop,
        r#"{"mcpServers":{"dead_win_claude":{"command":"nonexistent_win_cmd_1"}}}"#,
    )
    .unwrap();

    let cursor_user_mcp = home.join("AppData/Roaming/Cursor/User/mcp.json");
    fs::create_dir_all(cursor_user_mcp.parent().unwrap()).unwrap();
    fs::write(
        &cursor_user_mcp,
        r#"{"mcpServers":{"dead_win_cursor":{"command":"nonexistent_win_cmd_2"}}}"#,
    )
    .unwrap();

    let cline_mcp = home.join(
        "AppData/Roaming/Code/User/globalStorage/saoudrizwan.claude-dev/settings/cline_mcp_settings.json",
    );
    fs::create_dir_all(cline_mcp.parent().unwrap()).unwrap();
    fs::write(
        &cline_mcp,
        r#"{"mcpServers":{"dead_win_cline":{"command":"nonexistent_win_cmd_3"}}}"#,
    )
    .unwrap();

    // Windows AppData/Roaming unknown agent directory
    let custom_agent_logs = home.join("AppData/Roaming/MyCustomAgent/logs");
    fs::create_dir_all(&custom_agent_logs).unwrap();
    fs::write(custom_agent_logs.join("agent.log"), "windows log").unwrap();

    let ctx = old_ctx(home);
    let mcp = audit_mcp(&ctx);
    let dead_names: Vec<&str> = mcp.dead_links.iter().map(|e| e.name.as_str()).collect();
    assert!(dead_names.contains(&"dead_win_claude"));
    assert!(dead_names.contains(&"dead_win_cursor"));
    assert!(dead_names.contains(&"dead_win_cline"));

    let results = scan_all(&ctx, &ScanOptions::default());
    let custom = results
        .iter()
        .find(|r| r.agent == "mycustomagent")
        .expect("expected unknown AppData/Roaming agent to be discovered");
    assert!(custom.items.iter().any(|i| i.path.ends_with("logs")));
}

#[test]
fn test_argument_level_dead_link_detection_and_doctor_fix() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // Hermetic fake runner binaries so tests do not depend on host PATH
    let bin_dir = home.join("bin");
    fs::create_dir_all(&bin_dir).unwrap();
    let make_runner = |name: &str| {
        #[cfg(windows)]
        let fname = format!("{name}.exe");
        #[cfg(not(windows))]
        let fname = name.to_string();
        let p = bin_dir.join(fname);
        fs::write(&p, "stub").unwrap();
        p.to_string_lossy().to_string()
    };
    let fake_node = make_runner("node");
    let fake_python = make_runner("python3");
    let fake_uv = make_runner("uv");

    // Existing & missing local MCP targets
    let good_js = home.join("mcp/good.js");
    fs::create_dir_all(good_js.parent().unwrap()).unwrap();
    fs::write(&good_js, "console.log('ok')").unwrap();
    let missing_js = home.join("mcp/deleted.js");

    let uv_good_dir = home.join("uv-good");
    fs::create_dir_all(&uv_good_dir).unwrap();
    fs::write(uv_good_dir.join("server.py"), "print('ok')").unwrap();
    let uv_missing_dir = home.join("uv-missing");

    // 1. Claude JSONC settings with alive, dead script, dead tilde python, template var, and -m module
    let claude_cfg = home.join(".claude/settings.json");
    fs::create_dir_all(claude_cfg.parent().unwrap()).unwrap();
    fs::write(
        &claude_cfg,
        format!(
            r#"{{
  // Keep Claude comment
  "mcpServers": {{
    "alive_node": {{ "command": {}, "args": [{}] }},
    "dead_node_script": {{ "command": {}, "args": [{}] }},
    "dead_py_tilde": {{ "command": {}, "args": ["~/mcp/deleted.py"] }},
    "template_var_ok": {{ "command": {}, "args": ["${{workspaceFolder}}/dist/index.js"] }},
    "python_module_ok": {{ "command": {}, "args": ["-m", "mcp_server_git", "--repo", "/nonexistent/repo"] }}
  }}
}}
"#,
            json!(fake_node),
            json!(good_js.to_string_lossy()),
            json!(fake_node),
            json!(missing_js.to_string_lossy()),
            json!(fake_python),
            json!(fake_node),
            json!(fake_python),
        ),
    )
    .unwrap();

    // 2. Codex TOML with alive uv --directory and dead uv --directory
    let codex_cfg = home.join(".codex/config.toml");
    fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
    fs::write(
        &codex_cfg,
        format!(
            r#"# Keep Codex comment
[mcp_servers.alive_uv]
command = {}
args = ["--directory", {}, "run", "server.py"]

[mcp_servers.dead_uv_dir]
command = {}
args = ["--directory", {}, "run", "my-mcp"]
"#,
            json!(fake_uv),
            json!(uv_good_dir.to_string_lossy()),
            json!(fake_uv),
            json!(uv_missing_dir.to_string_lossy()),
        ),
    )
    .unwrap();

    // 3. DSH YAML with dead relative script inside existing uv --directory
    let dsh_cfg = home.join(".dsh/settings.yaml");
    fs::create_dir_all(dsh_cfg.parent().unwrap()).unwrap();
    fs::write(
        &dsh_cfg,
        format!(
            r#"# Keep DSH comment
mcpServers:
  alive_yaml:
    command: {}
    args:
      - {}
  dead_uv_script:
    command: {}
    args:
      - --directory
      - {}
      - run
      - missing_entry.py
"#,
            json!(fake_node),
            json!(good_js.to_string_lossy()),
            json!(fake_uv),
            json!(uv_good_dir.to_string_lossy()),
        ),
    )
    .unwrap();

    let ctx = old_ctx(home);

    // MCP audit detects exact 4 argument-level dead links with 0 false positives
    let mcp = audit_mcp(&ctx);
    let dead_names: Vec<&str> = mcp.dead_links.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(dead_names.len(), 4, "dead_links: {dead_names:?}");
    assert!(dead_names.contains(&"dead_node_script"));
    assert!(dead_names.contains(&"dead_py_tilde"));
    assert!(dead_names.contains(&"dead_uv_dir"));
    assert!(dead_names.contains(&"dead_uv_script"));

    // Doctor reports all 4 issues with descriptive missing-local-path messages
    let initial = run_all_doctors(&ctx);
    let issues: Vec<_> = initial.iter().flat_map(|r| &r.issues).collect();
    assert_eq!(issues.len(), 4, "doctor issues: {issues:?}");
    assert!(issues
        .iter()
        .all(|i| i.auto_fixable && i.message.contains("references missing local path:")));

    // Fix removes all 4 dead entries while preserving comments and alive/template entries
    let fix = fix_all_doctors(&ctx).unwrap();
    assert_eq!(fix.fixed_count, 4);
    assert!(fix.reports.iter().all(|r| r.healthy));

    let fixed_claude = fs::read_to_string(&claude_cfg).unwrap();
    assert!(fixed_claude.contains("// Keep Claude comment"));
    assert!(fixed_claude.contains("alive_node"));
    assert!(fixed_claude.contains("template_var_ok"));
    assert!(fixed_claude.contains("python_module_ok"));
    assert!(!fixed_claude.contains("dead_node_script"));
    assert!(!fixed_claude.contains("dead_py_tilde"));

    let fixed_codex = fs::read_to_string(&codex_cfg).unwrap();
    assert!(fixed_codex.contains("# Keep Codex comment"));
    assert!(fixed_codex.contains("[mcp_servers.alive_uv]"));
    assert!(!fixed_codex.contains("dead_uv_dir"));

    let fixed_dsh = fs::read_to_string(&dsh_cfg).unwrap();
    assert!(fixed_dsh.contains("# Keep DSH comment"));
    assert!(fixed_dsh.contains("alive_yaml:"));
    assert!(!fixed_dsh.contains("dead_uv_script"));
}

#[test]
fn test_subitem_scanning_protects_active_and_cleans_stale_entries() {
    use std::time::{Duration, SystemTime};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let old_time = SystemTime::now() - Duration::from_secs(72 * 3600);

    let write_with_age = |path: &Path, data: &[u8], is_old: bool| {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
        if is_old {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }
    };

    // 1. Gemini Antigravity brain: 1 old conversation + 1 active conversation
    let ag_old = home.join(".gemini/antigravity/brain/conv-old/note.md");
    let ag_active = home.join(".gemini/antigravity/brain/conv-active/note.md");
    write_with_age(&ag_old, b"old brain archive", true);
    write_with_age(&ag_active, b"active brain session", false);

    // 2. Cursor projects: 1 old project + 1 active project
    let cursor_old = home.join(".cursor/projects/proj-old/cache.bin");
    let cursor_active = home.join(".cursor/projects/proj-active/cache.bin");
    write_with_age(&cursor_old, b"old project cache", true);
    write_with_age(&cursor_active, b"active project cache", false);

    // 3. OpenCode snapshot: 1 old shadow git repo + 1 active shadow git repo
    let oc_old = home.join(".local/share/opencode/snapshot/snap-old/pack.dat");
    let oc_active = home.join(".local/share/opencode/snapshot/snap-active/pack.dat");
    write_with_age(&oc_old, b"old snapshot pack", true);
    write_with_age(&oc_active, b"active snapshot pack", false);

    // 4. Codex archived_sessions: 1 old file + 1 active file
    let codex_old = home.join(".codex/archived_sessions/old-session.jsonl");
    let codex_active = home.join(".codex/archived_sessions/active-session.jsonl");
    write_with_age(&codex_old, b"{\"old\":true}\n", true);
    write_with_age(&codex_active, b"{\"active\":true}\n", false);

    // 5. Claude file-history: 1 old session dir + 1 active session dir
    let claude_old = home.join(".claude/file-history/sess-old/v1.txt");
    let claude_active = home.join(".claude/file-history/sess-active/v1.txt");
    write_with_age(&claude_old, b"old file history", true);
    write_with_age(&claude_active, b"active file history", false);

    // Use real wall-clock time so 24h active session guard applies
    let mut ctx = CleanerContext::with_home(home.to_path_buf());
    ctx.skip_system_processes = true;

    let results = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: None,
            lang: Some(Language::En),
        },
    );

    let find_item = |agent: &str, suffix: &str| {
        results
            .iter()
            .find(|r| r.agent == agent)
            .unwrap_or_else(|| panic!("missing agent {agent}"))
            .items
            .iter()
            .find(|i| path_ends_with(&i.path, suffix))
            .unwrap_or_else(|| panic!("missing sub-item {suffix} for agent {agent}"))
    };

    // Active sub-items MUST be Exempt; old sub-items MUST be cleanable (NOT blocked by active sibling)
    assert_eq!(
        find_item("gemini", "brain/conv-active").recommendation,
        CleanRecommendation::Exempt
    );
    assert_eq!(
        find_item("gemini", "brain/conv-old").recommendation,
        CleanRecommendation::Optional
    );

    assert_eq!(
        find_item("cursor", "projects/proj-active").recommendation,
        CleanRecommendation::Exempt
    );
    assert_eq!(
        find_item("cursor", "projects/proj-old").recommendation,
        CleanRecommendation::Optional
    );

    assert_eq!(
        find_item("opencode", "snapshot/snap-active").recommendation,
        CleanRecommendation::Exempt
    );
    assert_eq!(
        find_item("opencode", "snapshot/snap-old").recommendation,
        CleanRecommendation::Optional
    );

    assert_eq!(
        find_item("codex", "archived_sessions/active-session.jsonl").recommendation,
        CleanRecommendation::Exempt
    );
    assert_eq!(
        find_item("codex", "archived_sessions/old-session.jsonl").recommendation,
        CleanRecommendation::Optional
    );

    assert_eq!(
        find_item("claude", "file-history/sess-active").recommendation,
        CleanRecommendation::Exempt
    );
    assert_eq!(
        find_item("claude", "file-history/sess-old").recommendation,
        CleanRecommendation::Optional
    );

    // Cleaning non-exempt items must remove all 5 old sub-items while preserving all 5 active ones
    let clean_report = clean(
        &ctx,
        &CleanOptions {
            exempt_hours: Some(24),
            dry_run: false,
            agent_filter: None,
            selected_ids: None,
            only_recommended: false,
            lang: Some(Language::En),
            permanent: false,
        },
    )
    .unwrap();
    assert_eq!(clean_report.cleaned_count, 5);
    assert!(!ag_old.exists() && ag_active.exists());
    assert!(!cursor_old.exists() && cursor_active.exists());
    assert!(!oc_old.exists() && oc_active.exists());
    assert!(!codex_old.exists() && codex_active.exists());
    assert!(!claude_old.exists() && claude_active.exists());

    // Batch restore brings back all 5 cleaned sub-items
    let batch_id = clean_report.batch_id.expect("batch_id");
    let restore = restore_batch(&ctx, &batch_id).unwrap();
    assert_eq!(restore.restored, 5);
    assert!(
        ag_old.exists()
            && cursor_old.exists()
            && oc_old.exists()
            && codex_old.exists()
            && claude_old.exists()
    );
}

#[test]
fn test_nested_size_no_double_counting_across_targets() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. Windows-style nested support + Cache + logs under AppData/Local/Cursor
    let cursor_local = home.join("AppData/Local/Cursor");
    fs::create_dir_all(cursor_local.join("Cache")).unwrap();
    fs::create_dir_all(cursor_local.join("logs")).unwrap();
    fs::write(cursor_local.join("Cache/c.bin"), vec![1u8; 1000]).unwrap();
    fs::write(cursor_local.join("logs/l.log"), vec![2u8; 500]).unwrap();
    fs::write(cursor_local.join("state.db"), vec![3u8; 250]).unwrap();

    // 2. Claude orphan project directory containing a >10MB bloated JSONL file
    let missing_proj = home.join("deleted-big-proj");
    let orphan_dir = home.join(".claude/projects/-Users-me-deleted-big-proj");
    fs::create_dir_all(&orphan_dir).unwrap();
    let mut big_jsonl =
        format!("{}\n", json!({ "cwd": missing_proj.to_string_lossy() })).into_bytes();
    big_jsonl.resize(10 * 1024 * 1024 + 2048, b' ');
    let expected_claude_bytes = big_jsonl.len() as u64;
    fs::write(orphan_dir.join("huge.jsonl"), &big_jsonl).unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: Some(vec!["cursor".to_string(), "claude".to_string()]),
            lang: Some(Language::En),
        },
    );

    let cursor = results.iter().find(|r| r.agent == "cursor").unwrap();
    // Exact sum: 1000 + 500 + 250 = 1750 (NOT double-counting Cache or logs!)
    assert_eq!(cursor.disk_usage_bytes, 1750);
    // Cleanable: Cache (1000) + logs (500) = 1500
    assert_eq!(cursor.total_bytes, 1500);

    let claude = results.iter().find(|r| r.agent == "claude").unwrap();
    // Only OrphanSession emitted (NOT both OrphanSession + nested BloatedJsonl)
    assert_eq!(claude.items.len(), 1);
    assert_eq!(claude.items[0].category, ScanCategory::OrphanSession);
    assert_eq!(claude.total_bytes, expected_claude_bytes);
    assert_eq!(claude.disk_usage_bytes, expected_claude_bytes);
}

#[test]
fn test_subitem_empty_sibling_protection_and_merged_custom_target_usage() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. Sub-item dir with 1 old non-empty child + 1 newly created empty child (active session)
    // Must emit ONLY the old child and NEVER fall back to removing the container dir / empty sibling.
    let fh_dir = home.join(".claude/file-history");
    let old_sess = fh_dir.join("sess-old");
    let active_empty_sess = fh_dir.join("sess-active-empty");
    fs::create_dir_all(&old_sess).unwrap();
    fs::create_dir_all(&active_empty_sess).unwrap();
    let old_file = old_sess.join("v1.txt");
    fs::write(&old_file, vec![7u8; 600]).unwrap();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(72 * 3600);
    fs::OpenOptions::new()
        .write(true)
        .open(&old_file)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    // 2. Custom target augmenting built-in `claude` with overlapping subdir inside `~/.claude`
    let extra_cache = home.join(".claude/custom-cache");
    fs::create_dir_all(&extra_cache).unwrap();
    let extra_file = extra_cache.join("c.bin");
    fs::write(&extra_file, vec![9u8; 400]).unwrap();
    fs::OpenOptions::new()
        .write(true)
        .open(&extra_file)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    let cfg_dir = home.join(".agent-cleaner");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::write(
        cfg_dir.join("targets.toml"),
        r#"
[[targets]]
id = "claude"
usage_dirs = ["~/.claude"]
cleanable = [
  { path = "~/.claude/custom-cache", category = "cache", description = "Custom Claude cache" }
]
"#,
    )
    .unwrap();

    let ctx = CleanerContext::with_home(home.to_path_buf());
    let results = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: Some(vec!["claude".to_string()]),
            lang: Some(Language::En),
        },
    );
    let claude = results.iter().find(|r| r.agent == "claude").unwrap();

    // Merged built-in + custom `claude` must NOT double-count `~/.claude` (600 + 400 = 1000)
    assert_eq!(claude.disk_usage_bytes, 1000);
    assert_eq!(claude.total_bytes, 1000);

    // Must emit `file-history/sess-old` (NOT parent `file-history`)
    assert!(claude
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".claude/file-history/sess-old")));
    assert!(!claude
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".claude/file-history")));

    // Cleaning removes `sess-old` and `custom-cache` while preserving `sess-active-empty` & `file-history`
    let report = clean(
        &ctx,
        &CleanOptions {
            exempt_hours: Some(24),
            dry_run: false,
            agent_filter: Some(vec!["claude".to_string()]),
            selected_ids: None,
            only_recommended: false,
            lang: Some(Language::En),
            permanent: false,
        },
    )
    .unwrap();
    assert_eq!(report.cleaned_count, 2);
    assert!(!old_sess.exists());
    assert!(!extra_cache.exists());
    assert!(fh_dir.exists() && active_empty_sess.exists());
}

#[test]
fn test_accidental_deletion_guards_across_targets() {
    use std::time::{Duration, SystemTime};

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();
    let old_time = SystemTime::now() - Duration::from_secs(72 * 3600);

    let write_with_age = |path: &Path, data: &[u8], is_old: bool| {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, data).unwrap();
        if is_old {
            fs::OpenOptions::new()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(old_time)
                .unwrap();
        }
    };

    // 1. Codex active session rollout file (>24h old) MUST NEVER be flagged or deleted
    let codex_active_rollout =
        home.join(".codex/sessions/2026/12/13/rollout-2026-12-13T05-18-46-abc.jsonl");
    write_with_age(
        &codex_active_rollout,
        b"{\"type\":\"session_meta\"}\n",
        true,
    );

    // 2. Codex SQLite log groups:
    //    - old main DB + recent WAL => whole group MUST be Exempt
    //    - old SQLite log DB with no recent WAL => Optional (never auto-recommended)
    let codex_logs_db = home.join(".codex/logs_2.sqlite");
    let codex_logs_wal = home.join(".codex/logs_2.sqlite-wal");
    let codex_old_logs_db = home.join(".codex/logs_1.sqlite");
    let codex_viz = home.join(".codex/visualizations/2026/chart.html");
    write_with_age(&codex_logs_db, b"sqlite-main", true);
    write_with_age(&codex_logs_wal, b"recent-wal-write", false);
    write_with_age(&codex_old_logs_db, b"old-sqlite-log", true);
    write_with_age(&codex_viz, b"<html>chart</html>", true);

    // 3. Recent Tmp & Updater MUST respect the 24h active guard
    let recent_tmp = home.join(".codex/.tmp/in-flight.tmp");
    let recent_scratch = home.join(".gemini/antigravity/scratch/active.txt");
    let recent_updater = home.join("Library/Caches/com.anthropic.claudefordesktop.ShipIt/pkg.zip");
    write_with_age(&recent_tmp, b"working", false);
    write_with_age(&recent_scratch, b"working", false);
    write_with_age(&recent_updater, b"downloading", false);

    // 4. Claude mixed project dir: latest session points to missing worktree, older session points
    // to existing project => MUST NOT be flagged as OrphanSession
    let alive_proj = home.join("codes/real-project");
    fs::create_dir_all(&alive_proj).unwrap();
    let mixed_claude_dir = home.join(".claude/projects/-Users-me-codes-real-project");
    write_with_age(
        &mixed_claude_dir.join("older-valid.jsonl"),
        format!("{}\n", json!({ "cwd": alive_proj.to_string_lossy() })).as_bytes(),
        true,
    );
    write_with_age(
        &mixed_claude_dir.join("newer-worktree.jsonl"),
        format!(
            "{}\n",
            json!({ "cwd": home.join("codes/deleted-worktree").to_string_lossy() })
        )
        .as_bytes(),
        false,
    );

    // 5. Claude orphan project with non-empty memory/ => downgraded to Optional
    let orphan_with_mem = home.join(".claude/projects/-Users-me-codes-old-with-mem");
    write_with_age(
        &orphan_with_mem.join("s1.jsonl"),
        format!(
            "{}\n",
            json!({ "cwd": home.join("codes/deleted-with-mem").to_string_lossy() })
        )
        .as_bytes(),
        true,
    );
    write_with_age(
        &orphan_with_mem.join("memory/MEMORY.md"),
        b"# Important memory",
        true,
    );

    // 6. Claude >10MB active JSONL transcript => Optional (never auto-recommended)
    let mut big_jsonl =
        format!("{}\n", json!({ "cwd": alive_proj.to_string_lossy() })).into_bytes();
    big_jsonl.resize(10 * 1024 * 1024 + 1024, b' ');
    let big_jsonl_path = mixed_claude_dir.join("long-session.jsonl");
    write_with_age(&big_jsonl_path, &big_jsonl, true);

    // 7. OpenCode storage & bin, ZCode rollout/visualizations/artifacts, Continue dev_data => Optional
    let oc_storage = home.join(".local/share/opencode/storage/session/s1.json");
    let oc_bin = home.join(".local/share/opencode/bin/rust-analyzer");
    let zcode_rollout = home.join(".zcode/cli/rollout/session-1.jsonl");
    let zcode_viz = home.join(".zcode/v2/visualizations/chart.html");
    let zcode_art = home.join(".zcode/cli/artifacts/out.txt");
    let continue_dev = home.join(".continue/dev_data/events.jsonl");
    write_with_age(&oc_storage, b"{}", true);
    write_with_age(&oc_bin, b"bin", true);
    write_with_age(&zcode_rollout, b"{}", true);
    write_with_age(&zcode_viz, b"<html>viz</html>", true);
    write_with_age(&zcode_art, b"artifact", true);
    write_with_age(&continue_dev, b"{}", true);

    // 8. DSH unmatched non-tmp workspace session dir => Optional
    fs::create_dir_all(home.join(".dsh/storages")).unwrap();
    fs::write(
        home.join(".dsh/storages/workspace.json"),
        r#"{"tables":{"workspaces":{"ws-1":{"path":"/other","sessionIds":["session-x"]}}}}"#,
    )
    .unwrap();
    let dsh_unmatched = home.join(".dsh/sessions/--Users-me-weird-path--/session-unmatched/s.zstd");
    write_with_age(&dsh_unmatched, b"data", true);

    // 9. One genuinely safe old log file to confirm Recommended clean still works
    let safe_old_log = home.join(".claude/debug/stale.log");
    write_with_age(&safe_old_log, b"stale debug log", true);

    let mut ctx = CleanerContext::with_home(home.to_path_buf());
    ctx.skip_system_processes = true;

    let results = scan_all(
        &ctx,
        &ScanOptions {
            exempt_hours: Some(24),
            agent_filter: None,
            lang: Some(Language::En),
        },
    );

    let all_items: Vec<_> = results.iter().flat_map(|r| &r.items).collect();

    // Codex active session must not appear in cleanable items at all
    assert!(!all_items
        .iter()
        .any(|i| i.path.contains(".codex/sessions") || i.path.contains(".codex\\sessions")));
    // Codex disk usage still counts `~/.codex`
    let codex_res = results.iter().find(|r| r.agent == "codex").unwrap();
    assert!(codex_res.disk_usage_bytes > 0);

    // Codex SQLite main DB protected by recent WAL sibling
    let db_item = all_items
        .iter()
        .find(|i| path_ends_with(&i.path, ".codex/logs_2.sqlite"))
        .unwrap();
    assert_eq!(db_item.recommendation, CleanRecommendation::Exempt);

    // Recent Tmp & Updater are Exempt
    for suffix in [
        ".codex/.tmp",
        ".gemini/antigravity/scratch",
        "com.anthropic.claudefordesktop.ShipIt",
    ] {
        let it = all_items
            .iter()
            .find(|i| path_ends_with(&i.path, suffix))
            .unwrap_or_else(|| panic!("expected item ending with {suffix}"));
        assert_eq!(
            it.recommendation,
            CleanRecommendation::Exempt,
            "recent {suffix} must be Exempt"
        );
    }

    // Mixed Claude project is NOT an orphan
    assert!(!all_items
        .iter()
        .any(|i| path_ends_with(&i.path, "-Users-me-codes-real-project")));

    // Orphan with memory, BloatedJsonl, Codex SQLite logs & visualizations, OpenCode storage/bin,
    // ZCode rollout/visualizations/artifacts, Continue dev_data, and DSH unmatched session MUST all be Optional
    for suffix in [
        "-Users-me-codes-old-with-mem",
        "long-session.jsonl",
        ".codex/logs_1.sqlite",
        ".codex/visualizations",
        "opencode/storage",
        "opencode/bin",
        ".zcode/cli/rollout",
        ".zcode/v2/visualizations",
        ".zcode/cli/artifacts",
        ".continue/dev_data",
        "--Users-me-weird-path--",
    ] {
        let it = all_items
            .iter()
            .find(|i| path_ends_with(&i.path, suffix))
            .unwrap_or_else(|| panic!("expected item ending with {suffix}"));
        assert_eq!(
            it.recommendation,
            CleanRecommendation::Optional,
            "{suffix} must be Optional, not Recommended"
        );
    }

    // Default MCP cleaner_clean (omitting onlyRecommended & selectedIds) must only remove safe_old_log
    let clean_req = json!({
        "jsonrpc": "2.0",
        "id": 99,
        "method": "tools/call",
        "params": { "name": "cleaner_clean", "arguments": {} }
    })
    .to_string();
    let resp: serde_json::Value =
        serde_json::from_str(&handle_rpc_line(&ctx, &clean_req).unwrap()).unwrap();
    let report_json: serde_json::Value =
        serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(report_json["cleanedCount"], 1);

    // Verify every protected / optional file still exists, while safe_old_log was moved to trash
    assert!(!safe_old_log.exists());
    assert!(codex_active_rollout.exists());
    assert!(codex_logs_db.exists());
    assert!(codex_logs_wal.exists());
    assert!(codex_old_logs_db.exists());
    assert!(codex_viz.exists());
    assert!(recent_tmp.exists());
    assert!(recent_scratch.exists());
    assert!(recent_updater.exists());
    assert!(big_jsonl_path.exists());
    assert!(orphan_with_mem.join("memory/MEMORY.md").exists());
    assert!(oc_storage.exists());
    assert!(oc_bin.exists());
    assert!(zcode_rollout.exists());
    assert!(zcode_viz.exists());
    assert!(zcode_art.exists());
    assert!(continue_dev.exists());
    assert!(dsh_unmatched.exists());
}

#[test]
fn test_probe_audit_guards_false_positives_and_recovers_missed_caches() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    // 1. False positives that MUST be excluded ("防止多了"):
    //    - Agent Cleaner's own cache directory
    fs::create_dir_all(home.join("Library/Caches/dev.agentcleaner.desktop")).unwrap();
    fs::write(
        home.join("Library/Caches/dev.agentcleaner.desktop/Cache.db"),
        "self cache",
    )
    .unwrap();
    //    - Unrelated macOS app cache that happens to contain a generic `sessions/` folder
    fs::create_dir_all(home.join("Library/Caches/MacEven/sessions")).unwrap();
    fs::write(
        home.join("Library/Caches/MacEven/sessions/s1.json"),
        "unrelated app",
    )
    .unwrap();
    //    - Chromium Partition auth/storage data (MUST NEVER be flagged alongside Partition Cache)
    let ag_part = home.join("Library/Application Support/Antigravity/Partitions/hub-browser-1");
    fs::create_dir_all(ag_part.join("Cache")).unwrap();
    fs::write(ag_part.join("Cache/data_0"), vec![1u8; 4096]).unwrap();
    fs::create_dir_all(ag_part.join("Local Storage")).unwrap();
    fs::write(ag_part.join("Local Storage/auth.ldb"), "secret-login").unwrap();
    fs::create_dir_all(ag_part.join("IndexedDB")).unwrap();
    fs::write(ag_part.join("IndexedDB/db"), "user-data").unwrap();

    // 2. Previously missed caches & fragmented sub-apps ("防止少了"):
    //    - Claude Cache.noindex, Shared Dictionary, ~/.claude/cache, and .claude-cage-us-isp
    let claude_sup = home.join("Library/Application Support/Claude");
    fs::create_dir_all(claude_sup.join("Cache.noindex/Cache_Data")).unwrap();
    fs::write(
        claude_sup.join("Cache.noindex/Cache_Data/f0"),
        vec![2u8; 2048],
    )
    .unwrap();
    fs::create_dir_all(claude_sup.join("Shared Dictionary/cache")).unwrap();
    fs::write(
        claude_sup.join("Shared Dictionary/cache/d0"),
        vec![3u8; 1024],
    )
    .unwrap();
    fs::create_dir_all(home.join(".claude/cache")).unwrap();
    fs::write(home.join(".claude/cache/changelog.md"), "changelog").unwrap();
    fs::create_dir_all(home.join(".claude-cage-us-isp/logs")).unwrap();
    fs::write(home.join(".claude-cage-us-isp/logs/cage.log"), "cage log").unwrap();

    //    - Codex turn-diff-snapshots (Optional Snapshot), component_crx_cache, com.openai.sky.app
    fs::create_dir_all(home.join(".codex/turn-diff-snapshots/checkpoints/c1")).unwrap();
    fs::write(
        home.join(".codex/turn-diff-snapshots/checkpoints/c1/diff"),
        "diff",
    )
    .unwrap();
    fs::create_dir_all(home.join("Library/Application Support/Codex/component_crx_cache")).unwrap();
    fs::write(
        home.join("Library/Application Support/Codex/component_crx_cache/crx.bin"),
        "crx",
    )
    .unwrap();
    fs::create_dir_all(home.join("Library/Caches/com.openai.sky.app")).unwrap();
    fs::write(
        home.join("Library/Caches/com.openai.sky.app/Cache.db"),
        "sky cache",
    )
    .unwrap();

    //    - Kimi consolidated caches & updaters
    fs::create_dir_all(home.join("Library/Caches/com.moonshot.kimichat.ShipIt")).unwrap();
    fs::write(
        home.join("Library/Caches/com.moonshot.kimichat.ShipIt/update.zip"),
        "zip",
    )
    .unwrap();
    fs::create_dir_all(home.join("Library/Caches/ai.kimi.cu")).unwrap();
    fs::write(home.join("Library/Caches/ai.kimi.cu/c.bin"), "cu").unwrap();
    fs::create_dir_all(home.join(".kimi_openclaw/config-backups")).unwrap();
    fs::write(home.join(".kimi_openclaw/config-backups/b1.json"), "{}").unwrap();

    //    - WorkBuddy consolidated companion dirs
    fs::create_dir_all(home.join(".workbuddy-computer-use/logs")).unwrap();
    fs::write(home.join(".workbuddy-computer-use/logs/cu.log"), "cu log").unwrap();
    fs::create_dir_all(home.join(".local/share/workbuddy-proxy/logs")).unwrap();
    fs::write(
        home.join(".local/share/workbuddy-proxy/logs/proxy.log"),
        "proxy log",
    )
    .unwrap();

    let ctx = old_ctx(home);
    let results = scan_all(
        &ctx,
        &ScanOptions {
            lang: Some(Language::En),
            ..Default::default()
        },
    );

    // Self-detection and unrelated MacEven must NOT appear
    assert!(!results.iter().any(|r| r.agent.contains("agentcleaner")));
    assert!(!results.iter().any(|r| r.agent == "maceven"));

    // Companion dirs must be consolidated under parent targets (not fragmented)
    assert!(!results.iter().any(|r| r.agent == "claude-cage-us-isp"));
    assert!(!results.iter().any(|r| r.agent == "ai-kimi-cu"));
    assert!(!results.iter().any(|r| r.agent == "kimi-openclaw"));
    assert!(!results.iter().any(|r| r.agent == "workbuddy-computer-use"));
    assert!(!results.iter().any(|r| r.agent == "workbuddy-proxy"));

    // Gemini partition Cache IS detected, while Local Storage / IndexedDB are NOT
    let gemini = results.iter().find(|r| r.agent == "gemini").unwrap();
    assert!(gemini
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "Partitions/hub-browser-1/Cache")));
    assert!(!gemini
        .items
        .iter()
        .any(|i| i.path.contains("Local Storage") || i.path.contains("IndexedDB")));

    // Claude recovered Cache.noindex, Shared Dictionary, ~/.claude/cache, and cage variant logs
    let claude = results.iter().find(|r| r.agent == "claude").unwrap();
    for suffix in [
        "Claude/Cache.noindex",
        "Claude/Shared Dictionary",
        ".claude/cache",
        ".claude-cage-us-isp/logs",
    ] {
        assert!(
            claude.items.iter().any(|i| path_ends_with(&i.path, suffix)),
            "expected claude item ending with {suffix}"
        );
    }

    // Codex recovered turn-diff-snapshots (Optional), component_crx_cache, and sky app cache
    let codex = results.iter().find(|r| r.agent == "codex").unwrap();
    let tds = codex
        .items
        .iter()
        .find(|i| path_ends_with(&i.path, "turn-diff-snapshots"))
        .expect("expected turn-diff-snapshots");
    assert_eq!(tds.category, ScanCategory::Snapshot);
    assert_eq!(tds.recommendation, CleanRecommendation::Optional);
    assert!(codex
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "component_crx_cache")));
    assert!(codex
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "com.openai.sky.app")));

    // Kimi & WorkBuddy consolidated entries
    let kimi = results.iter().find(|r| r.agent == "kimi").unwrap();
    assert!(kimi
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "com.moonshot.kimichat.ShipIt")));
    assert!(kimi
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "ai.kimi.cu")));
    assert!(kimi
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "config-backups")
            && i.recommendation == CleanRecommendation::Optional));

    let wb = results.iter().find(|r| r.agent == "workbuddy").unwrap();
    assert!(wb
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, ".workbuddy-computer-use/logs")));
    assert!(wb
        .items
        .iter()
        .any(|i| path_ends_with(&i.path, "workbuddy-proxy/logs")));
}

#[test]
fn test_streaming_scan_monotonic_sequence_and_exact_totals() {
    use cleaner_core::scanner::scan_all_streaming;
    use cleaner_core::types::ScanStreamPhase;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path();

    fs::create_dir_all(home.join(".claude/debug")).unwrap();
    fs::write(home.join(".claude/debug/a.log"), vec![1u8; 4096]).unwrap();
    fs::create_dir_all(home.join(".codex/cache")).unwrap();
    fs::write(home.join(".codex/cache/b.bin"), vec![2u8; 8192]).unwrap();
    fs::create_dir_all(home.join(".local/share/opencode/log")).unwrap();
    fs::write(
        home.join(".local/share/opencode/log/c.log"),
        vec![3u8; 2048],
    )
    .unwrap();

    let ctx = old_ctx(home);
    let mut events = Vec::new();
    let results = scan_all_streaming(
        &ctx,
        &ScanOptions {
            lang: Some(Language::En),
            ..Default::default()
        },
        42,
        Arc::new(AtomicBool::new(false)),
        |_| {},
        |ev| events.push(ev),
    );

    assert!(events.len() >= 2);
    assert_eq!(events.first().unwrap().phase, ScanStreamPhase::Started);
    assert_eq!(events.last().unwrap().phase, ScanStreamPhase::Finished);

    // Strictly monotonic sequence & scan_id
    let mut prev_seq = 0u64;
    let mut prev_disk = 0u64;
    for ev in &events {
        assert_eq!(ev.scan_id, 42);
        assert!(ev.sequence > prev_seq, "sequence must strictly increase");
        prev_seq = ev.sequence;
        if ev.phase == ScanStreamPhase::Update {
            assert!(
                ev.accumulated_disk_bytes >= prev_disk,
                "accumulated_disk_bytes must be monotonic during updates"
            );
            prev_disk = ev.accumulated_disk_bytes;
        }
    }

    // Final event totals must match returned results exactly (zero double-counting)
    let expected_disk: u64 = results.iter().map(|r| r.disk_usage_bytes).sum();
    let expected_reclaim: u64 = results.iter().map(|r| r.total_bytes).sum();
    let last = events.last().unwrap();
    assert_eq!(last.accumulated_disk_bytes, expected_disk);
    assert_eq!(last.accumulated_reclaimable_bytes, expected_reclaim);
    assert!(last.active_agents.is_empty());
}
