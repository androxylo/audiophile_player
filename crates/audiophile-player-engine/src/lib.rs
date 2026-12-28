// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 androxylo

//! Audiophile Player application library.
//!
//! Exposes the real engine, Ultimate Mode `W0..W4`, offline library scanner, prefetch buffer,
//! filter database commands, diagnostics, and CLI contract so integration tests and verification
//! harnesses can drive the exact production code without hardware.

pub mod cli_args;
pub mod cli_spec;
pub mod control_backend;
pub mod diag;
pub mod engine;
pub mod exit_codes;
#[cfg(any(test, feature = "verify"))]
pub mod file_wire_sink;
pub mod filters_cmd;
pub mod lifecycle;
pub mod mcp;
pub mod prefetch;
pub mod scanner;
pub mod setup;
pub mod signals;
pub mod tray;
pub mod ultimate;
pub mod update;

use std::process::ExitCode;

use cli_args::{HelpMode, RunMode, help_text, parse_args, version_text};
use exit_codes::CliError;

/// Main CLI entrypoint invoked by the thin `audiophile-player` binary (`crates/audiophile-player`).
pub fn run_cli_main() -> ExitCode {
    // Review #9 Q13: use `args_os()` so non-Unicode OS arguments never panic before `parse_args`.
    let (clean_args, update_launch) = cli_args::extract_update_launch_args(std::env::args_os());
    let raw_argv: Vec<String> = clean_args
        .iter()
        .skip(1)
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let mode = match parse_args(clean_args) {
        Ok(m) => m,
        Err(err) => {
            let cli_err = CliError::usage(err, "run `audiophile-player help` for usage");
            eprint!("{}", cli_err.format_stderr());
            return cli_err.exit_code();
        }
    };

    match mode {
        RunMode::Help(HelpMode::Summary) => {
            print!("{}", help_text());
            ExitCode::from(exit_codes::EXIT_OK)
        }
        RunMode::Help(HelpMode::Detail(topic)) => match cli_spec::render_detail_help(&topic) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(err) => {
                let cli_err = CliError::usage(err, "run `audiophile-player help`");
                eprint!("{}", cli_err.format_stderr());
                cli_err.exit_code()
            }
        },
        RunMode::Help(HelpMode::Json) => {
            println!("{}", cli_spec::render_help_json().to_pretty_string());
            ExitCode::SUCCESS
        }
        RunMode::Help(HelpMode::Markdown) => {
            print!("{}", cli_spec::render_help_markdown());
            ExitCode::SUCCESS
        }
        RunMode::Version { as_json } => {
            if as_json {
                println!("{}", diag::version_json().to_pretty_string());
            } else {
                print!("{}", version_text());
            }
            ExitCode::SUCCESS
        }
        RunMode::Doctor {
            config_path,
            fix,
            as_json,
        } => {
            if fix {
                finish_cli(setup::run_doctor_fix(config_path.as_deref(), as_json))
            } else {
                finish_cli(diag::run_doctor_cli(config_path.as_deref(), as_json))
            }
        }
        RunMode::Setup { opts, config_path } => {
            finish_cli(setup::run_setup_cli(opts, config_path.as_deref()))
        }
        RunMode::FirewallHelper {
            exe,
            rule_name,
            remove_only,
            handoff,
        } => {
            if update::detect_install_kind() == update::InstallKind::Msix {
                eprintln!(
                    "error: firewall elevation helper is disabled in Microsoft Store (MSIX) builds"
                );
                return ExitCode::FAILURE;
            }
            let code = setup::run_firewall_helper(&exe, &rule_name, remove_only, &handoff);
            ExitCode::from(code.clamp(0, 255) as u8)
        }
        RunMode::Uninstall(opts) => finish_cli(setup::run_uninstall_cli(opts)),
        RunMode::Licenses { as_json } => finish_cli(setup::run_licenses_cli(as_json)),
        RunMode::Devices {
            output_transport,
            as_json,
            names_only,
        } => finish_cli(diag::run_devices_cli(output_transport, as_json, names_only)),
        RunMode::Config(cmd) => finish_cli(diag::run_config_cli(cmd)),
        RunMode::Status { as_json } => finish_cli(lifecycle::run_status_cli(as_json)),
        RunMode::Open { as_json } => finish_cli(lifecycle::run_open_cli(as_json)),
        RunMode::Stop {
            after_track,
            as_json,
        } => finish_cli(lifecycle::run_stop_cli(after_track, as_json)),
        RunMode::Restart {
            flags,
            after_track,
            as_json,
        } => finish_cli(lifecycle::run_restart_cli(flags, after_track, as_json)),
        RunMode::Update { install, as_json } => {
            finish_cli(update::run_update_cli(install, as_json))
        }
        RunMode::ApplyUpdateHelper {
            setup_exe,
            log_path,
            handoff_path,
            old_exe,
            old_version,
            tray,
        } => {
            if update::detect_install_kind() == update::InstallKind::Msix {
                eprintln!(
                    "error: self-update helpers are disabled in Microsoft Store (MSIX) builds"
                );
                return ExitCode::FAILURE;
            }
            let code = update::apply::run_setup_helper(
                &setup_exe,
                &log_path,
                &handoff_path,
                &old_exe,
                &old_version,
                tray,
            );
            ExitCode::from(code.clamp(0, 255) as u8)
        }
        RunMode::VerifyPortableUpdate {
            old_exe,
            target_exe,
            expected_version,
            old_version,
            old_pid,
            handoff_path,
            tray,
        } => {
            if update::detect_install_kind() == update::InstallKind::Msix {
                eprintln!(
                    "error: self-update helpers are disabled in Microsoft Store (MSIX) builds"
                );
                return ExitCode::FAILURE;
            }
            let code = update::apply::run_portable_watchdog(
                &old_exe,
                &target_exe,
                &expected_version,
                &old_version,
                old_pid,
                &handoff_path,
                tray,
            );
            ExitCode::from(code.clamp(0, 255) as u8)
        }
        RunMode::Filters(cmd) => finish_cli(filters_cmd::run_filters_cli(cmd)),
        RunMode::Mcp => finish_cli(mcp::run_mcp_stdio()),
        RunMode::TrayAutostart { enable } => finish_cli(tray::run_tray_autostart_cli(enable)),
        other => {
            let is_tray_launch = matches!(&other, RunMode::PlayRandom { tray: true, .. })
                || (matches!(&other, RunMode::PlayRandom { .. })
                    && tray::should_auto_enable_tray_now(raw_argv.len()));
            let controller = if is_tray_launch {
                signals::install_signal_handlers().unwrap_or_else(|_| signals::global_controller())
            } else {
                match signals::install_signal_handlers() {
                    Ok(ctrl) => ctrl,
                    Err(err) => {
                        let cli_err = CliError::general(format!("startup error: {err}"));
                        eprint!("{}", cli_err.format_stderr());
                        return cli_err.exit_code();
                    }
                }
            };

            let result: Result<(), CliError> = match other {
                RunMode::Idle => {
                    engine::run_idle(controller);
                    Ok(())
                }
                RunMode::PlayRandom {
                    config_path,
                    music_dir,
                    device_filter,
                    output_transport,
                    max_rate_hz,
                    optimization,
                    optimization_explicit,
                    http_port,
                    upsampler_policy,
                    quantizer_override,
                    rew_override,
                    upnp_override,
                    capture_disabled,
                    trace_wavert,
                    ultimate_override,
                    tray: _,
                } => {
                    #[cfg(not(windows))]
                    {
                        let _ = (
                            config_path,
                            music_dir,
                            device_filter,
                            output_transport,
                            max_rate_hz,
                            optimization,
                            optimization_explicit,
                            http_port,
                            upsampler_policy,
                            quantizer_override,
                            rew_override,
                            upnp_override,
                            capture_disabled,
                            trace_wavert,
                            ultimate_override,
                        );
                        Err(CliError::usage(
                            "audiophile-player playback requires Windows 10 (22H2) or Windows 11 x64",
                            "offline commands (`scan`, `filters`, `doctor`, `help`, `licenses`, `mcp`) work on all platforms",
                        ))
                    }
                    #[cfg(windows)]
                    {
                        let startup_argv = tray::effective_startup_argv(&raw_argv, is_tray_launch);
                        if is_tray_launch {
                            let upd_launch = update_launch.clone();
                            tray::run_tray_host(controller, move |ready_tx, _notifier| {
                                engine::run_random_music_player_for_tray(
                                    config_path,
                                    music_dir,
                                    device_filter,
                                    output_transport,
                                    max_rate_hz,
                                    optimization,
                                    optimization_explicit,
                                    http_port,
                                    upsampler_policy,
                                    quantizer_override,
                                    rew_override,
                                    upnp_override,
                                    capture_disabled,
                                    trace_wavert,
                                    ultimate_override,
                                    startup_argv,
                                    controller,
                                    ready_tx,
                                    upd_launch,
                                )
                            })
                        } else {
                            engine::run_random_music_player_with_update(
                                config_path,
                                music_dir,
                                device_filter,
                                output_transport,
                                max_rate_hz,
                                optimization,
                                optimization_explicit,
                                http_port,
                                upsampler_policy,
                                quantizer_override,
                                rew_override,
                                upnp_override,
                                capture_disabled,
                                trace_wavert,
                                ultimate_override,
                                startup_argv,
                                controller,
                                update_launch,
                            )
                        }
                    }
                }
                RunMode::Scan {
                    folder,
                    report,
                    post_chain,
                    force,
                    jobs,
                    trackdb_dir,
                    filterdb_dir,
                    choices_file,
                    config_path,
                    rew_override,
                    upsampler_policy,
                } => scanner::run_scan_cli(
                    scanner::ScanOptions {
                        folder,
                        report,
                        post_chain,
                        force,
                        jobs,
                        trackdb_dir,
                        filterdb_dir,
                        choices_file,
                        config_path,
                        rew_override,
                        upsampler_policy,
                    },
                    controller,
                ),
                _ => unreachable!(),
            };

            controller.mark_cleanup_complete();
            finish_cli(result)
        }
    }
}

fn finish_cli(res: Result<(), CliError>) -> ExitCode {
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprint!("{}", err.format_stderr());
            err.exit_code()
        }
    }
}
