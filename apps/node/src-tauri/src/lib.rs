//! easyBTX Node — a standalone macOS app that runs a BTX full node in one
//! click, for people who want to support the network. Built on the shared
//! `btx-core` engine (the same code the easyBTX miner runs its node with).
//!
//! Lifecycle model: this is a BACKGROUND SUPPORT app. Closing the window hides
//! it to the menu-bar tray and the node keeps running; only Quit (tray menu or
//! Cmd+Q) stops the node — gracefully, so btxd's shielded-state flush completes
//! and the next start is instant instead of an 8-minute rebuild.

mod ask;
mod commands;
mod fast_forward;
mod read_block_recovery;
mod second_launch;
mod state;
mod tools;
mod tray;
mod update_binding;
mod update_log;
mod update_timer;
mod wallet;
mod webkit_env;
mod window_watchdog;

use tauri::{Emitter, Manager, RunEvent, WindowEvent};

use crate::state::{node_datadir, AppState, NodeAppSettings, NodePhase};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Before anything reads the environment: how WebKitGTK renders under WSL
    // (webkit_env). The process has one thread here.
    #[cfg(target_os = "linux")]
    let rendering = webkit_env::apply();

    // On Linux a second launch reloads the running app's window and exits
    // (second_launch): the way out of a frozen window on WSLg, which has no
    // tray. Anything short of a clear "ok" from a running app starts normally.
    let claim = second_launch::claim(&node_datadir());
    if matches!(claim, second_launch::Claim::Second) {
        println!("[node-app] easyNode is already running; it reloaded its window");
        std::process::exit(0);
    }

    tauri::Builder::default()
        // Every update the plugin offers must be signed under this app's
        // name at the version the feed announces (update_binding). Both
        // update paths, the webview's and the six-hourly timer's, go through
        // this comparator.
        .plugin(
            tauri_plugin_updater::Builder::new()
                .default_version_comparator(update_binding::comparator)
                .build(),
        )
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_autostart::init(
            tauri_plugin_autostart::MacosLauncher::LaunchAgent,
            None,
        ))
        .manage(AppState::new())
        .manage(window_watchdog::WindowWatch::new())
        .invoke_handler(tauri::generate_handler![
            commands::get_node_status,
            commands::begin_setup,
            commands::start_node,
            commands::stop_node,
            commands::open_data_folder,
            tools::tools_console_run,
            tools::tools_console_confirm,
            tools::tools_engine_notices,
            tools::tools_diagnostics,
            tools::tools_fetch_stuck_blocks,
            tools::tools_restart_check,
            tools::tools_restart_node,
            tools::tools_fast_forward_check,
            tools::tools_fast_forward_run,
            tools::tools_fast_forward_status,
            commands::set_keep_awake,
            commands::set_gpu_recovery_restarts_wsl,
            commands::set_node_profile,
            commands::set_follow_signatures,
            commands::set_attestation_serve,
            commands::set_signer,
            commands::set_signer_publish,
            commands::set_stats_share,
            commands::set_swarm,
            commands::swarm_status,
            commands::set_swapnet,
            commands::swapnet_status,
            commands::set_node_nickname,
            commands::set_service_report,
            commands::mark_welcome_shown,
            commands::reclaim_disk_now,
            commands::node_footprint,
            commands::remove_node_data_now,
            commands::open_global_stats,
            commands::open_btx_community,
            commands::close_choice,
            commands::set_on_close,
            commands::esplora_preflight,
            commands::set_esplora,
            commands::set_esplora_listen,
            commands::set_witness,
            commands::set_witness_listen,
            commands::set_snapshot_serve,
            commands::record_update_check,
            commands::remember_failed_update,
            commands::forget_failed_update,
            commands::peek_update_refusal,
            ask::ask_chain_progress,
            ask::ask_supply,
            ask::ask_next_halving,
            ask::ask_fees,
            ask::ask_mining,
            ask::ask_block,
            ask::ask_transaction,
            ask::ask_tx_index_status,
            ask::set_explorer_mode,
            wallet::set_wallet_enabled,
            wallet::wallet_status,
            wallet::wallet_import,
            wallet::wallet_create,
            wallet::wallet_forget,
            wallet::wallet_receive_address,
            wallet::wallet_send,
            wallet::wallet_open_explorer,
            window_watchdog::window_heartbeat,
        ])
        .setup(move |app| {
            tray::build_tray(app.handle())?;

            #[cfg(target_os = "linux")]
            commands::setup_log(&node_datadir(), &rendering);

            // The window proves it is alive and is brought back when it stops
            // (window_watchdog); second launches reload it (second_launch).
            // Neither touches the node.
            window_watchdog::spawn(app.handle().clone());
            let handle = app.handle().clone();
            let quitting = app.handle().clone();
            second_launch::serve(
                claim,
                move || {
                    quitting
                        .state::<AppState>()
                        .quitting
                        .load(std::sync::atomic::Ordering::SeqCst)
                },
                move || {
                    window_watchdog::reload_now(&handle, "the app was launched again");
                },
            );

            // The high-water mark update_binding refuses to go below.
            update_binding::remember_running_version(&node_datadir(), &app.package_info().version);

            // The six-hourly self-update check, on a tokio timer rather than
            // the webview's setInterval, which the hypothesis in update_timer
            // says WebKitGTK throttles for a hidden window. The front end
            // still checks at launch and on the button; this is the recheck.
            update_timer::spawn(app.handle().clone());

            // E2E/QA seam: EASYBTX_NODE_E2E_AUTOSETUP=1 runs the full setup
            // pipeline at launch without a wizard click. HARD-GATED on
            // EASYBTX_NODE_DATADIR also being set: an autosetup against the
            // real shared ~/.easybtx (e.g. a QA shell that exported the var
            // persistently) must be impossible — unattended downloads +
            // provisioning belong to throwaway datadirs only.
            if std::env::var("EASYBTX_NODE_E2E_AUTOSETUP").as_deref() == Ok("1")
                && std::env::var("EASYBTX_NODE_DATADIR").map(|v| !v.trim().is_empty()) == Ok(true)
                && !NodeAppSettings::load(&node_datadir()).setup_complete
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let state = handle.state::<AppState>();
                    if let Err(message) = commands::guarded_setup(&handle, &state, None).await {
                        eprintln!("[e2e] setup pipeline failed: {message}");
                    }
                });
            }

            // A returning install contributes too, once, before the node
            // starts so the services are on for this run rather than the next.
            //
            // 0.6.24 gave the three cheap services to new installs only. The
            // census on 2026-09-16 then showed what that leaves behind: 59
            // nodes seen, 21 serving attestations. This turns them on for
            // everyone who was never asked, leaves a deliberate `false` alone,
            // and arms the panel so nobody finds out by accident. See
            // `NodeAppSettings::migrate_contributions`.
            if NodeAppSettings::migrate_contributions(&node_datadir()) {
                eprintln!(
                    "[node-app] enabled the services this install was never asked about; \
                     the welcome panel will say which"
                );
            }
            // And the signer role, for the same population and the same
            // reason, with one more fact in hand: whether this host can sign
            // at all. The rule is the host's lasting role
            // (`host_follows_signatures`, the launch's own rule without a
            // validating node's one-time mirror launch, which says nothing
            // about whether the host can sign), asked of the engine tag this
            // build ships, since the binary's real path is not known until
            // the start path resolves it and the rule reads only the tag. On
            // 2026-09-16 every mirror on the network was following one key on
            // one home computer; this is what asks every node with a capable
            // card to do the same job. See `NodeAppSettings::migrate_signer`.
            let applies_here = !btx_core::node::host_follows_signatures(
                &commands::nominal_btxd_path(),
                &node_datadir(),
                btx_core::backend::node_host_backend(),
            );
            if NodeAppSettings::migrate_signer(&node_datadir(), applies_here) {
                eprintln!(
                    "[node-app] this install will sign confirmations for mirrors from now on; \
                     the welcome panel will say so"
                );
            }
            // The owner's rule of 2026-10-12: every feature on, a machine that
            // cannot run one simply does not, anyone can switch one off. The
            // four that were never on by default (wallet panel, Explorer mode,
            // Esplora, snapshot serving) are turned on once, before the node
            // starts, so they apply to this run. See
            // `NodeAppSettings::migrate_features_on`.
            if NodeAppSettings::migrate_features_on(&node_datadir()) {
                eprintln!(
                    "[node-app] turned on the wallet panel, Explorer mode, Esplora and snapshot \
                     serving; each runs only where it can, and the welcome panel says so"
                );
            }

            // Returning user: the app's promise is "open it and your node
            // runs" — auto-start without a click. First run shows the wizard
            // (phase stays Welcome until the user begins setup).
            let datadir = node_datadir();
            if NodeAppSettings::load(&datadir).setup_complete {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let state = handle.state::<AppState>();
                    if let Err(message) = commands::start_node_inner(&handle, &state).await {
                        let p = NodePhase::Error {
                            message: message.clone(),
                        };
                        *state.phase.lock().await = p.clone();
                        tray::reflect_phase(&handle, &p);
                    }
                });
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // A click on the window: it must paint within seconds
            // (window_watchdog's focus probe).
            if let WindowEvent::Focused(true) = event {
                window_watchdog::on_focus(window.app_handle());
            }
            // Red X: behavior is the user's choice, remembered in settings.
            //   "tray"  → hide; the node keeps supporting the network (old default)
            //   "quit"  → graceful stop + exit
            //   "ask"   → prevent close and let the webview show the close dialog
            // An unknown/hand-edited value falls back to "ask" so nothing wedges.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let app = window.app_handle();
                match NodeAppSettings::load(&node_datadir()).on_close.as_str() {
                    "tray" => {
                        let _ = window.hide();
                    }
                    "quit" => commands::spawn_graceful_quit(app),
                    _ => {
                        let _ = window.show();
                        let _ = window.set_focus();
                        let _ = app.emit("close-requested", ());
                    }
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building easyBTX Node")
        .run(|app, event| {
            match event {
                // Quit (tray menu or Cmd+Q). The graceful node stop must run OFF
                // the main thread or the UI freezes for up to the ~90s shielded
                // flush — the exact hang that drove users to force-quit. So on
                // the first request we hold the exit, run the async quit flow
                // (which shows "stopping…" then exits), and let the *second*
                // ExitRequested — the one our flow triggers — proceed.
                RunEvent::ExitRequested { api, code, .. } => {
                    // AN UPDATER RELAUNCH IS NOT A QUIT. `relaunch()` reaches
                    // the runtime as ExitRequested with tauri's
                    // RESTART_EXIT_CODE (i32::MAX, tauri/src/app.rs), and
                    // `prevent_exit()` is a documented no-op for that code
                    // (`if self.code != Some(RESTART_EXIT_CODE)`), so the exit
                    // cannot be held anyway. This arm discarded `code` and ran
                    // the graceful quit regardless, which meant every automatic
                    // update raced a `btx-cli stop` against the process
                    // restart: the node the new instance is supposed to adopt
                    // was being shut down underneath it, the frontend swapped
                    // its "restarting…" banner for the full-screen "Stopping
                    // safely…" overlay, and a tray-hidden window was popped
                    // open to show it.
                    //
                    // main.ts says what is supposed to happen: "The relaunch
                    // does NOT interrupt the node: the new instance attaches to
                    // the running btxd over RPC." Leave btxd alone and let the
                    // restart proceed. The new instance finds it as
                    // `AttachedTo::OurOrphan` and adopts it, which is exactly
                    // the case the attached-mode stop path was written for.
                    if code == Some(tauri::RESTART_EXIT_CODE) {
                        // The relaunched instance must start as the first one.
                        second_launch::release();
                        return;
                    }
                    // The watchdog destroying the main window to build it
                    // again leaves no window for a moment, which the runtime
                    // reports as one exit request without a code. It is not
                    // a quit: the node must not be stopped for it. Only that
                    // one request is held off; any later quit goes through.
                    if window_watchdog::hold_off_for_rebuild(app, code) {
                        api.prevent_exit();
                        return;
                    }
                    let state = app.state::<AppState>();
                    if !state.quitting.load(std::sync::atomic::Ordering::SeqCst) {
                        api.prevent_exit();
                        // The socket is kept (answering "exiting") until the
                        // node is stopped and the app exits
                        // (`spawn_graceful_quit`), so a launch meanwhile
                        // waits instead of starting beside it.
                        commands::spawn_graceful_quit(app);
                    }
                }
                // macOS dock-icon click while the window is hidden.
                #[cfg(target_os = "macos")]
                RunEvent::Reopen { .. } => {
                    tray::show_main_window(app);
                }
                _ => {}
            }
        });
}
