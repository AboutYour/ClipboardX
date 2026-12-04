#![forbid(unsafe_code)]

//! Pure business domain engine for ClipboardX:
//! - Standard OS data/config directory resolution (zero extra dependencies)
//! - TOML configuration management
//! - Smart subtype detection & pinyin indexing
//! - Clipboard ingestion, deduplication, and payload reconstruction

pub mod archive;
pub mod coalescer;
pub mod config;
pub mod ditto;
pub mod inspector;
pub mod paths;
pub mod pinyin_index;
pub mod search;
pub mod semantic;
pub mod service;
pub mod vault_service;

pub use archive::{CbxArchive, CbxExportStats, CbxImportStats, sanitize_config_for_archive};
pub use clipboardx_storage::detect_default_ditto_db_path;
pub use coalescer::{ClipboardCoalescer, CoalesceDecision};
pub use config::ConfigStore;
pub use ditto::{DittoImportStats, import_ditto_database};
pub use paths::AppPaths;
pub use search::SearchContext;
pub use service::{
    ClipboardService, is_high_confidence_secret_text, matches_any_ignore_regex,
    sanitize_preview_text,
};
pub use vault_service::VaultService;
