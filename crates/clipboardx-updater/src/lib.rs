#![forbid(unsafe_code)]

//! ClipboardX offline-verified background updater:
//! zero-telemetry GitHub Releases manifest polling, Ed25519 + SHA-256 dual verification,
//! cross-platform update strategy detection, macOS `.app` bundle transaction state machine,
//! and atomic executable / AppImage replacement with rollback protection.

pub mod github;
mod http;
pub mod installer;
pub mod lifecycle;
pub mod macos_bundle;
pub mod manifest;

pub use clipboardx_model::SelfUpdateStrategy;
pub use github::GitHubUpdateClient;
pub use installer::{
    MAX_EXTRACTED_BINARY_BYTES, MAX_UPDATE_ARCHIVE_BYTES, StagedUpdate,
    apply_atomic_binary_replacement, can_self_update_directory, cleanup_stale_backup,
    download_and_verify_release, download_and_verify_release_with_progress, verify_staged_file,
};
pub use lifecycle::{
    UpdateApplyOutcome, UpdateRecoveryNotice, UpdateStartupGuard, apply_staged_update,
    begin_startup_session, detect_self_update_strategy, detect_self_update_strategy_for,
    handle_updater_cli_args,
};
pub use manifest::{
    DEFAULT_RELEASE_PUBLIC_KEY_HEX, ManifestAsset, RELEASE_MANIFEST_ASSET_NAME,
    SignedUpdateManifest, canonical_asset_signing_bytes, current_platform_key, is_newer_semver,
    verify_ed25519_hex,
};
