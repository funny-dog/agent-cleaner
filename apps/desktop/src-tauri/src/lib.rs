mod commands;
mod scheduler;
mod tray;

use specta_typescript::Typescript;
use tauri_specta::{collect_commands, Builder, ErrorHandlingMode};

pub fn specta_builder() -> Builder<tauri::Wry> {
    Builder::<tauri::Wry>::new()
        .error_handling(ErrorHandlingMode::Result)
        .commands(collect_commands![
            commands::get_overview,
            commands::get_scan_progress,
            commands::get_scan_stream,
            commands::get_disk_space,
            commands::scan,
            commands::clean,
            commands::list_trash,
            commands::restore_trash_batch,
            commands::purge_trash_batch,
            commands::purge_all_trash,
            commands::prune_trash,
            commands::run_doctor,
            commands::fix_doctors,
            commands::list_backups,
            commands::restore_backup,
            commands::delete_backup,
            commands::prune_backups,
            commands::get_config,
            commands::save_config,
            commands::ignore_path,
            commands::unignore_path,
            commands::ignore_agent,
            commands::unignore_agent,
            commands::audit_mcp,
            commands::kill_orphan_mcp,
            commands::open_dashboard,
            commands::hide_tray_window,
            commands::set_tray_language,
            commands::reveal_in_file_manager,
        ])
}

pub fn export_bindings_to_disk() {
    specta_builder()
        .export(Typescript::default(), "../src/bindings.ts")
        .expect("Failed to export TypeScript bindings");
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = specta_builder();

    #[cfg(debug_assertions)]
    {
        let _ = builder.export(Typescript::default(), "../src/bindings.ts");
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !args.iter().any(|a| a == "--tray") {
                let _ = tray::open_dashboard_window(app);
            }
        }))
        .plugin(tauri_plugin_notification::init())
        .manage(commands::OverviewCache::default())
        .manage(commands::ScanProgressState::default())
        .manage(tray::TrayPopoverState::default())
        .invoke_handler(builder.invoke_handler())
        .setup(|app| {
            tray::setup_tray(app.handle())?;
            scheduler::start_background_scheduler(app.handle().clone());

            // Open dashboard on first launch unless launched in tray-only mode
            let tray_only = std::env::args().any(|a| a == "--tray");
            if !tray_only {
                let _ = tray::open_dashboard_window(app.handle());
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            match event {
                // Keep background tray resident even when all windows are closed
                tauri::RunEvent::ExitRequested { api, code, .. } => {
                    if code.is_none() {
                        api.prevent_exit();
                    }
                }
                #[cfg(target_os = "macos")]
                tauri::RunEvent::Reopen {
                    has_visible_windows,
                    ..
                } => {
                    if !has_visible_windows {
                        let _ = tray::open_dashboard_window(app_handle);
                    }
                }
                _ => {
                    let _ = app_handle;
                }
            }
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn generate_typescript_bindings() {
        super::export_bindings_to_disk();
    }
}
