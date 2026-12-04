#![forbid(unsafe_code)]
#![cfg_attr(all(not(test), target_os = "windows"), windows_subsystem = "windows")]

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod history;
mod icons;
mod settings;
mod shell;
mod state;
mod theme;
mod vault;

use std::io::{Read, Write};
use std::process::ExitCode;

use clipboardx_core::AppPaths;
use clipboardx_ocr::native_provider;
use clipboardx_updater::{UpdateRecoveryNotice, begin_startup_session, handle_updater_cli_args};
use gpui_kit::QuitMode;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::shell::ShellController;
use crate::state::AppRuntime;

rust_i18n::i18n!("../../locales", fallback = "zh-CN");

fn init_logging() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    let paths = AppPaths::resolve_default().ok()?;
    let _ = std::fs::create_dir_all(&paths.logs_dir);
    let appender = tracing_appender::rolling::daily(&paths.logs_dir, "clipboardx.log");
    let (non_blocking, guard) = tracing_appender::non_blocking(appender);
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));

    let _ = tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(non_blocking))
        .try_init();

    Some(guard)
}

fn run_native_ocr_worker_and_exit() -> ! {
    let mut png_bytes = Vec::new();
    let exit_code = match std::io::stdin().read_to_end(&mut png_bytes) {
        Ok(_) => match native_provider().recognize_png(&png_bytes, None) {
            Ok(output) => {
                let _ = std::io::stdout().write_all(output.full_text.as_bytes());
                let _ = std::io::stdout().flush();
                0
            }
            Err(err) => {
                let _ = writeln!(std::io::stderr(), "{err}");
                1
            }
        },
        Err(err) => {
            let _ = writeln!(std::io::stderr(), "read stdin failed: {err}");
            1
        }
    };
    std::process::exit(exit_code);
}

fn present_update_recovery_notice(notice: &UpdateRecoveryNotice) {
    let title = rust_i18n::t!("settings.about.recovery_title");
    let message = rust_i18n::t!(
        "settings.about.recovery_message",
        error = notice.error_message,
        path = notice.retained_previous_path.display()
    );
    let reveal = rust_i18n::t!("settings.about.recovery_reveal");
    match clipboardx_platform::show_native_confirm_dialog(&title, &message, &reveal) {
        Ok(true) => {
            if let Err(err) = notice.reveal_retained_backup() {
                tracing::warn!(error = %err, "could not reveal previous ClipboardX application");
            }
        }
        Ok(false) => {}
        Err(err) => {
            tracing::warn!(error = %err, "could not display ClipboardX update recovery dialog");
        }
    }
}

fn should_preinit_logging_for_cli(args: &[String]) -> bool {
    args.iter()
        .skip(1)
        .any(|arg| arg != "--minimized" && arg != "--silent" && arg != "--toggle")
}

fn wakeup_signal_payload(toggle_requested: bool) -> &'static [u8] {
    if toggle_requested { b"toggle" } else { b"wake" }
}

fn main() -> ExitCode {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--native-ocr-worker")) {
        run_native_ocr_worker_and_exit();
    }

    let cli_args: Vec<String> = std::env::args().collect();
    let _helper_log_guard = if should_preinit_logging_for_cli(&cli_args) {
        init_logging()
    } else {
        None
    };
    if let Some(exit_code) = handle_updater_cli_args(&cli_args) {
        return exit_code;
    }

    let toggle_requested = cli_args.iter().skip(1).any(|arg| arg == "--toggle");
    let start_minimized = !toggle_requested
        && cli_args
            .iter()
            .skip(1)
            .any(|arg| arg == "--minimized" || arg == "--silent");

    let Some(_instance_guard) = clipboardx_platform::try_acquire_single_instance() else {
        if let Ok(paths) = AppPaths::resolve_default() {
            let _ = std::fs::create_dir_all(&paths.data_dir);
            let _ = std::fs::write(
                paths.data_dir.join("wakeup.signal"),
                wakeup_signal_payload(toggle_requested),
            );
        }
        return ExitCode::SUCCESS;
    };

    let _log_guard = _helper_log_guard.or_else(init_logging);

    let data_dir = match AppPaths::resolve_default() {
        Ok(paths) => paths.data_dir,
        Err(err) => {
            tracing::error!(error = %err, "failed to resolve ClipboardX data directory");
            eprintln!("ClipboardX failed to resolve data directory: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut startup_guard = begin_startup_session(&data_dir);
    if startup_guard.should_abort_startup() {
        tracing::error!("invalid ClipboardX update startup request");
        return ExitCode::FAILURE;
    }

    let runtime = match AppRuntime::bootstrap(|| {
        startup_guard
            .mark_opening_data()
            .map_err(clipboardx_model::ClipboardXError::from)
    }) {
        Ok(rt) => rt,
        Err(err) => {
            startup_guard.mark_startup_failed(&err.to_string());
            tracing::error!(error = %err, "ClipboardX runtime bootstrap failed");
            eprintln!("ClipboardX failed to initialize: {err}");
            return ExitCode::FAILURE;
        }
    };

    let recovery_notice = startup_guard.take_recovery_notice();

    tracing::info!(
        start_minimized,
        toggle_requested,
        "ClipboardX runtime initialized; starting GPUI event loop"
    );

    gpui_kit::application()
        .with_assets(crate::icons::AppAssets)
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            gpui_kit::init(cx);
            crate::theme::register_embedded_fonts(cx);
            runtime.init_desktop_integrations();
            if crate::shell::policy::should_remember_window_on_launch() {
                clipboardx_platform::remember_own_window_hwnd();
            }
            ShellController::start(runtime, start_minimized, cx);
            startup_guard.confirm_startup_ready();
            if let Some(notice) = recovery_notice {
                std::thread::spawn(move || present_update_recovery_notice(&notice));
            }
        });

    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    fn extract_yaml_leaf_keys(yaml: &str) -> BTreeSet<String> {
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut keys = BTreeSet::new();
        for raw_line in yaml.lines() {
            let trimmed_end = raw_line.trim_end();
            let trimmed = trimmed_end.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = trimmed_end.len() - trimmed.len();
            let Some((key_part, val_part)) = trimmed.split_once(':') else {
                continue;
            };
            let key = key_part.trim().to_owned();
            while stack.last().is_some_and(|(d, _)| *d >= indent) {
                stack.pop();
            }
            let val = val_part.trim();
            if val.is_empty() {
                stack.push((indent, key));
            } else {
                let mut full = Vec::with_capacity(stack.len() + 1);
                for (_, seg) in &stack {
                    full.push(seg.as_str());
                }
                full.push(key.as_str());
                keys.insert(full.join("."));
                assert!(
                    val != "\"\"" && val != "''",
                    "locale value must not be empty for key {}",
                    full.join(".")
                );
            }
        }
        keys
    }

    #[test]
    fn i18n_loads_both_locales_and_translates_keys() {
        let locales = rust_i18n::available_locales!();
        assert!(locales.iter().any(|l| l == "zh-CN"));
        assert!(locales.iter().any(|l| l == "en-US"));

        rust_i18n::set_locale("zh-CN");
        assert_ne!(rust_i18n::t!("search.placeholder"), "search.placeholder");
        assert_eq!(rust_i18n::t!("filter.all"), "全部");

        rust_i18n::set_locale("en-US");
        assert_eq!(rust_i18n::t!("filter.all"), "All");
        rust_i18n::set_locale("zh-CN");
    }

    #[test]
    fn zh_and_en_locale_yaml_keys_match_one_to_one() {
        let zh = include_str!("../../../locales/zh-CN.yml");
        let en = include_str!("../../../locales/en-US.yml");
        let zh_keys = extract_yaml_leaf_keys(zh);
        let en_keys = extract_yaml_leaf_keys(en);
        assert!(!zh_keys.is_empty());
        let missing_in_en: Vec<_> = zh_keys.difference(&en_keys).collect();
        let missing_in_zh: Vec<_> = en_keys.difference(&zh_keys).collect();
        assert!(
            missing_in_en.is_empty() && missing_in_zh.is_empty(),
            "locale key mismatch: missing_in_en={missing_in_en:?}, missing_in_zh={missing_in_zh:?}"
        );
    }

    #[test]
    fn cli_wakeup_payload_and_helper_logging_heuristics_work() {
        assert_eq!(super::wakeup_signal_payload(false), b"wake");
        assert_eq!(super::wakeup_signal_payload(true), b"toggle");

        assert!(!super::should_preinit_logging_for_cli(&[
            "ClipboardX".to_owned(),
            "--toggle".to_owned(),
        ]));
        assert!(!super::should_preinit_logging_for_cli(&[
            "ClipboardX".to_owned(),
            "--minimized".to_owned(),
        ]));
        assert!(super::should_preinit_logging_for_cli(&[
            "ClipboardX".to_owned(),
            "--install-macos-update".to_owned(),
        ]));
    }
}
