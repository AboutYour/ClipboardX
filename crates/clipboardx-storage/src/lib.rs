#![forbid(unsafe_code)]

//! Encrypted persistence layer for ClipboardX:
//! - SQLite3 Multiple Ciphers (`ChaCha20-Poly1305`) for `history.db` and `vault.db`
//! - Content-addressed `XChaCha20-Poly1305` encrypted blob storage
//! - OS keyring integration with `Zeroizing` secret wrappers

pub mod compress;
pub mod crypto;
pub mod db;
pub mod ditto;
pub mod keyring;
pub mod migrations;
pub mod vault;

pub use crypto::{BlobStore, CryptoKeys, sha256_hex};
pub use db::{HistoryStore, ImportClipOptions, SearchCandidate};
pub use ditto::{
    DittoClip, DittoDatabaseExport, DittoGroup, DittoStreamItem, detect_default_ditto_db_path,
    read_ditto_database, stream_ditto_database,
};
pub use keyring::OsSecretStore;
pub use vault::VaultStore;
