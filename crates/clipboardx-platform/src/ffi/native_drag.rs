//! Cross-platform native OS drag-out bridge:
//! - Windows: OLE `DoDragDrop` (`CF_UNICODETEXT`, `CF_TEXT`, `UniformResourceLocatorW`, `CF_HDROP`, `Preferred DropEffect`, dynamic `SetData`)
//! - macOS: AppKit `NSDraggingSession` (`public.utf8-plain-text`, `public.url`, `public.file-url`)
//! - Linux X11: `XDND v5` source protocol (`UTF8_STRING`, `text/plain;charset=utf-8`, `text/plain`, `text/uri-list`) with graceful Wayland fallback
//!
//! Pure data encoding (`encode_unicode_text`, `encode_drop_files`, `encode_uri_list`, `is_http_url`)
//! and temporary PNG drag export cleanup utilities are safe cross-platform Rust. All OS FFI `unsafe`
//! code is strictly isolated inside per-OS submodules with explicit `// SAFETY:` invariants.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

static NATIVE_DRAG_ACTIVE: AtomicBool = AtomicBool::new(false);
static NATIVE_DRAG_STARTED_MS: AtomicU64 = AtomicU64::new(0);
const NATIVE_DRAG_STALE_TIMEOUT_MS: u64 = 30_000;

fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn mark_native_drag_started() {
    NATIVE_DRAG_STARTED_MS.store(now_epoch_ms(), Ordering::Release);
    NATIVE_DRAG_ACTIVE.store(true, Ordering::Release);
}

fn mark_native_drag_finished() {
    NATIVE_DRAG_ACTIVE.store(false, Ordering::Release);
    NATIVE_DRAG_STARTED_MS.store(0, Ordering::Release);
}

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
struct ActiveNativeDragGuard;

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
impl ActiveNativeDragGuard {
    fn enter() -> Self {
        mark_native_drag_started();
        Self
    }
}

#[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
impl Drop for ActiveNativeDragGuard {
    fn drop(&mut self) {
        mark_native_drag_finished();
    }
}

/// Returns `true` while an OS-native drag-out session is in progress (including macOS async
/// `NSDraggingSession` lifecycles that outlive `start_native_drag`'s return).
pub fn is_native_drag_active() -> bool {
    if !NATIVE_DRAG_ACTIVE.load(Ordering::Acquire) {
        return false;
    }
    let started = NATIVE_DRAG_STARTED_MS.load(Ordering::Acquire);
    let now = now_epoch_ms();
    if started > 0 && now.saturating_sub(started) > NATIVE_DRAG_STALE_TIMEOUT_MS {
        mark_native_drag_finished();
        return false;
    }
    true
}

/// Payload transferred from ClipboardX to an external desktop application via native drag-and-drop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeDragData {
    /// Plain UTF-8 text exposed as `CF_UNICODETEXT` (UTF-16LE NUL-terminated).
    Text(String),
    /// Local file paths exposed as `CF_HDROP` (`DROPFILES` header + double-NUL UTF-16LE list).
    Files(Vec<PathBuf>),
}

/// Terminal outcome of a native OS drag-and-drop operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NativeDragOutcome {
    /// Target application accepted the dropped payload.
    Dropped,
    /// User cancelled the drag (e.g. pressed `Esc` or released over a non-drop surface).
    Cancelled,
    /// Native drag-out is unsupported or unavailable in the current OS / thread apartment state.
    Unsupported,
}

/// Byte size of the Win32 `DROPFILES` header (`pFiles: u32`, `pt: POINT`, `fNC: BOOL`, `fWide: BOOL`).
pub const DROPFILES_HEADER_BYTES: usize = 20;

/// Encodes UTF-8 text into a NUL-terminated UTF-16LE byte buffer suitable for `CF_UNICODETEXT`,
/// stripping embedded NUL code units so Win32/Chromium targets never truncate mid-string.
pub fn encode_unicode_text(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len().saturating_mul(2).saturating_add(2));
    for unit in text.encode_utf16().filter(|&u| u != 0) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes
}

/// Encodes local file paths into a Win32 `CF_HDROP` payload (`DROPFILES` header with `fWide = 1`
/// followed by NUL-separated UTF-16LE paths and a terminating extra NUL code unit).
pub fn encode_drop_files(paths: &[PathBuf]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(DROPFILES_HEADER_BYTES + paths.len() * 64 + 4);
    // DROPFILES { pFiles: 20, pt: { x: 0, y: 0 }, fNC: 0, fWide: 1 }
    bytes.extend_from_slice(&(DROPFILES_HEADER_BYTES as u32).to_le_bytes());
    bytes.extend_from_slice(&0i32.to_le_bytes());
    bytes.extend_from_slice(&0i32.to_le_bytes());
    bytes.extend_from_slice(&0i32.to_le_bytes());
    bytes.extend_from_slice(&1i32.to_le_bytes());

    let mut wrote_any = false;
    for path in paths {
        let raw = path.as_os_str().to_string_lossy();
        if raw.is_empty() {
            continue;
        }
        for unit in raw.encode_utf16().filter(|&u| u != 0) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        bytes.extend_from_slice(&0u16.to_le_bytes());
        wrote_any = true;
    }

    if !wrote_any {
        bytes.extend_from_slice(&0u16.to_le_bytes());
    }
    bytes.extend_from_slice(&0u16.to_le_bytes());
    bytes
}

/// Returns the default temporary directory used when exporting image entries as PNG files for
/// native `CF_HDROP` drag-out to external applications.
pub fn temp_drag_dir() -> PathBuf {
    std::env::temp_dir().join("clipboardx-drag")
}

/// Sanitizes a file stem for temporary drag PNG exports, removing path separators and unsafe chars.
fn sanitize_drag_stem(raw_stem: &str) -> String {
    let cleaned: String = raw_stem
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(48)
        .collect();
    if cleaned.is_empty() {
        "clipboardx-image".to_owned()
    } else {
        cleaned
    }
}

/// Writes PNG bytes into a uniquely named file under `dir` so images can be dragged out as files.
pub fn write_temp_drag_png_in(
    dir: &Path,
    png_bytes: &[u8],
    file_stem: &str,
) -> std::io::Result<PathBuf> {
    static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);

    std::fs::create_dir_all(dir)?;
    let stem = sanitize_drag_stem(file_stem);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let path = dir.join(format!("{stem}-{pid}-{ts_ms}-{seq}.png"));
    std::fs::write(&path, png_bytes)?;
    Ok(path)
}

/// Writes PNG bytes into the default ClipboardX drag temp directory for native file drag-out.
pub fn write_temp_drag_png(png_bytes: &[u8], file_stem: &str) -> std::io::Result<PathBuf> {
    write_temp_drag_png_in(&temp_drag_dir(), png_bytes, file_stem)
}

/// Removes stale `.png` drag-out temporary files inside `dir` whose modification age is at least
/// `max_age`. Safely ignores missing directories, subdirectories, non-PNG files, and locked files.
pub fn cleanup_temp_drag_dir_older_than(dir: &Path, max_age: Duration) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let now = SystemTime::now();
    let mut removed = 0usize;

    for entry in entries.flatten() {
        let path = entry.path();
        let is_png = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("png"));
        if !is_png || !path.is_file() {
            continue;
        }
        let age = entry
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|mtime| now.duration_since(mtime).ok())
            .unwrap_or(Duration::ZERO);
        if age >= max_age && std::fs::remove_file(&path).is_ok() {
            removed = removed.saturating_add(1);
        }
    }

    removed
}

/// Removes stale temporary drag-out PNG files from [`temp_drag_dir`] older than `max_age`.
pub fn cleanup_stale_temp_drag_pngs(max_age: Duration) -> usize {
    cleanup_temp_drag_dir_older_than(&temp_drag_dir(), max_age)
}

/// Returns `true` when `text` (trimmed) is a single-line `http://` or `https://` URL without whitespace.
pub fn is_http_url(text: &str) -> bool {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    {
        !rest.is_empty() && !rest.starts_with('/')
    } else {
        false
    }
}

/// Percent-encodes a single local path into an RFC 8089 `file://` URI suitable for `text/uri-list`.
fn encode_file_uri(path: &Path) -> Option<String> {
    let raw = path.as_os_str().to_string_lossy();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    let mut uri = String::with_capacity(normalized.len() + 16);
    if normalized.starts_with('/') {
        uri.push_str("file://");
    } else {
        uri.push_str("file:///");
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in normalized.as_bytes() {
        let keep =
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            uri.push(char::from(b));
        } else {
            uri.push('%');
            uri.push(char::from(HEX[(b >> 4) as usize]));
            uri.push(char::from(HEX[(b & 0x0F) as usize]));
        }
    }
    Some(uri)
}

/// Encodes local file paths into an RFC 2483 `text/uri-list` payload (`\r\n`-terminated `file://` URIs)
/// used by Linux X11 XDND (`text/uri-list`) and cross-platform file drop targets.
pub fn encode_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut out = String::new();
    for path in paths {
        if let Some(uri) = encode_file_uri(path) {
            out.push_str(&uri);
            out.push_str("\r\n");
        }
    }
    out.into_bytes()
}

/// Initiates an OS-native drag-and-drop operation carrying `data` to external applications.
pub fn start_native_drag(data: &NativeDragData) -> NativeDragOutcome {
    #[cfg(target_os = "windows")]
    {
        windows_ole::start_ole_drag(data)
    }
    #[cfg(target_os = "macos")]
    {
        macos_cocoa::start_cocoa_drag(data)
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux_xdnd::start_xdnd_drag(data)
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = data;
        NativeDragOutcome::Unsupported
    }
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod windows_ole {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU32, Ordering, fence};

    use windows::Win32::Foundation::{GlobalFree, HGLOBAL};
    use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
    use windows::Win32::System::Memory::{
        GMEM_MOVEABLE, GMEM_ZEROINIT, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, ReleaseCapture, VK_LBUTTON,
    };
    use windows::core::PCWSTR;

    use super::{
        ActiveNativeDragGuard, NativeDragData, NativeDragOutcome, encode_drop_files,
        encode_unicode_text, is_http_url,
    };

    type Hresult = i32;

    const S_OK: Hresult = 0;
    const S_FALSE: Hresult = 1;
    const E_NOTIMPL: Hresult = 0x8000_4001u32 as i32;
    const E_NOINTERFACE: Hresult = 0x8000_4002u32 as i32;
    const E_POINTER: Hresult = 0x8000_4003u32 as i32;
    const E_INVALIDARG: Hresult = 0x8007_0057u32 as i32;
    const E_OUTOFMEMORY: Hresult = 0x8007_000Eu32 as i32;
    const STG_E_MEDIUMFULL: Hresult = 0x8003_0070u32 as i32;
    const DV_E_FORMATETC: Hresult = 0x8004_0064u32 as i32;
    const DV_E_LINDEX: Hresult = 0x8004_0068u32 as i32;
    const DV_E_TYMED: Hresult = 0x8004_0069u32 as i32;
    const DV_E_DVASPECT: Hresult = 0x8004_006Bu32 as i32;
    const OLE_E_ADVISENOTSUPPORTED: Hresult = 0x8004_0003u32 as i32;
    const DATA_S_SAMEFORMATETC: Hresult = 0x0004_0130;
    const DRAGDROP_S_DROP: Hresult = 0x0004_0100;
    const DRAGDROP_S_CANCEL: Hresult = 0x0004_0101;
    const DRAGDROP_S_USEDEFAULTCURSORS: Hresult = 0x0004_0102;

    const CP_ACP: u32 = 0;
    const CP_OEMCP: u32 = 1;
    const CF_TEXT: u16 = 1;
    const CF_OEMTEXT: u16 = 7;
    const CF_UNICODETEXT: u16 = 13;
    const CF_HDROP: u16 = 15;
    const DVASPECT_CONTENT: u32 = 1;
    const TYMED_HGLOBAL: u32 = 1;
    const DATADIR_GET: u32 = 1;
    const DROPEFFECT_COPY: u32 = 1;
    const DROPEFFECT_MOVE: u32 = 2;
    const DROPEFFECT_LINK: u32 = 4;
    const MK_LBUTTON: u32 = 0x0001;
    const MK_RBUTTON: u32 = 0x0002;

    #[repr(C)]
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    pub(super) const IID_IUNKNOWN: Guid = Guid {
        data1: 0x0000_0000,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    pub(super) const IID_IDATAOBJECT: Guid = Guid {
        data1: 0x0000_010E,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    pub(super) const IID_IDROPSOURCE: Guid = Guid {
        data1: 0x0000_0121,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };
    pub(super) const IID_IENUMFORMATETC: Guid = Guid {
        data1: 0x0000_0103,
        data2: 0x0000,
        data3: 0x0000,
        data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
    };

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct FormatEtc {
        pub(super) cf_format: u16,
        pub(super) ptd: *mut c_void,
        pub(super) dw_aspect: u32,
        pub(super) lindex: i32,
        pub(super) tymed: u32,
    }

    #[repr(C)]
    #[derive(Debug, Clone, Copy)]
    pub(super) struct StgMedium {
        pub(super) tymed: u32,
        pub(super) hglobal: *mut c_void,
        pub(super) punk_for_release: *mut c_void,
    }

    impl StgMedium {
        pub(super) const fn empty() -> Self {
            Self {
                tymed: 0,
                hglobal: null_mut(),
                punk_for_release: null_mut(),
            }
        }
    }

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn OleInitialize(pv_reserved: *mut c_void) -> Hresult;
        fn OleUninitialize();
        fn ReleaseStgMedium(pmedium: *mut StgMedium);
        fn DoDragDrop(
            p_data_obj: *mut c_void,
            p_drop_source: *mut c_void,
            dw_ok_effects: u32,
            pdw_effect: *mut u32,
        ) -> Hresult;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn WideCharToMultiByte(
            code_page: u32,
            dw_flags: u32,
            lp_wide_char_str: *const u16,
            cch_wide_char: i32,
            lp_multi_byte_str: *mut u8,
            cb_multi_byte: i32,
            lp_default_char: *const u8,
            lp_used_default_char: *mut i32,
        ) -> i32;
    }

    struct OleInitGuard {
        active: bool,
    }

    impl OleInitGuard {
        fn enter() -> Option<Self> {
            // SAFETY: `OleInitialize(NULL)` initializes or increments the OLE apartment refcount
            // on the current UI thread; `S_OK` and `S_FALSE` both require a paired `OleUninitialize`.
            let hr = unsafe { OleInitialize(null_mut()) };
            if hr == S_OK || hr == S_FALSE {
                Some(Self { active: true })
            } else {
                None
            }
        }
    }

    impl Drop for OleInitGuard {
        fn drop(&mut self) {
            if self.active {
                self.active = false;
                // SAFETY: Paired strictly with a successful `OleInitialize` call on the same thread.
                unsafe {
                    OleUninitialize();
                }
            }
        }
    }

    struct ComHandle {
        ptr: *mut c_void,
        release_fn: unsafe extern "system" fn(*mut c_void) -> u32,
    }

    impl Drop for ComHandle {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: Releases the caller's initial reference on our heap-allocated COM object.
                unsafe {
                    (self.release_fn)(self.ptr);
                }
                self.ptr = null_mut();
            }
        }
    }

    #[repr(C)]
    struct DropSourceVTable {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        query_continue_drag: unsafe extern "system" fn(*mut c_void, i32, u32) -> Hresult,
        give_feedback: unsafe extern "system" fn(*mut c_void, u32) -> Hresult,
    }

    #[repr(C)]
    pub(super) struct SimpleDropSource {
        vtable: &'static DropSourceVTable,
        ref_count: AtomicU32,
    }

    static DROP_SOURCE_VTABLE: DropSourceVTable = DropSourceVTable {
        query_interface: drop_source_query_interface,
        add_ref: drop_source_add_ref,
        release: drop_source_release,
        query_continue_drag: drop_source_query_continue_drag,
        give_feedback: drop_source_give_feedback,
    };

    impl SimpleDropSource {
        pub(super) fn new_raw() -> *mut Self {
            Box::into_raw(Box::new(Self {
                vtable: &DROP_SOURCE_VTABLE,
                ref_count: AtomicU32::new(1),
            }))
        }
    }

    unsafe extern "system" fn drop_source_query_interface(
        this: *mut c_void,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> Hresult {
        if ppv.is_null() {
            return E_POINTER;
        }
        // SAFETY: `ppv` was checked non-null; initialize out-pointer per COM contract.
        unsafe {
            *ppv = null_mut();
        }
        if this.is_null() || riid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `riid` is a valid non-null GUID pointer supplied by the COM caller.
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_IDROPSOURCE {
            // SAFETY: `this` is a valid `SimpleDropSource` COM pointer.
            unsafe {
                drop_source_add_ref(this);
                *ppv = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn drop_source_add_ref(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        // SAFETY: `this` points to a live `SimpleDropSource` allocated by `Box::into_raw`.
        let obj = unsafe { &*(this as *const SimpleDropSource) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) unsafe extern "system" fn drop_source_release(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        // SAFETY: `this` points to a live `SimpleDropSource`; reclaim only when refcount reaches 0.
        let remaining = unsafe {
            let obj = &*(this as *const SimpleDropSource);
            obj.ref_count.fetch_sub(1, Ordering::AcqRel) - 1
        };
        if remaining == 0 {
            fence(Ordering::Acquire);
            // SAFETY: Refcount is 0 so no aliases remain; reclaim the `Box` allocation cleanly.
            unsafe {
                drop(Box::from_raw(this as *mut SimpleDropSource));
            }
        }
        remaining
    }

    unsafe extern "system" fn drop_source_query_continue_drag(
        _this: *mut c_void,
        escape_pressed: i32,
        key_state: u32,
    ) -> Hresult {
        if escape_pressed != 0 || (key_state & MK_RBUTTON) != 0 {
            DRAGDROP_S_CANCEL
        } else if (key_state & MK_LBUTTON) == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    unsafe extern "system" fn drop_source_give_feedback(
        _this: *mut c_void,
        _effect: u32,
    ) -> Hresult {
        DRAGDROP_S_USEDEFAULTCURSORS
    }

    #[repr(C)]
    struct EnumFormatEtcVTable {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        next: unsafe extern "system" fn(*mut c_void, u32, *mut FormatEtc, *mut u32) -> Hresult,
        skip: unsafe extern "system" fn(*mut c_void, u32) -> Hresult,
        reset: unsafe extern "system" fn(*mut c_void) -> Hresult,
        clone: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult,
    }

    #[repr(C)]
    struct FormatEtcEnumerator {
        vtable: &'static EnumFormatEtcVTable,
        ref_count: AtomicU32,
        formats: Vec<FormatEtc>,
        index: AtomicU32,
    }

    static ENUM_FORMAT_ETC_VTABLE: EnumFormatEtcVTable = EnumFormatEtcVTable {
        query_interface: enum_fmt_query_interface,
        add_ref: enum_fmt_add_ref,
        release: enum_fmt_release,
        next: enum_fmt_next,
        skip: enum_fmt_skip,
        reset: enum_fmt_reset,
        clone: enum_fmt_clone,
    };

    impl FormatEtcEnumerator {
        fn new_raw(cf_formats: &[u16], start_index: u32) -> *mut Self {
            let formats = cf_formats
                .iter()
                .map(|&cf_format| FormatEtc {
                    cf_format,
                    ptd: null_mut(),
                    dw_aspect: DVASPECT_CONTENT,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL,
                })
                .collect();
            Box::into_raw(Box::new(Self {
                vtable: &ENUM_FORMAT_ETC_VTABLE,
                ref_count: AtomicU32::new(1),
                formats,
                index: AtomicU32::new(start_index),
            }))
        }
    }

    unsafe extern "system" fn enum_fmt_query_interface(
        this: *mut c_void,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> Hresult {
        if ppv.is_null() {
            return E_POINTER;
        }
        // SAFETY: `ppv` was checked non-null.
        unsafe {
            *ppv = null_mut();
        }
        if this.is_null() || riid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `riid` is a valid non-null GUID pointer.
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_IENUMFORMATETC {
            // SAFETY: `this` is a valid `FormatEtcEnumerator`.
            unsafe {
                enum_fmt_add_ref(this);
                *ppv = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn enum_fmt_add_ref(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        // SAFETY: `this` points to a live `FormatEtcEnumerator`.
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    unsafe extern "system" fn enum_fmt_release(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        // SAFETY: `this` points to a live `FormatEtcEnumerator`.
        let remaining = unsafe {
            let obj = &*(this as *const FormatEtcEnumerator);
            obj.ref_count.fetch_sub(1, Ordering::AcqRel) - 1
        };
        if remaining == 0 {
            fence(Ordering::Acquire);
            // SAFETY: Refcount is 0; reclaim `Box` allocation.
            unsafe {
                drop(Box::from_raw(this as *mut FormatEtcEnumerator));
            }
        }
        remaining
    }

    unsafe extern "system" fn enum_fmt_next(
        this: *mut c_void,
        celt: u32,
        rgelt: *mut FormatEtc,
        pcelt_fetched: *mut u32,
    ) -> Hresult {
        if this.is_null() || rgelt.is_null() || (celt > 1 && pcelt_fetched.is_null()) {
            return E_INVALIDARG;
        }
        // SAFETY: `this` points to a live `FormatEtcEnumerator`.
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        let total = obj.formats.len() as u32;
        let mut fetched = 0u32;
        while fetched < celt {
            let cur = obj.index.load(Ordering::Acquire);
            if cur >= total {
                break;
            }
            if obj
                .index
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                // SAFETY: `rgelt` holds at least `celt` slots and `fetched < celt`.
                unsafe {
                    *rgelt.add(fetched as usize) = obj.formats[cur as usize];
                }
                fetched += 1;
            }
        }
        if !pcelt_fetched.is_null() {
            // SAFETY: `pcelt_fetched` was checked non-null.
            unsafe {
                *pcelt_fetched = fetched;
            }
        }
        if fetched == celt { S_OK } else { S_FALSE }
    }

    unsafe extern "system" fn enum_fmt_skip(this: *mut c_void, celt: u32) -> Hresult {
        if this.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` points to a live `FormatEtcEnumerator`.
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        let total = obj.formats.len() as u32;
        let prev = obj.index.load(Ordering::Acquire);
        let next = prev.saturating_add(celt).min(total);
        obj.index.store(next, Ordering::Release);
        if prev.saturating_add(celt) <= total {
            S_OK
        } else {
            S_FALSE
        }
    }

    unsafe extern "system" fn enum_fmt_reset(this: *mut c_void) -> Hresult {
        if this.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` points to a live `FormatEtcEnumerator`.
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        obj.index.store(0, Ordering::Release);
        S_OK
    }

    unsafe extern "system" fn enum_fmt_clone(
        this: *mut c_void,
        ppenum: *mut *mut c_void,
    ) -> Hresult {
        if ppenum.is_null() {
            return E_POINTER;
        }
        // SAFETY: `ppenum` was checked non-null.
        unsafe {
            *ppenum = null_mut();
        }
        if this.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` points to a live `FormatEtcEnumerator`.
        let obj = unsafe { &*(this as *const FormatEtcEnumerator) };
        let cfs: Vec<u16> = obj.formats.iter().map(|f| f.cf_format).collect();
        let cloned = FormatEtcEnumerator::new_raw(&cfs, obj.index.load(Ordering::Acquire));
        // SAFETY: `ppenum` is valid and receives a newly refcounted `IEnumFORMATETC`.
        unsafe {
            *ppenum = cloned.cast();
        }
        S_OK
    }

    #[repr(C)]
    struct DataObjectVTable {
        query_interface:
            unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> Hresult,
        add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
        release: unsafe extern "system" fn(*mut c_void) -> u32,
        get_data:
            unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium) -> Hresult,
        get_data_here:
            unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut StgMedium) -> Hresult,
        query_get_data: unsafe extern "system" fn(*mut c_void, *const FormatEtc) -> Hresult,
        get_canonical_format_etc:
            unsafe extern "system" fn(*mut c_void, *const FormatEtc, *mut FormatEtc) -> Hresult,
        set_data: unsafe extern "system" fn(
            *mut c_void,
            *const FormatEtc,
            *const StgMedium,
            i32,
        ) -> Hresult,
        enum_format_etc: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> Hresult,
        d_advise: unsafe extern "system" fn(
            *mut c_void,
            *const FormatEtc,
            u32,
            *mut c_void,
            *mut u32,
        ) -> Hresult,
        d_unadvise: unsafe extern "system" fn(*mut c_void, u32) -> Hresult,
        enum_d_advise: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> Hresult,
    }

    #[repr(C)]
    pub(super) struct DragDataObject {
        vtable: &'static DataObjectVTable,
        ref_count: AtomicU32,
        entries: Mutex<Vec<(u16, Vec<u8>)>>,
    }

    static DATA_OBJECT_VTABLE: DataObjectVTable = DataObjectVTable {
        query_interface: data_obj_query_interface,
        add_ref: data_obj_add_ref,
        release: data_obj_release,
        get_data: data_obj_get_data,
        get_data_here: data_obj_get_data_here,
        query_get_data: data_obj_query_get_data,
        get_canonical_format_etc: data_obj_get_canonical_format_etc,
        set_data: data_obj_set_data,
        enum_format_etc: data_obj_enum_format_etc,
        d_advise: data_obj_d_advise,
        d_unadvise: data_obj_d_unadvise,
        enum_d_advise: data_obj_enum_d_advise,
    };

    impl DragDataObject {
        pub(super) fn new_raw(entries: Vec<(u16, Vec<u8>)>) -> *mut Self {
            Box::into_raw(Box::new(Self {
                vtable: &DATA_OBJECT_VTABLE,
                ref_count: AtomicU32::new(1),
                entries: Mutex::new(entries),
            }))
        }

        fn validate_format_meta(fmt: &FormatEtc) -> Result<(), Hresult> {
            if fmt.dw_aspect != DVASPECT_CONTENT && fmt.dw_aspect != 0 {
                return Err(DV_E_DVASPECT);
            }
            if fmt.lindex != -1 && fmt.lindex != 0 {
                return Err(DV_E_LINDEX);
            }
            if (fmt.tymed & TYMED_HGLOBAL) == 0 {
                return Err(DV_E_TYMED);
            }
            Ok(())
        }

        fn clone_payload(&self, fmt: &FormatEtc) -> Result<Vec<u8>, Hresult> {
            let guard = self.entries.lock().map_err(|_| E_OUTOFMEMORY)?;
            let Some((_, payload)) = guard.iter().find(|(cf, _)| *cf == fmt.cf_format) else {
                return Err(DV_E_FORMATETC);
            };
            Self::validate_format_meta(fmt)?;
            Ok(payload.clone())
        }

        fn has_payload(&self, fmt: &FormatEtc) -> Result<(), Hresult> {
            let guard = self.entries.lock().map_err(|_| E_OUTOFMEMORY)?;
            if !guard.iter().any(|(cf, _)| *cf == fmt.cf_format) {
                return Err(DV_E_FORMATETC);
            }
            Self::validate_format_meta(fmt)
        }

        fn upsert_payload(&self, cf_format: u16, bytes: Vec<u8>) -> Result<(), Hresult> {
            let mut guard = self.entries.lock().map_err(|_| E_OUTOFMEMORY)?;
            if let Some((_, existing)) = guard.iter_mut().find(|(cf, _)| *cf == cf_format) {
                *existing = bytes;
            } else {
                guard.push((cf_format, bytes));
            }
            Ok(())
        }

        fn list_formats(&self) -> Vec<u16> {
            self.entries
                .lock()
                .map(|g| g.iter().map(|(cf, _)| *cf).collect())
                .unwrap_or_default()
        }
    }

    fn alloc_hglobal_copy(bytes: &[u8]) -> Result<*mut c_void, Hresult> {
        let alloc_size = bytes.len().max(1);
        // SAFETY: `GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, alloc_size)` allocates a zeroed Win32
        // movable global block suitable for transferring ownership inside `STGMEDIUM::hGlobal`.
        let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, alloc_size) }
            .map_err(|_| E_OUTOFMEMORY)?;
        // SAFETY: `hglobal` is a valid newly allocated handle from `GlobalAlloc`.
        let locked = unsafe { GlobalLock(hglobal) };
        if locked.is_null() {
            // SAFETY: Reclaim `hglobal` on lock failure so no global memory leaks.
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(E_OUTOFMEMORY);
        }
        if !bytes.is_empty() {
            // SAFETY: `locked` points to `alloc_size >= bytes.len()` writable bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), locked.cast::<u8>(), bytes.len());
            }
        }
        // SAFETY: Balances `GlobalLock(hglobal)` before transferring `hglobal` to the caller.
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        Ok(hglobal.0)
    }

    unsafe extern "system" fn data_obj_query_interface(
        this: *mut c_void,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> Hresult {
        if ppv.is_null() {
            return E_POINTER;
        }
        // SAFETY: `ppv` was checked non-null.
        unsafe {
            *ppv = null_mut();
        }
        if this.is_null() || riid.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `riid` is a valid non-null GUID pointer.
        let iid = unsafe { *riid };
        if iid == IID_IUNKNOWN || iid == IID_IDATAOBJECT {
            // SAFETY: `this` is a valid `DragDataObject`.
            unsafe {
                data_obj_add_ref(this);
                *ppv = this;
            }
            S_OK
        } else {
            E_NOINTERFACE
        }
    }

    unsafe extern "system" fn data_obj_add_ref(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        // SAFETY: `this` points to a live `DragDataObject`.
        let obj = unsafe { &*(this as *const DragDataObject) };
        obj.ref_count.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(super) unsafe extern "system" fn data_obj_release(this: *mut c_void) -> u32 {
        if this.is_null() {
            return 0;
        }
        // SAFETY: `this` points to a live `DragDataObject`.
        let remaining = unsafe {
            let obj = &*(this as *const DragDataObject);
            obj.ref_count.fetch_sub(1, Ordering::AcqRel) - 1
        };
        if remaining == 0 {
            fence(Ordering::Acquire);
            // SAFETY: Refcount reached 0; reclaim `Box` allocation cleanly.
            unsafe {
                drop(Box::from_raw(this as *mut DragDataObject));
            }
        }
        remaining
    }

    unsafe extern "system" fn data_obj_get_data(
        this: *mut c_void,
        pformatetc: *const FormatEtc,
        pmedium: *mut StgMedium,
    ) -> Hresult {
        if this.is_null() || pformatetc.is_null() || pmedium.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `pmedium` was checked non-null; initialize out-struct before writing.
        unsafe {
            *pmedium = StgMedium::empty();
        }
        // SAFETY: `this` and `pformatetc` were checked non-null.
        let (obj, fmt) = unsafe { (&*(this as *const DragDataObject), &*pformatetc) };
        let payload = match obj.clone_payload(fmt) {
            Ok(bytes) => bytes,
            Err(status) => return status,
        };
        match alloc_hglobal_copy(&payload) {
            Ok(hglobal) => {
                // SAFETY: `pmedium` is valid; transfers ownership of `hglobal` with `pUnkForRelease = NULL`.
                unsafe {
                    *pmedium = StgMedium {
                        tymed: TYMED_HGLOBAL,
                        hglobal,
                        punk_for_release: null_mut(),
                    };
                }
                S_OK
            }
            Err(hr) => hr,
        }
    }

    unsafe extern "system" fn data_obj_get_data_here(
        this: *mut c_void,
        pformatetc: *const FormatEtc,
        pmedium: *mut StgMedium,
    ) -> Hresult {
        if this.is_null() || pformatetc.is_null() || pmedium.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: All three pointers were checked non-null.
        let (obj, fmt, medium) =
            unsafe { (&*(this as *const DragDataObject), &*pformatetc, &*pmedium) };
        if medium.tymed != TYMED_HGLOBAL || medium.hglobal.is_null() {
            return DV_E_TYMED;
        }
        let payload = match obj.clone_payload(fmt) {
            Ok(bytes) => bytes,
            Err(status) => return status,
        };
        let hglobal = HGLOBAL(medium.hglobal);
        // SAFETY: `hglobal` is a caller-supplied non-null `TYMED_HGLOBAL` block.
        let cap = unsafe { GlobalSize(hglobal) };
        if cap < payload.len() {
            return STG_E_MEDIUMFULL;
        }
        // SAFETY: Locks `hglobal` to copy `payload.len() <= cap` bytes into caller storage.
        let locked = unsafe { GlobalLock(hglobal) };
        if locked.is_null() {
            return E_OUTOFMEMORY;
        }
        if !payload.is_empty() {
            // SAFETY: `locked` has at least `payload.len()` writable bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(payload.as_ptr(), locked.cast::<u8>(), payload.len());
            }
        }
        // SAFETY: Pairs `GlobalLock(hglobal)` without freeing caller-owned handle.
        unsafe {
            let _ = GlobalUnlock(hglobal);
        }
        S_OK
    }

    unsafe extern "system" fn data_obj_query_get_data(
        this: *mut c_void,
        pformatetc: *const FormatEtc,
    ) -> Hresult {
        if this.is_null() || pformatetc.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: `this` and `pformatetc` were checked non-null.
        let (obj, fmt) = unsafe { (&*(this as *const DragDataObject), &*pformatetc) };
        match obj.has_payload(fmt) {
            Ok(()) => S_OK,
            Err(status) => status,
        }
    }

    unsafe extern "system" fn data_obj_get_canonical_format_etc(
        _this: *mut c_void,
        pformatetc_in: *const FormatEtc,
        pformatetc_out: *mut FormatEtc,
    ) -> Hresult {
        if pformatetc_out.is_null() {
            return E_POINTER;
        }
        if pformatetc_in.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: Both descriptors were checked non-null; copies input and clears `ptd` per MSDN.
        unsafe {
            *pformatetc_out = *pformatetc_in;
            (*pformatetc_out).ptd = null_mut();
        }
        DATA_S_SAMEFORMATETC
    }

    unsafe extern "system" fn data_obj_set_data(
        this: *mut c_void,
        pformatetc: *const FormatEtc,
        pmedium: *const StgMedium,
        frelease: i32,
    ) -> Hresult {
        if this.is_null() || pformatetc.is_null() || pmedium.is_null() {
            return E_INVALIDARG;
        }
        // SAFETY: All pointers were checked non-null.
        let (obj, fmt, medium) =
            unsafe { (&*(this as *const DragDataObject), &*pformatetc, &*pmedium) };
        if medium.tymed != TYMED_HGLOBAL || medium.hglobal.is_null() {
            return DV_E_TYMED;
        }
        let hglobal = HGLOBAL(medium.hglobal);
        // SAFETY: `hglobal` is a non-null `TYMED_HGLOBAL` provided by the caller.
        let size = unsafe { GlobalSize(hglobal) };
        let mut copied = Vec::with_capacity(size);
        if size > 0 {
            // SAFETY: Lock `hglobal` to snapshot its bytes before releasing or returning.
            let locked = unsafe { GlobalLock(hglobal) };
            if locked.is_null() {
                return E_OUTOFMEMORY;
            }
            // SAFETY: `locked` exposes `size` readable bytes while locked.
            let slice = unsafe { std::slice::from_raw_parts(locked.cast::<u8>(), size) };
            copied.extend_from_slice(slice);
            // SAFETY: Pairs `GlobalLock(hglobal)`.
            unsafe {
                let _ = GlobalUnlock(hglobal);
            }
        }
        if let Err(hr) = obj.upsert_payload(fmt.cf_format, copied) {
            return hr;
        }
        if frelease != 0 {
            let mut owned = *medium;
            // SAFETY: `fRelease != 0` transfers ownership of `medium` to `SetData`; release cleanly.
            unsafe {
                ReleaseStgMedium(&mut owned);
            }
        }
        S_OK
    }

    unsafe extern "system" fn data_obj_enum_format_etc(
        this: *mut c_void,
        dw_direction: u32,
        ppenum: *mut *mut c_void,
    ) -> Hresult {
        if ppenum.is_null() {
            return E_POINTER;
        }
        // SAFETY: `ppenum` was checked non-null.
        unsafe {
            *ppenum = null_mut();
        }
        if this.is_null() {
            return E_INVALIDARG;
        }
        if dw_direction != DATADIR_GET {
            return E_NOTIMPL;
        }
        // SAFETY: `this` points to a live `DragDataObject`.
        let obj = unsafe { &*(this as *const DragDataObject) };
        let cfs = obj.list_formats();
        let enumerator = FormatEtcEnumerator::new_raw(&cfs, 0);
        // SAFETY: `ppenum` is valid and receives a newly refcounted `IEnumFORMATETC`.
        unsafe {
            *ppenum = enumerator.cast();
        }
        S_OK
    }

    unsafe extern "system" fn data_obj_d_advise(
        _this: *mut c_void,
        _pformatetc: *const FormatEtc,
        _advf: u32,
        _p_adv_sink: *mut c_void,
        _pdw_connection: *mut u32,
    ) -> Hresult {
        OLE_E_ADVISENOTSUPPORTED
    }

    unsafe extern "system" fn data_obj_d_unadvise(
        _this: *mut c_void,
        _dw_connection: u32,
    ) -> Hresult {
        OLE_E_ADVISENOTSUPPORTED
    }

    unsafe extern "system" fn data_obj_enum_d_advise(
        _this: *mut c_void,
        ppenum: *mut *mut c_void,
    ) -> Hresult {
        if !ppenum.is_null() {
            // SAFETY: `ppenum` was checked non-null.
            unsafe {
                *ppenum = null_mut();
            }
        }
        OLE_E_ADVISENOTSUPPORTED
    }

    fn register_clipboard_format_ascii(name: &str) -> Option<u16> {
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is a valid NUL-terminated UTF-16 string for `RegisterClipboardFormatW`.
        let id = unsafe { RegisterClipboardFormatW(PCWSTR(wide.as_ptr())) };
        u16::try_from(id).ok().filter(|&v| v != 0)
    }

    /// Encodes UTF-8 text into a NUL-terminated Windows code-page (`CP_ACP` / `CP_OEMCP`) byte
    /// buffer for `CF_TEXT` / `CF_OEMTEXT` / `UniformResourceLocator`.
    fn encode_codepage_text(text: &str, code_page: u32) -> Vec<u8> {
        let wide: Vec<u16> = text.encode_utf16().filter(|&u| u != 0).collect();
        if wide.is_empty() {
            return vec![0];
        }
        // SAFETY: Queries required byte length in `code_page` for the valid `wide` UTF-16 slice.
        let needed = unsafe {
            WideCharToMultiByte(
                code_page,
                0,
                wide.as_ptr(),
                wide.len() as i32,
                null_mut(),
                0,
                std::ptr::null(),
                null_mut(),
            )
        };
        if needed > 0 {
            let mut out = vec![0u8; needed as usize + 1];
            // SAFETY: `out` has capacity `needed + 1` bytes; trailing NUL stays 0.
            let written = unsafe {
                WideCharToMultiByte(
                    code_page,
                    0,
                    wide.as_ptr(),
                    wide.len() as i32,
                    out.as_mut_ptr(),
                    needed,
                    std::ptr::null(),
                    null_mut(),
                )
            };
            if written > 0 {
                out.truncate(written as usize);
                out.push(0);
                return out;
            }
        }
        let mut fallback: Vec<u8> = text.bytes().filter(|&b| b != 0).collect();
        fallback.push(0);
        fallback
    }

    fn encode_cf_text(text: &str) -> Vec<u8> {
        encode_codepage_text(text, CP_ACP)
    }

    fn encode_cf_oemtext(text: &str) -> Vec<u8> {
        encode_codepage_text(text, CP_OEMCP)
    }

    pub(super) struct OleDragPayload {
        pub(super) primary_cf: u16,
        pub(super) entries: Vec<(u16, Vec<u8>)>,
        pub(super) allowed_effects: u32,
    }

    pub(super) fn build_ole_entries(data: &NativeDragData) -> Option<OleDragPayload> {
        let cf_preferred = register_clipboard_format_ascii("Preferred DropEffect");
        match data {
            NativeDragData::Text(text) => {
                if text.is_empty() {
                    return None;
                }
                let mut entries = vec![
                    (CF_UNICODETEXT, encode_unicode_text(text)),
                    (CF_TEXT, encode_cf_text(text)),
                    (CF_OEMTEXT, encode_cf_oemtext(text)),
                ];
                let mut allowed_effects = DROPEFFECT_COPY | DROPEFFECT_MOVE;
                let trimmed = text.trim();
                if is_http_url(trimmed) {
                    if let Some(cf_url_w) =
                        register_clipboard_format_ascii("UniformResourceLocatorW")
                    {
                        entries.push((cf_url_w, encode_unicode_text(trimmed)));
                    }
                    if let Some(cf_url_a) =
                        register_clipboard_format_ascii("UniformResourceLocator")
                    {
                        entries.push((cf_url_a, encode_cf_text(trimmed)));
                    }
                    allowed_effects |= DROPEFFECT_LINK;
                }
                if let Some(cf_pref) = cf_preferred {
                    entries.push((cf_pref, DROPEFFECT_COPY.to_le_bytes().to_vec()));
                }
                Some(OleDragPayload {
                    primary_cf: CF_UNICODETEXT,
                    entries,
                    allowed_effects,
                })
            }
            NativeDragData::Files(paths) => {
                if paths.iter().all(|p| p.as_os_str().is_empty()) {
                    return None;
                }
                // Files/images strictly advertise `DROPEFFECT_COPY` so targets never move or delete originals.
                let mut entries = vec![(CF_HDROP, encode_drop_files(paths))];
                if let Some(cf_pref) = cf_preferred {
                    entries.push((cf_pref, DROPEFFECT_COPY.to_le_bytes().to_vec()));
                }
                Some(OleDragPayload {
                    primary_cf: CF_HDROP,
                    entries,
                    allowed_effects: DROPEFFECT_COPY,
                })
            }
        }
    }

    pub(super) fn start_ole_drag(data: &NativeDragData) -> NativeDragOutcome {
        let Some(OleDragPayload {
            primary_cf,
            entries,
            allowed_effects,
        }) = build_ole_entries(data)
        else {
            return NativeDragOutcome::Cancelled;
        };

        // Verify the physical left button is still held before entering the modal OLE loop.
        // SAFETY: `GetAsyncKeyState` is a thread-safe read-only Win32 key state query.
        if unsafe { GetAsyncKeyState(i32::from(VK_LBUTTON.0)) } >= 0 {
            return NativeDragOutcome::Cancelled;
        }

        let Some(_ole_guard) = OleInitGuard::enter() else {
            return NativeDragOutcome::Unsupported;
        };
        let _drag_flag_guard = ActiveNativeDragGuard::enter();

        // Release any mouse capture held by the host GPUI window (`WM_LBUTTONDOWN -> SetCapture`)
        // so Windows OLE `DoDragDrop` can acquire clean drag-loop capture immediately.
        // SAFETY: `ReleaseCapture` safely releases mouse capture on the calling UI thread if held.
        unsafe {
            let _ = ReleaseCapture();
        }

        let data_obj = ComHandle {
            ptr: DragDataObject::new_raw(entries).cast(),
            release_fn: data_obj_release,
        };
        let drop_source = ComHandle {
            ptr: SimpleDropSource::new_raw().cast(),
            release_fn: drop_source_release,
        };

        let mut effect = 0u32;
        // SAFETY: Both `data_obj.ptr` (`IDataObject`) and `drop_source.ptr` (`IDropSource`) are
        // valid refcounted COM interfaces alive across `DoDragDrop`; OLE is initialized by `_ole_guard`.
        let hr = unsafe { DoDragDrop(data_obj.ptr, drop_source.ptr, allowed_effects, &mut effect) };

        let outcome = if hr == DRAGDROP_S_DROP && effect != 0 {
            NativeDragOutcome::Dropped
        } else if hr == DRAGDROP_S_CANCEL || hr == DRAGDROP_S_DROP {
            NativeDragOutcome::Cancelled
        } else {
            NativeDragOutcome::Unsupported
        };
        tracing::debug!(
            cf_format = primary_cf,
            allowed_effects,
            hr,
            effect,
            ?outcome,
            "OLE native drag finished"
        );
        outcome
    }

    #[cfg(test)]
    pub(super) mod test_helpers {
        use windows::Win32::Foundation::HGLOBAL;

        use super::*;

        pub(crate) fn verify_com_data_object_and_drop_source_roundtrip() {
            let encoded = encode_unicode_text("ClipboardX 拖出");
            let encoded_cf_text = encode_cf_text("ClipboardX 拖出");
            let data_ptr = DragDataObject::new_raw(vec![
                (CF_UNICODETEXT, encoded.clone()),
                (CF_TEXT, encoded_cf_text),
            ])
            .cast::<c_void>();
            let drop_ptr = SimpleDropSource::new_raw().cast::<c_void>();

            // SAFETY: Exercises our own COM vtables (`IUnknown`, `IDataObject`, `IEnumFORMATETC`,
            // `IDropSource`) and releases every interface and `HGLOBAL` before returning.
            unsafe {
                let data_vtbl = &*(*(data_ptr as *const *const DataObjectVTable));
                let mut qi_out: *mut c_void = null_mut();
                assert_eq!(
                    (data_vtbl.query_interface)(data_ptr, &IID_IDATAOBJECT, &mut qi_out),
                    S_OK
                );
                assert_eq!(qi_out, data_ptr);
                assert_eq!((data_vtbl.release)(qi_out), 1);

                let text_fmt = FormatEtc {
                    cf_format: CF_UNICODETEXT,
                    ptd: null_mut(),
                    dw_aspect: DVASPECT_CONTENT,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL,
                };
                assert_eq!((data_vtbl.query_get_data)(data_ptr, &text_fmt), S_OK);

                let lindex_zero_fmt = FormatEtc {
                    lindex: 0,
                    ..text_fmt
                };
                assert_eq!((data_vtbl.query_get_data)(data_ptr, &lindex_zero_fmt), S_OK);

                let bad_lindex_fmt = FormatEtc {
                    lindex: 1,
                    ..text_fmt
                };
                assert_eq!(
                    (data_vtbl.query_get_data)(data_ptr, &bad_lindex_fmt),
                    DV_E_LINDEX
                );

                let wrong_fmt = FormatEtc {
                    cf_format: CF_HDROP,
                    ..text_fmt
                };
                assert_eq!(
                    (data_vtbl.query_get_data)(data_ptr, &wrong_fmt),
                    DV_E_FORMATETC
                );

                let mut medium = StgMedium::empty();
                assert_eq!((data_vtbl.get_data)(data_ptr, &text_fmt, &mut medium), S_OK);
                assert_eq!(medium.tymed, TYMED_HGLOBAL);
                assert!(!medium.hglobal.is_null());

                let hglobal = HGLOBAL(medium.hglobal);
                let locked = GlobalLock(hglobal);
                assert!(!locked.is_null());
                let slice = std::slice::from_raw_parts(locked.cast::<u8>(), encoded.len());
                assert_eq!(slice, encoded.as_slice());
                let _ = GlobalUnlock(hglobal);
                let _ = GlobalFree(Some(hglobal));

                let mut enum_ptr: *mut c_void = null_mut();
                assert_eq!(
                    (data_vtbl.enum_format_etc)(data_ptr, DATADIR_GET, &mut enum_ptr),
                    S_OK
                );
                assert!(!enum_ptr.is_null());
                let enum_vtbl = &*(*(enum_ptr as *const *const EnumFormatEtcVTable));
                let mut fetched_fmt = wrong_fmt;
                let mut fetched = 0u32;
                assert_eq!(
                    (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
                    S_OK
                );
                assert_eq!(fetched, 1);
                assert_eq!(fetched_fmt.cf_format, CF_UNICODETEXT);
                assert_eq!(
                    (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
                    S_OK
                );
                assert_eq!(fetched, 1);
                assert_eq!(fetched_fmt.cf_format, CF_TEXT);
                assert_eq!(
                    (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
                    S_FALSE
                );
                assert_eq!(fetched, 0);
                assert_eq!((enum_vtbl.reset)(enum_ptr), S_OK);
                assert_eq!(
                    (enum_vtbl.next)(enum_ptr, 1, &mut fetched_fmt, &mut fetched),
                    S_OK
                );
                assert_eq!(fetched, 1);
                assert_eq!((enum_vtbl.release)(enum_ptr), 0);

                let mut canonical = FormatEtc {
                    cf_format: 0,
                    ptd: data_ptr,
                    dw_aspect: 0,
                    lindex: 0,
                    tymed: 0,
                };
                assert_eq!(
                    (data_vtbl.get_canonical_format_etc)(
                        data_ptr,
                        std::ptr::null(),
                        &mut canonical
                    ),
                    E_INVALIDARG
                );
                assert_eq!(
                    (data_vtbl.get_canonical_format_etc)(data_ptr, &text_fmt, &mut canonical),
                    DATA_S_SAMEFORMATETC
                );
                assert_eq!(canonical.cf_format, CF_UNICODETEXT);
                assert!(canonical.ptd.is_null());

                // Verify `GetDataHere` writes cleanly into a pre-allocated HGLOBAL.
                let here_hglobal = alloc_hglobal_copy(&vec![0u8; encoded.len() + 8]);
                assert!(here_hglobal.is_ok());
                if let Ok(raw_here) = here_hglobal {
                    let mut here_medium = StgMedium {
                        tymed: TYMED_HGLOBAL,
                        hglobal: raw_here,
                        punk_for_release: null_mut(),
                    };
                    assert_eq!(
                        (data_vtbl.get_data_here)(data_ptr, &text_fmt, &mut here_medium),
                        S_OK
                    );
                    let hg = HGLOBAL(raw_here);
                    let locked = GlobalLock(hg);
                    assert!(!locked.is_null());
                    let slice = std::slice::from_raw_parts(locked.cast::<u8>(), encoded.len());
                    assert_eq!(slice, encoded.as_slice());
                    let _ = GlobalUnlock(hg);
                    let _ = GlobalFree(Some(hg));
                }

                // Verify `SetData` stores dynamic formats (e.g. Shell DropDescription / Chromium hints)
                // and releases owned HGLOBAL when `fRelease != 0`.
                let custom_cf: u16 = 0xC123;
                let custom_bytes = [1u8, 2, 3, 4];
                let set_hglobal = alloc_hglobal_copy(&custom_bytes);
                assert!(set_hglobal.is_ok());
                if let Ok(raw_set) = set_hglobal {
                    let custom_fmt = FormatEtc {
                        cf_format: custom_cf,
                        ..text_fmt
                    };
                    let set_medium = StgMedium {
                        tymed: TYMED_HGLOBAL,
                        hglobal: raw_set,
                        punk_for_release: null_mut(),
                    };
                    assert_eq!(
                        (data_vtbl.set_data)(data_ptr, &custom_fmt, &set_medium, 1),
                        S_OK
                    );
                    assert_eq!((data_vtbl.query_get_data)(data_ptr, &custom_fmt), S_OK);
                    let mut read_back = StgMedium::empty();
                    assert_eq!(
                        (data_vtbl.get_data)(data_ptr, &custom_fmt, &mut read_back),
                        S_OK
                    );
                    let hg = HGLOBAL(read_back.hglobal);
                    let locked = GlobalLock(hg);
                    assert!(!locked.is_null());
                    let slice = std::slice::from_raw_parts(locked.cast::<u8>(), custom_bytes.len());
                    assert_eq!(slice, &custom_bytes);
                    let _ = GlobalUnlock(hg);
                    let _ = GlobalFree(Some(hg));
                }

                // Verify `build_ole_entries` adds CF_UNICODETEXT, CF_TEXT, CF_OEMTEXT, URL formats
                // + LINK effect for HTTP(S) URLs.
                let url_built = build_ole_entries(&NativeDragData::Text(
                    "https://github.com/GXSZone/ClipboardX".to_owned(),
                ));
                assert!(url_built.is_some());
                if let Some(payload) = url_built {
                    assert_eq!(payload.primary_cf, CF_UNICODETEXT);
                    assert_eq!(
                        payload.allowed_effects,
                        DROPEFFECT_COPY | DROPEFFECT_MOVE | DROPEFFECT_LINK
                    );
                    assert!(payload.entries.iter().any(|(cf, _)| *cf == CF_OEMTEXT));
                    assert!(payload.entries.len() >= 5);
                }

                let drop_vtbl = &*(*(drop_ptr as *const *const DropSourceVTable));
                assert_eq!(
                    (drop_vtbl.query_continue_drag)(drop_ptr, 1, MK_LBUTTON),
                    DRAGDROP_S_CANCEL
                );
                assert_eq!(
                    (drop_vtbl.query_continue_drag)(drop_ptr, 0, MK_LBUTTON | MK_RBUTTON),
                    DRAGDROP_S_CANCEL
                );
                assert_eq!(
                    (drop_vtbl.query_continue_drag)(drop_ptr, 0, 0),
                    DRAGDROP_S_DROP
                );
                assert_eq!(
                    (drop_vtbl.query_continue_drag)(drop_ptr, 0, MK_LBUTTON),
                    S_OK
                );
                assert_eq!(
                    (drop_vtbl.give_feedback)(drop_ptr, DROPEFFECT_COPY),
                    DRAGDROP_S_USEDEFAULTCURSORS
                );

                assert_eq!((drop_vtbl.release)(drop_ptr), 0);
                assert_eq!((data_vtbl.release)(data_ptr), 0);
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos_cocoa {
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::ptr::null_mut;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{
        NativeDragData, NativeDragOutcome, is_http_url, mark_native_drag_finished,
        mark_native_drag_started,
    };

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct NsPoint {
        x: f64,
        y: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct NsSize {
        width: f64,
        height: f64,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct NsRect {
        origin: NsPoint,
        size: NsSize,
    }

    const K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION: i32 = 0;
    const NS_EVENT_TYPE_LEFT_MOUSE_DOWN: usize = 1;
    const NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED: usize = 6;
    const NS_DRAG_OPERATION_COPY: usize = 1;
    const NS_DRAG_OPERATION_GENERIC: usize = 4;

    static MACOS_DRAG_IS_FILES: AtomicBool = AtomicBool::new(false);

    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "Foundation", kind = "framework")]
    unsafe extern "C" {}

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceButtonState(state_id: i32, button: u32) -> bool;
    }

    #[link(name = "objc")]
    unsafe extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *mut c_void;
        fn objc_allocateClassPair(
            superclass: *mut c_void,
            name: *const c_char,
            extra_bytes: usize,
        ) -> *mut c_void;
        fn objc_registerClassPair(cls: *mut c_void);
        fn class_addMethod(
            cls: *mut c_void,
            name: *mut c_void,
            imp: *const c_void,
            types: *const c_char,
        ) -> bool;
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
        fn objc_msgSend();
    }

    struct AutoreleasePoolGuard(*mut c_void);

    impl AutoreleasePoolGuard {
        fn new() -> Self {
            // SAFETY: Balances `objc_autoreleasePoolPush` with `objc_autoreleasePoolPop` on drop.
            Self(unsafe { objc_autoreleasePoolPush() })
        }
    }

    impl Drop for AutoreleasePoolGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was returned by `objc_autoreleasePoolPush` on this thread.
                unsafe {
                    objc_autoreleasePoolPop(self.0);
                }
                self.0 = null_mut();
            }
        }
    }

    unsafe fn sel(name: &CStr) -> *mut c_void {
        // SAFETY: `name` is a guaranteed NUL-terminated CStr literal.
        unsafe { sel_registerName(name.as_ptr()) }
    }

    unsafe fn cls(name: &CStr) -> *mut c_void {
        // SAFETY: `name` is a guaranteed NUL-terminated CStr literal.
        unsafe { objc_getClass(name.as_ptr()) }
    }

    unsafe fn msg0(obj: *mut c_void, s: *mut c_void) -> *mut c_void {
        if obj.is_null() {
            return null_mut();
        }
        // SAFETY: Casts `objc_msgSend` to exact non-variadic signature matching ABI on x86_64/aarch64.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg0_usize(obj: *mut c_void, s: *mut c_void) -> usize {
        if obj.is_null() {
            return 0;
        }
        // SAFETY: Exact non-variadic ObjC message send returning `NSUInteger`.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg0_isize(obj: *mut c_void, s: *mut c_void) -> isize {
        if obj.is_null() {
            return 0;
        }
        // SAFETY: Exact non-variadic ObjC message send returning `NSInteger`.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> isize =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg0_bool(obj: *mut c_void, s: *mut c_void) -> bool {
        if obj.is_null() {
            return false;
        }
        // SAFETY: Exact non-variadic ObjC message send returning `BOOL`.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> bool =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg0_point(obj: *mut c_void, s: *mut c_void) -> NsPoint {
        if obj.is_null() {
            return NsPoint::default();
        }
        // SAFETY: 16-byte `NSPoint` is returned directly in registers on both x86_64 and aarch64 macOS.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void) -> NsPoint =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s) }
    }

    unsafe fn msg1(obj: *mut c_void, s: *mut c_void, a1: *mut c_void) -> *mut c_void {
        if obj.is_null() {
            return null_mut();
        }
        // SAFETY: Exact non-variadic ObjC message send for 1 pointer argument.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s, a1) }
    }

    unsafe fn msg1_usize(obj: *mut c_void, s: *mut c_void, a1: usize) -> *mut c_void {
        if obj.is_null() {
            return null_mut();
        }
        // SAFETY: Exact non-variadic ObjC message send for 1 `NSUInteger` argument.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s, a1) }
    }

    unsafe fn msg2_bool(
        obj: *mut c_void,
        s: *mut c_void,
        a1: *mut c_void,
        a2: *mut c_void,
    ) -> bool {
        if obj.is_null() {
            return false;
        }
        // SAFETY: Exact non-variadic ObjC message send returning `BOOL` (bool).
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, *mut c_void, *mut c_void) -> bool =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s, a1, a2) }
    }

    unsafe fn msg3(
        obj: *mut c_void,
        s: *mut c_void,
        a1: *mut c_void,
        a2: *mut c_void,
        a3: *mut c_void,
    ) -> *mut c_void {
        if obj.is_null() {
            return null_mut();
        }
        // SAFETY: Exact non-variadic ObjC message send for 3 pointer arguments.
        let f: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
            *mut c_void,
        ) -> *mut c_void = unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(obj, s, a1, a2, a3) }
    }

    unsafe fn msg_convert_point(
        view: *mut c_void,
        s: *mut c_void,
        pt: NsPoint,
        from_view: *mut c_void,
    ) -> NsPoint {
        if view.is_null() {
            return pt;
        }
        // SAFETY: Exact non-variadic ObjC message send for `convertPoint:fromView:`.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, NsPoint, *mut c_void) -> NsPoint =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(view, s, pt, from_view) }
    }

    unsafe fn msg_set_dragging_frame(
        item: *mut c_void,
        s: *mut c_void,
        rect: NsRect,
        contents: *mut c_void,
    ) {
        if item.is_null() {
            return;
        }
        // SAFETY: Exact non-variadic ObjC message send for `(NSRect, id) -> void`.
        let f: unsafe extern "C" fn(*mut c_void, *mut c_void, NsRect, *mut c_void) =
            unsafe { std::mem::transmute(objc_msgSend as *const c_void) };
        unsafe { f(item, s, rect, contents) };
    }

    unsafe fn synthesize_left_drag_event(window: *mut c_void, win_pt: NsPoint) -> *mut c_void {
        // SAFETY: Builds an autoreleased `NSEvent` of type `NSLeftMouseDragged` anchored at `win_pt`
        // when `[NSApp currentEvent]` has already drained on an async executor tick.
        unsafe {
            let nsevent_cls = cls(c"NSEvent");
            if nsevent_cls.is_null() {
                return null_mut();
            }
            let win_num = msg0_isize(window, sel(c"windowNumber"));
            let proc_info = msg0(cls(c"NSProcessInfo"), sel(c"processInfo"));
            let uptime_fn: unsafe extern "C" fn(*mut c_void, *mut c_void) -> f64 =
                std::mem::transmute(objc_msgSend as *const c_void);
            let timestamp = if proc_info.is_null() {
                0.0
            } else {
                uptime_fn(proc_info, sel(c"systemUptime"))
            };
            let make_sel = sel(
                c"mouseEventWithType:location:modifierFlags:timestamp:windowNumber:context:eventNumber:clickCount:pressure:",
            );
            let make_fn: unsafe extern "C" fn(
                *mut c_void,
                *mut c_void,
                usize,
                NsPoint,
                usize,
                f64,
                isize,
                *mut c_void,
                isize,
                isize,
                f32,
            ) -> *mut c_void = std::mem::transmute(objc_msgSend as *const c_void);
            make_fn(
                nsevent_cls,
                make_sel,
                NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED,
                win_pt,
                0,
                timestamp,
                win_num,
                null_mut(),
                0,
                1,
                1.0,
            )
        }
    }

    unsafe fn nsstring(text: &str) -> *mut c_void {
        let Ok(cstr) = CString::new(text.replace('\0', "")) else {
            return null_mut();
        };
        // SAFETY: `NSString::stringWithUTF8String:` creates an autoreleased NSString from valid UTF-8.
        unsafe {
            let ns_str_cls = cls(c"NSString");
            let s = sel(c"stringWithUTF8String:");
            msg1(ns_str_cls, s, cstr.as_ptr().cast_mut().cast())
        }
    }

    unsafe extern "C" fn dragging_source_operation_mask(
        _this: *mut c_void,
        _cmd: *mut c_void,
        _session: *mut c_void,
        _context: isize,
    ) -> usize {
        if MACOS_DRAG_IS_FILES.load(Ordering::Acquire) {
            // Strictly advertise Copy for files/images so Finder never moves/deletes originals.
            NS_DRAG_OPERATION_COPY
        } else {
            NS_DRAG_OPERATION_COPY | NS_DRAG_OPERATION_GENERIC
        }
    }

    unsafe extern "C" fn dragging_session_ended(
        _this: *mut c_void,
        _cmd: *mut c_void,
        _session: *mut c_void,
        _screen_point: NsPoint,
        _operation: usize,
    ) {
        mark_native_drag_finished();
    }

    /// Returns a process-lifetime retained singleton `ClipboardXDragSource` instance so AppKit's
    /// non-retaining `NSDraggingSource` reference remains valid across the entire async drag session.
    fn drag_source_singleton() -> *mut c_void {
        static SINGLETON_ADDR: OnceLock<usize> = OnceLock::new();
        let addr = *SINGLETON_ADDR.get_or_init(|| {
            // SAFETY: Dynamically registers an `NSObject` subclass implementing `NSDraggingSource`
            // and allocates one immortal instance (intentionally never autoreleased/freed).
            unsafe {
                let mut src_cls = cls(c"ClipboardXDragSource");
                if src_cls.is_null() {
                    let nsobject = cls(c"NSObject");
                    if nsobject.is_null() {
                        return 0;
                    }
                    let pair =
                        objc_allocateClassPair(nsobject, c"ClipboardXDragSource".as_ptr(), 0);
                    if pair.is_null() {
                        return 0;
                    }
                    let _ = class_addMethod(
                        pair,
                        sel(c"draggingSession:sourceOperationMaskForDraggingContext:"),
                        dragging_source_operation_mask as *const c_void,
                        c"Q@:@q".as_ptr(),
                    );
                    let _ = class_addMethod(
                        pair,
                        sel(c"draggingSession:endedAtPoint:operation:"),
                        dragging_session_ended as *const c_void,
                        c"v@:@{CGPoint=dd}Q".as_ptr(),
                    );
                    objc_registerClassPair(pair);
                    src_cls = pair;
                }
                let inst = msg0(msg0(src_cls, sel(c"alloc")), sel(c"init"));
                inst as usize
            }
        });
        addr as *mut c_void
    }

    unsafe fn resolve_drag_window(app: *mut c_void) -> *mut c_void {
        // SAFETY: Picks `keyWindow`, falling back to `mainWindow` or first visible window.
        unsafe {
            let key = msg0(app, sel(c"keyWindow"));
            if !key.is_null() {
                return key;
            }
            let main = msg0(app, sel(c"mainWindow"));
            if !main.is_null() {
                return main;
            }
            let windows = msg0(app, sel(c"windows"));
            let count = msg0_usize(windows, sel(c"count"));
            let obj_at = sel(c"objectAtIndex:");
            let is_vis = sel(c"isVisible");
            for i in 0..count {
                let win = msg1_usize(windows, obj_at, i);
                if !win.is_null() && msg0_bool(win, is_vis) {
                    return win;
                }
            }
            null_mut()
        }
    }

    pub(super) fn start_cocoa_drag(data: &NativeDragData) -> NativeDragOutcome {
        match data {
            NativeDragData::Text(text) if text.is_empty() => return NativeDragOutcome::Cancelled,
            NativeDragData::Files(paths) if paths.iter().all(|p| p.as_os_str().is_empty()) => {
                return NativeDragOutcome::Cancelled;
            }
            _ => {}
        }

        // Verify the physical left button is still held before starting an AppKit dragging session.
        // SAFETY: Read-only CoreGraphics primary button query.
        if !unsafe { CGEventSourceButtonState(K_CG_EVENT_SOURCE_STATE_COMBINED_SESSION, 0) } {
            return NativeDragOutcome::Cancelled;
        }

        let _pool = AutoreleasePoolGuard::new();
        // SAFETY: Executes AppKit dragging APIs on the UI thread using validated ObjC classes/selectors.
        unsafe {
            let app = msg0(cls(c"NSApplication"), sel(c"sharedApplication"));
            if app.is_null() {
                return NativeDragOutcome::Unsupported;
            }
            let window = resolve_drag_window(app);
            if window.is_null() {
                return NativeDragOutcome::Unsupported;
            }
            let content_view = msg0(window, sel(c"contentView"));
            if content_view.is_null() {
                return NativeDragOutcome::Unsupported;
            }

            let win_mouse_pt = msg0_point(window, sel(c"mouseLocationOutsideOfEventStream"));
            let mut event = msg0(app, sel(c"currentEvent"));
            let ev_type = if event.is_null() {
                0
            } else {
                msg0_usize(event, sel(c"type"))
            };
            if event.is_null()
                || (ev_type != NS_EVENT_TYPE_LEFT_MOUSE_DOWN
                    && ev_type != NS_EVENT_TYPE_LEFT_MOUSE_DRAGGED)
            {
                event = synthesize_left_drag_event(window, win_mouse_pt);
            }
            if event.is_null() {
                return NativeDragOutcome::Cancelled;
            }

            let view_pt = msg_convert_point(
                content_view,
                sel(c"convertPoint:fromView:"),
                win_mouse_pt,
                null_mut(),
            );
            let drag_frame = NsRect {
                origin: NsPoint {
                    x: (view_pt.x - 16.0).max(0.0),
                    y: (view_pt.y - 16.0).max(0.0),
                },
                size: NsSize {
                    width: 32.0,
                    height: 32.0,
                },
            };

            let items = msg0(cls(c"NSMutableArray"), sel(c"array"));
            if items.is_null() {
                return NativeDragOutcome::Unsupported;
            }

            let pb_item_cls = cls(c"NSPasteboardItem");
            let drag_item_cls = cls(c"NSDraggingItem");
            let url_cls = cls(c"NSURL");
            let ws = msg0(cls(c"NSWorkspace"), sel(c"sharedWorkspace"));
            let alloc_sel = sel(c"alloc");
            let init_sel = sel(c"init");
            let autorelease_sel = sel(c"autorelease");
            let set_str_sel = sel(c"setString:forType:");
            let init_writer_sel = sel(c"initWithPasteboardWriter:");
            let set_frame_sel = sel(c"setDraggingFrame:contents:");
            let add_obj_sel = sel(c"addObject:");
            let icon_for_file_sel = sel(c"iconForFile:");

            match data {
                NativeDragData::Text(text) => {
                    MACOS_DRAG_IS_FILES.store(false, Ordering::Release);
                    let pb_item = msg0(
                        msg0(msg0(pb_item_cls, alloc_sel), init_sel),
                        autorelease_sel,
                    );
                    let ns_text = nsstring(text);
                    let uti_text = nsstring("public.utf8-plain-text");
                    let _ = msg2_bool(pb_item, set_str_sel, ns_text, uti_text);
                    let trimmed = text.trim();
                    if is_http_url(trimmed) {
                        let ns_url_str = nsstring(trimmed);
                        let uti_url = nsstring("public.url");
                        let _ = msg2_bool(pb_item, set_str_sel, ns_url_str, uti_url);
                    }
                    let drag_item = msg0(
                        msg1(msg0(drag_item_cls, alloc_sel), init_writer_sel, pb_item),
                        autorelease_sel,
                    );
                    msg_set_dragging_frame(drag_item, set_frame_sel, drag_frame, null_mut());
                    let _ = msg1(items, add_obj_sel, drag_item);
                }
                NativeDragData::Files(paths) => {
                    MACOS_DRAG_IS_FILES.store(true, Ordering::Release);
                    let file_url_sel = sel(c"fileURLWithPath:");
                    for path in paths {
                        let raw = path.as_os_str().to_string_lossy();
                        if raw.is_empty() {
                            continue;
                        }
                        let ns_path = nsstring(&raw);
                        let ns_url = msg1(url_cls, file_url_sel, ns_path);
                        if ns_url.is_null() {
                            continue;
                        }
                        let icon = msg1(ws, icon_for_file_sel, ns_path);
                        let drag_item = msg0(
                            msg1(msg0(drag_item_cls, alloc_sel), init_writer_sel, ns_url),
                            autorelease_sel,
                        );
                        msg_set_dragging_frame(drag_item, set_frame_sel, drag_frame, icon);
                        let _ = msg1(items, add_obj_sel, drag_item);
                    }
                }
            }

            if msg0_usize(items, sel(c"count")) == 0 {
                return NativeDragOutcome::Cancelled;
            }
            let source = drag_source_singleton();
            if source.is_null() {
                return NativeDragOutcome::Unsupported;
            }
            mark_native_drag_started();
            let session = msg3(
                content_view,
                sel(c"beginDraggingSessionWithItems:event:source:"),
                items,
                event,
                source,
            );
            if session.is_null() {
                mark_native_drag_finished();
                NativeDragOutcome::Cancelled
            } else {
                NativeDragOutcome::Dropped
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(unsafe_code)]
mod linux_xdnd {
    use std::ffi::{CString, c_char, c_int, c_long, c_uchar, c_uint, c_ulong, c_void};
    use std::ptr::{null, null_mut};
    use std::sync::Once;
    use std::time::{Duration, Instant};

    use super::{
        ActiveNativeDragGuard, NativeDragData, NativeDragOutcome, encode_uri_list, is_http_url,
    };

    const RTLD_LAZY: c_int = 1;
    const RTLD_LOCAL: c_int = 0;

    const CURRENT_TIME: c_ulong = 0;
    const NONE: c_ulong = 0;
    const PROP_MODE_REPLACE: c_int = 0;
    const GRAB_MODE_ASYNC: c_int = 1;
    const BUTTON1_MASK: c_uint = 1 << 8;
    const BUTTON_PRESS_MASK: c_long = 1 << 2;
    const BUTTON_RELEASE_MASK: c_long = 1 << 3;
    const POINTER_MOTION_MASK: c_long = 1 << 6;
    const BUTTON_PRESS: c_int = 4;
    const BUTTON_RELEASE: c_int = 5;
    const MOTION_NOTIFY: c_int = 6;
    const SELECTION_REQUEST: c_int = 30;
    const SELECTION_NOTIFY: c_int = 31;
    const CLIENT_MESSAGE: c_int = 33;
    const ANY_PROPERTY_TYPE: c_ulong = 0;
    const XA_ATOM: c_ulong = 4;
    const XA_WINDOW: c_ulong = 33;

    type XErrorHandler = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;

    unsafe extern "C" fn x11_ignore_error(_dpy: *mut c_void, _err: *mut c_void) -> c_int {
        0
    }

    unsafe extern "C" {
        fn dlopen(filename: *const c_char, flags: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn dlclose(handle: *mut c_void) -> c_int;
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XClientMessageData {
        l: [c_long; 5],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XClientMessageEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        message_type: c_ulong,
        format: c_int,
        data: XClientMessageData,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XButtonEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        root: c_ulong,
        subwindow: c_ulong,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        button: c_uint,
        same_screen: c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XMotionEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        window: c_ulong,
        root: c_ulong,
        subwindow: c_ulong,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        is_hint: c_char,
        same_screen: c_int,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XSelectionRequestEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        owner: c_ulong,
        requestor: c_ulong,
        selection: c_ulong,
        target: c_ulong,
        property: c_ulong,
        time: c_ulong,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct XSelectionEvent {
        event_type: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut c_void,
        requestor: c_ulong,
        selection: c_ulong,
        target: c_ulong,
        property: c_ulong,
        time: c_ulong,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    union XEvent {
        event_type: c_int,
        button: XButtonEvent,
        motion: XMotionEvent,
        client: XClientMessageEvent,
        sel_req: XSelectionRequestEvent,
        sel_notify: XSelectionEvent,
        pad: [c_long; 24],
    }

    struct X11DragApi {
        lib: *mut c_void,
        open_display: unsafe extern "C" fn(*const c_char) -> *mut c_void,
        close_display: unsafe extern "C" fn(*mut c_void) -> c_int,
        set_error_handler: unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>,
        default_root_window: unsafe extern "C" fn(*mut c_void) -> c_ulong,
        intern_atom: unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong,
        create_simple_window: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_int,
            c_int,
            c_uint,
            c_uint,
            c_uint,
            c_ulong,
            c_ulong,
        ) -> c_ulong,
        destroy_window: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        set_selection_owner: unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong) -> c_int,
        grab_pointer: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_int,
            c_uint,
            c_int,
            c_int,
            c_ulong,
            c_ulong,
            c_ulong,
        ) -> c_int,
        ungrab_pointer: unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int,
        query_pointer: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            *mut c_ulong,
            *mut c_ulong,
            *mut c_int,
            *mut c_int,
            *mut c_int,
            *mut c_int,
            *mut c_uint,
        ) -> c_int,
        query_keymap: unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int,
        translate_coordinates: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_ulong,
            c_int,
            c_int,
            *mut c_int,
            *mut c_int,
            *mut c_ulong,
        ) -> c_int,
        get_window_property: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_ulong,
            c_long,
            c_long,
            c_int,
            c_ulong,
            *mut c_ulong,
            *mut c_int,
            *mut c_ulong,
            *mut c_ulong,
            *mut *mut c_uchar,
        ) -> c_int,
        change_property: unsafe extern "C" fn(
            *mut c_void,
            c_ulong,
            c_ulong,
            c_ulong,
            c_int,
            c_int,
            *const c_uchar,
            c_int,
        ) -> c_int,
        send_event: unsafe extern "C" fn(*mut c_void, c_ulong, c_int, c_long, *mut XEvent) -> c_int,
        pending: unsafe extern "C" fn(*mut c_void) -> c_int,
        next_event: unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int,
        flush: unsafe extern "C" fn(*mut c_void) -> c_int,
        free: unsafe extern "C" fn(*mut c_void) -> c_int,
        keysym_to_keycode: unsafe extern "C" fn(*mut c_void, c_ulong) -> u8,
    }

    impl Drop for X11DragApi {
        fn drop(&mut self) {
            if !self.lib.is_null() {
                // SAFETY: Paired with `dlopen("libX11.so.6")`.
                unsafe {
                    let _ = dlclose(self.lib);
                }
                self.lib = null_mut();
            }
        }
    }

    impl X11DragApi {
        fn load() -> Option<Self> {
            // SAFETY: Dynamically resolves standard libX11 symbols; returns `None` on pure Wayland without libX11.
            unsafe {
                let lib = dlopen(c"libX11.so.6".as_ptr(), RTLD_LAZY | RTLD_LOCAL);
                if lib.is_null() {
                    return None;
                }
                macro_rules! sym {
                    ($name:expr, $ty:ty) => {{
                        let ptr = dlsym(lib, $name.as_ptr());
                        if ptr.is_null() {
                            let _ = dlclose(lib);
                            return None;
                        }
                        std::mem::transmute::<*mut c_void, $ty>(ptr)
                    }};
                }
                let api = Self {
                    lib,
                    open_display: sym!(
                        c"XOpenDisplay",
                        unsafe extern "C" fn(*const c_char) -> *mut c_void
                    ),
                    close_display: sym!(
                        c"XCloseDisplay",
                        unsafe extern "C" fn(*mut c_void) -> c_int
                    ),
                    set_error_handler: sym!(
                        c"XSetErrorHandler",
                        unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>
                    ),
                    default_root_window: sym!(
                        c"XDefaultRootWindow",
                        unsafe extern "C" fn(*mut c_void) -> c_ulong
                    ),
                    intern_atom: sym!(
                        c"XInternAtom",
                        unsafe extern "C" fn(*mut c_void, *const c_char, c_int) -> c_ulong
                    ),
                    create_simple_window: sym!(
                        c"XCreateSimpleWindow",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_int,
                            c_uint,
                            c_uint,
                            c_uint,
                            c_ulong,
                            c_ulong,
                        ) -> c_ulong
                    ),
                    destroy_window: sym!(
                        c"XDestroyWindow",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    set_selection_owner: sym!(
                        c"XSetSelectionOwner",
                        unsafe extern "C" fn(*mut c_void, c_ulong, c_ulong, c_ulong) -> c_int
                    ),
                    grab_pointer: sym!(
                        c"XGrabPointer",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_uint,
                            c_int,
                            c_int,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                        ) -> c_int
                    ),
                    ungrab_pointer: sym!(
                        c"XUngrabPointer",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> c_int
                    ),
                    query_pointer: sym!(
                        c"XQueryPointer",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            *mut c_ulong,
                            *mut c_ulong,
                            *mut c_int,
                            *mut c_int,
                            *mut c_int,
                            *mut c_int,
                            *mut c_uint,
                        ) -> c_int
                    ),
                    query_keymap: sym!(
                        c"XQueryKeymap",
                        unsafe extern "C" fn(*mut c_void, *mut c_char) -> c_int
                    ),
                    translate_coordinates: sym!(
                        c"XTranslateCoordinates",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_ulong,
                            c_int,
                            c_int,
                            *mut c_int,
                            *mut c_int,
                            *mut c_ulong,
                        ) -> c_int
                    ),
                    get_window_property: sym!(
                        c"XGetWindowProperty",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_ulong,
                            c_long,
                            c_long,
                            c_int,
                            c_ulong,
                            *mut c_ulong,
                            *mut c_int,
                            *mut c_ulong,
                            *mut c_ulong,
                            *mut *mut c_uchar,
                        ) -> c_int
                    ),
                    change_property: sym!(
                        c"XChangeProperty",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_ulong,
                            c_ulong,
                            c_int,
                            c_int,
                            *const c_uchar,
                            c_int,
                        ) -> c_int
                    ),
                    send_event: sym!(
                        c"XSendEvent",
                        unsafe extern "C" fn(
                            *mut c_void,
                            c_ulong,
                            c_int,
                            c_long,
                            *mut XEvent,
                        ) -> c_int
                    ),
                    pending: sym!(c"XPending", unsafe extern "C" fn(*mut c_void) -> c_int),
                    next_event: sym!(
                        c"XNextEvent",
                        unsafe extern "C" fn(*mut c_void, *mut XEvent) -> c_int
                    ),
                    flush: sym!(c"XFlush", unsafe extern "C" fn(*mut c_void) -> c_int),
                    free: sym!(c"XFree", unsafe extern "C" fn(*mut c_void) -> c_int),
                    keysym_to_keycode: sym!(
                        c"XKeysymToKeycode",
                        unsafe extern "C" fn(*mut c_void, c_ulong) -> u8
                    ),
                };
                static INSTALL_ERR_HANDLER: Once = Once::new();
                INSTALL_ERR_HANDLER.call_once(|| {
                    let _ = (api.set_error_handler)(Some(x11_ignore_error));
                });
                Some(api)
            }
        }

        unsafe fn atom(&self, dpy: *mut c_void, name: &str) -> c_ulong {
            let Ok(cstr) = CString::new(name) else {
                return NONE;
            };
            // SAFETY: `dpy` is an open X11 Display connection.
            unsafe { (self.intern_atom)(dpy, cstr.as_ptr(), 0) }
        }

        unsafe fn read_single_long_prop(
            &self,
            dpy: *mut c_void,
            win: c_ulong,
            prop: c_ulong,
            req_type: c_ulong,
        ) -> Option<c_long> {
            let mut actual_type: c_ulong = 0;
            let mut actual_format: c_int = 0;
            let mut nitems: c_ulong = 0;
            let mut bytes_after: c_ulong = 0;
            let mut data: *mut c_uchar = null_mut();
            // SAFETY: Queries 1-item format-32 property on `win` and immediately frees Xlib buffer.
            let status = unsafe {
                (self.get_window_property)(
                    dpy,
                    win,
                    prop,
                    0,
                    1,
                    0,
                    req_type,
                    &mut actual_type,
                    &mut actual_format,
                    &mut nitems,
                    &mut bytes_after,
                    &mut data,
                )
            };
            if status != 0 || data.is_null() {
                return None;
            }
            let val = if nitems >= 1 && actual_format == 32 {
                // SAFETY: `actual_format == 32` stores 1 `c_long`; `read_unaligned` avoids alignment UB.
                Some(unsafe { std::ptr::read_unaligned(data.cast::<c_long>()) })
            } else {
                None
            };
            // SAFETY: `data` was allocated by `XGetWindowProperty`.
            unsafe {
                let _ = (self.free)(data.cast());
            }
            val
        }

        unsafe fn xdnd_aware_version(
            &self,
            dpy: *mut c_void,
            win: c_ulong,
            aware_atom: c_ulong,
        ) -> Option<c_long> {
            // SAFETY: Reads `XdndAware` property safely on `win`.
            unsafe {
                self.read_single_long_prop(dpy, win, aware_atom, ANY_PROPERTY_TYPE)
                    .filter(|&v| v >= 3)
            }
        }

        unsafe fn resolve_xdnd_proxy(
            &self,
            dpy: *mut c_void,
            win: c_ulong,
            proxy_atom: c_ulong,
        ) -> Option<c_ulong> {
            // SAFETY: Per XDND v5 spec, a proxy window must also point `XdndProxy` to itself.
            unsafe {
                let proxy = self.read_single_long_prop(dpy, win, proxy_atom, XA_WINDOW)? as c_ulong;
                if proxy == NONE {
                    return None;
                }
                let check =
                    self.read_single_long_prop(dpy, proxy, proxy_atom, XA_WINDOW)? as c_ulong;
                if check == proxy { Some(proxy) } else { None }
            }
        }

        unsafe fn find_xdnd_target(
            &self,
            dpy: *mut c_void,
            root: c_ulong,
            root_x: c_int,
            root_y: c_int,
            aware_atom: c_ulong,
            proxy_atom: c_ulong,
        ) -> Option<(c_ulong, c_long)> {
            let mut cur = root;
            let mut best: Option<(c_ulong, c_long)> = None;
            for _ in 0..16 {
                let mut dst_x = 0;
                let mut dst_y = 0;
                let mut child: c_ulong = 0;
                // SAFETY: Walks down the window tree under `(root_x, root_y)`.
                let ok = unsafe {
                    (self.translate_coordinates)(
                        dpy, root, cur, root_x, root_y, &mut dst_x, &mut dst_y, &mut child,
                    )
                };
                if ok == 0 || child == NONE {
                    break;
                }
                // SAFETY: Checks optional `XdndProxy` first, then `XdndAware` on target/proxy.
                unsafe {
                    let target = self
                        .resolve_xdnd_proxy(dpy, child, proxy_atom)
                        .unwrap_or(child);
                    if let Some(ver) = self.xdnd_aware_version(dpy, target, aware_atom) {
                        best = Some((target, ver.min(5)));
                    }
                }
                cur = child;
            }
            best
        }

        unsafe fn is_keycode_pressed(&self, dpy: *mut c_void, keycode: u8) -> bool {
            if keycode == 0 {
                return false;
            }
            let mut keymap = [0u8; 32];
            // SAFETY: `XQueryKeymap` writes 32 bytes into `keymap`.
            unsafe {
                let _ = (self.query_keymap)(dpy, keymap.as_mut_ptr().cast());
            }
            let byte_idx = (keycode / 8) as usize;
            let bit_mask = 1u8 << (keycode % 8);
            (keymap[byte_idx] & bit_mask) != 0
        }

        unsafe fn send_client_msg(
            &self,
            dpy: *mut c_void,
            target: c_ulong,
            msg_type: c_ulong,
            data: [c_long; 5],
        ) {
            let mut ev = XEvent {
                client: XClientMessageEvent {
                    event_type: CLIENT_MESSAGE,
                    serial: 0,
                    send_event: 1,
                    display: dpy,
                    window: target,
                    message_type: msg_type,
                    format: 32,
                    data: XClientMessageData { l: data },
                },
            };
            // SAFETY: Sends a fully initialized 32-bit `ClientMessage` to `target`.
            unsafe {
                let _ = (self.send_event)(dpy, target, 0, 0, &mut ev);
                let _ = (self.flush)(dpy);
            }
        }
    }

    pub(super) fn start_xdnd_drag(data: &NativeDragData) -> NativeDragOutcome {
        let (payload_bytes, uri_list_bytes, is_files) = match data {
            NativeDragData::Text(text) => {
                if text.is_empty() {
                    return NativeDragOutcome::Cancelled;
                }
                let trimmed = text.trim();
                let url_uri = is_http_url(trimmed).then(|| format!("{trimmed}\r\n").into_bytes());
                (text.as_bytes().to_vec(), url_uri, false)
            }
            NativeDragData::Files(paths) => {
                if paths.iter().all(|p| p.as_os_str().is_empty()) {
                    return NativeDragOutcome::Cancelled;
                }
                let encoded = encode_uri_list(paths);
                (encoded.clone(), Some(encoded), true)
            }
        };

        if std::env::var_os("DISPLAY").is_none() {
            return NativeDragOutcome::Unsupported;
        }
        let Some(x11) = X11DragApi::load() else {
            return NativeDragOutcome::Unsupported;
        };

        // SAFETY: Opens a private X11 connection for the synchronous XDND drag loop and cleans up
        // pointer grab, source window, and display connection before returning.
        unsafe {
            let dpy = (x11.open_display)(null());
            if dpy.is_null() {
                return NativeDragOutcome::Unsupported;
            }

            let root = (x11.default_root_window)(dpy);
            let mut qr_root: c_ulong = 0;
            let mut qr_child: c_ulong = 0;
            let mut rx = 0;
            let mut ry = 0;
            let mut wx = 0;
            let mut wy = 0;
            let mut mask: c_uint = 0;
            let ptr_ok = (x11.query_pointer)(
                dpy,
                root,
                &mut qr_root,
                &mut qr_child,
                &mut rx,
                &mut ry,
                &mut wx,
                &mut wy,
                &mut mask,
            );
            if ptr_ok == 0 || (mask & BUTTON1_MASK) == 0 {
                let _ = (x11.close_display)(dpy);
                return NativeDragOutcome::Cancelled;
            }

            let _drag_flag_guard = ActiveNativeDragGuard::enter();

            let xdnd_aware = x11.atom(dpy, "XdndAware");
            let xdnd_proxy = x11.atom(dpy, "XdndProxy");
            let xdnd_selection = x11.atom(dpy, "XdndSelection");
            let xdnd_enter = x11.atom(dpy, "XdndEnter");
            let xdnd_type_list = x11.atom(dpy, "XdndTypeList");
            let xdnd_position = x11.atom(dpy, "XdndPosition");
            let xdnd_status = x11.atom(dpy, "XdndStatus");
            let xdnd_leave = x11.atom(dpy, "XdndLeave");
            let xdnd_drop = x11.atom(dpy, "XdndDrop");
            let xdnd_finished = x11.atom(dpy, "XdndFinished");
            let xdnd_action_copy = x11.atom(dpy, "XdndActionCopy");
            let targets_atom = x11.atom(dpy, "TARGETS");
            let uri_list_atom = x11.atom(dpy, "text/uri-list");

            let mime_atoms: Vec<c_ulong> = if is_files {
                vec![uri_list_atom]
            } else {
                let mut atoms = vec![
                    x11.atom(dpy, "UTF8_STRING"),
                    x11.atom(dpy, "text/plain;charset=utf-8"),
                    x11.atom(dpy, "text/plain;charset=UTF-8"),
                    x11.atom(dpy, "text/plain"),
                    x11.atom(dpy, "STRING"),
                ];
                if uri_list_bytes.is_some() {
                    atoms.push(uri_list_atom);
                }
                atoms
            };

            let src_win = (x11.create_simple_window)(dpy, root, -10, -10, 1, 1, 0, 0, 0);
            if src_win == NONE {
                let _ = (x11.close_display)(dpy);
                return NativeDragOutcome::Unsupported;
            }

            let _ = (x11.change_property)(
                dpy,
                src_win,
                xdnd_type_list,
                XA_ATOM,
                32,
                PROP_MODE_REPLACE,
                mime_atoms.as_ptr().cast(),
                mime_atoms.len() as c_int,
            );
            let _ = (x11.set_selection_owner)(dpy, xdnd_selection, src_win, CURRENT_TIME);
            let grab_status = (x11.grab_pointer)(
                dpy,
                root,
                0,
                (BUTTON_PRESS_MASK | BUTTON_RELEASE_MASK | POINTER_MOTION_MASK) as c_uint,
                GRAB_MODE_ASYNC,
                GRAB_MODE_ASYNC,
                NONE,
                NONE,
                CURRENT_TIME,
            );
            if grab_status != 0 {
                let _ = (x11.destroy_window)(dpy, src_win);
                let _ = (x11.close_display)(dpy);
                return NativeDragOutcome::Cancelled;
            }

            let esc_keycode = (x11.keysym_to_keycode)(dpy, 0xFF1B);
            let mut current_target: Option<(c_ulong, c_long)> = None;
            let mut target_accepts = false;
            let mut drop_sent_at: Option<Instant> = None;
            let mut last_event_time: c_ulong = CURRENT_TIME;
            let mut outcome = NativeDragOutcome::Cancelled;
            let loop_started = Instant::now();

            let update_target_and_position =
                |mx: c_int,
                 my: c_int,
                 event_time: c_ulong,
                 current_target: &mut Option<(c_ulong, c_long)>,
                 target_accepts: &mut bool| {
                    let next_target =
                        x11.find_xdnd_target(dpy, root, mx, my, xdnd_aware, xdnd_proxy);
                    if next_target.map(|t| t.0) != current_target.map(|t| t.0) {
                        if let Some((prev_win, _)) = *current_target {
                            x11.send_client_msg(
                                dpy,
                                prev_win,
                                xdnd_leave,
                                [src_win as c_long, 0, 0, 0, 0],
                            );
                        }
                        *current_target = next_target;
                        *target_accepts = false;
                        if let Some((new_win, ver)) = *current_target {
                            let has_more: c_long = if mime_atoms.len() > 3 { 1 } else { 0 };
                            let flags = ((ver & 0xFF) << 24) | has_more;
                            x11.send_client_msg(
                                dpy,
                                new_win,
                                xdnd_enter,
                                [
                                    src_win as c_long,
                                    flags,
                                    mime_atoms.first().copied().unwrap_or(0) as c_long,
                                    mime_atoms.get(1).copied().unwrap_or(0) as c_long,
                                    mime_atoms.get(2).copied().unwrap_or(0) as c_long,
                                ],
                            );
                        }
                    }
                    if let Some((target_win, _)) = *current_target {
                        let packed_xy =
                            (((mx as u32 & 0xFFFF) << 16) | (my as u32 & 0xFFFF)) as c_long;
                        x11.send_client_msg(
                            dpy,
                            target_win,
                            xdnd_position,
                            [
                                src_win as c_long,
                                0,
                                packed_xy,
                                event_time as c_long,
                                xdnd_action_copy as c_long,
                            ],
                        );
                    }
                };

            // Seed initial target immediately so releasing without additional motion still drops.
            update_target_and_position(
                rx,
                ry,
                CURRENT_TIME,
                &mut current_target,
                &mut target_accepts,
            );

            let handle_selection_request = |req: XSelectionRequestEvent| {
                let prop = if req.property == NONE {
                    req.target
                } else {
                    req.property
                };
                let mut reply_prop = NONE;
                if req.target == targets_atom {
                    let mut supported = vec![targets_atom];
                    supported.extend_from_slice(&mime_atoms);
                    let _ = (x11.change_property)(
                        dpy,
                        req.requestor,
                        prop,
                        XA_ATOM,
                        32,
                        PROP_MODE_REPLACE,
                        supported.as_ptr().cast(),
                        supported.len() as c_int,
                    );
                    reply_prop = prop;
                } else if req.target == uri_list_atom
                    && let Some(uri_bytes) = uri_list_bytes.as_ref()
                {
                    let _ = (x11.change_property)(
                        dpy,
                        req.requestor,
                        prop,
                        req.target,
                        8,
                        PROP_MODE_REPLACE,
                        uri_bytes.as_ptr(),
                        uri_bytes.len() as c_int,
                    );
                    reply_prop = prop;
                } else if mime_atoms.contains(&req.target) {
                    let _ = (x11.change_property)(
                        dpy,
                        req.requestor,
                        prop,
                        req.target,
                        8,
                        PROP_MODE_REPLACE,
                        payload_bytes.as_ptr(),
                        payload_bytes.len() as c_int,
                    );
                    reply_prop = prop;
                }
                let mut notify = XEvent {
                    sel_notify: XSelectionEvent {
                        event_type: SELECTION_NOTIFY,
                        serial: 0,
                        send_event: 1,
                        display: dpy,
                        requestor: req.requestor,
                        selection: req.selection,
                        target: req.target,
                        property: reply_prop,
                        time: req.time,
                    },
                };
                let _ = (x11.send_event)(dpy, req.requestor, 0, 0, &mut notify);
                let _ = (x11.flush)(dpy);
            };

            loop {
                if loop_started.elapsed() > Duration::from_secs(60) {
                    break;
                }
                if let Some(sent_at) = drop_sent_at
                    && sent_at.elapsed() > Duration::from_millis(800)
                {
                    break;
                }

                if (x11.pending)(dpy) == 0 {
                    if drop_sent_at.is_none() {
                        // Poll `Esc` via `XQueryKeymap` without stealing global keyboard grab.
                        if x11.is_keycode_pressed(dpy, esc_keycode) {
                            if let Some((target_win, _)) = current_target {
                                x11.send_client_msg(
                                    dpy,
                                    target_win,
                                    xdnd_leave,
                                    [src_win as c_long, 0, 0, 0, 0],
                                );
                            }
                            outcome = NativeDragOutcome::Cancelled;
                            break;
                        }
                        // Safety fallback if a WM drops `ButtonRelease`: verify left button is still held.
                        let mut pmask: c_uint = 0;
                        let ok = (x11.query_pointer)(
                            dpy,
                            root,
                            &mut qr_root,
                            &mut qr_child,
                            &mut rx,
                            &mut ry,
                            &mut wx,
                            &mut wy,
                            &mut pmask,
                        );
                        if ok != 0 && (pmask & BUTTON1_MASK) == 0 {
                            let _ = (x11.ungrab_pointer)(dpy, CURRENT_TIME);
                            if let Some((target_win, _)) = current_target {
                                if target_accepts {
                                    x11.send_client_msg(
                                        dpy,
                                        target_win,
                                        xdnd_drop,
                                        [src_win as c_long, 0, last_event_time as c_long, 0, 0],
                                    );
                                    drop_sent_at = Some(Instant::now());
                                    outcome = NativeDragOutcome::Dropped;
                                } else {
                                    x11.send_client_msg(
                                        dpy,
                                        target_win,
                                        xdnd_leave,
                                        [src_win as c_long, 0, 0, 0, 0],
                                    );
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(4));
                    continue;
                }

                let mut ev = std::mem::zeroed::<XEvent>();
                let _ = (x11.next_event)(dpy, &mut ev);
                match ev.event_type {
                    MOTION_NOTIFY if drop_sent_at.is_none() => {
                        last_event_time = ev.motion.time;
                        update_target_and_position(
                            ev.motion.x_root,
                            ev.motion.y_root,
                            ev.motion.time,
                            &mut current_target,
                            &mut target_accepts,
                        );
                    }
                    BUTTON_PRESS if drop_sent_at.is_none() && ev.button.button == 3 => {
                        if let Some((target_win, _)) = current_target {
                            x11.send_client_msg(
                                dpy,
                                target_win,
                                xdnd_leave,
                                [src_win as c_long, 0, 0, 0, 0],
                            );
                        }
                        outcome = NativeDragOutcome::Cancelled;
                        break;
                    }
                    BUTTON_RELEASE if drop_sent_at.is_none() && ev.button.button == 1 => {
                        let drop_ts = if ev.button.time != NONE {
                            ev.button.time
                        } else {
                            last_event_time
                        };
                        let _ = (x11.ungrab_pointer)(dpy, CURRENT_TIME);
                        if let Some((target_win, _)) = current_target {
                            if target_accepts {
                                x11.send_client_msg(
                                    dpy,
                                    target_win,
                                    xdnd_drop,
                                    [src_win as c_long, 0, drop_ts as c_long, 0, 0],
                                );
                                drop_sent_at = Some(Instant::now());
                                outcome = NativeDragOutcome::Dropped;
                            } else {
                                x11.send_client_msg(
                                    dpy,
                                    target_win,
                                    xdnd_leave,
                                    [src_win as c_long, 0, 0, 0, 0],
                                );
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                    CLIENT_MESSAGE => {
                        if ev.client.message_type == xdnd_status {
                            target_accepts = (ev.client.data.l[1] & 1) != 0;
                        } else if ev.client.message_type == xdnd_finished {
                            if (ev.client.data.l[1] & 1) != 0 || drop_sent_at.is_some() {
                                outcome = NativeDragOutcome::Dropped;
                            }
                            break;
                        }
                    }
                    SELECTION_REQUEST => {
                        handle_selection_request(ev.sel_req);
                    }
                    _ => {}
                }
            }

            let _ = (x11.ungrab_pointer)(dpy, CURRENT_TIME);
            let _ = (x11.destroy_window)(dpy, src_win);
            let _ = (x11.close_display)(dpy);
            outcome
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_utf16_le(bytes: &[u8]) -> Vec<u16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect()
    }

    #[test]
    fn encode_unicode_text_appends_utf16le_nul_terminator() {
        let bytes = encode_unicode_text("Hi 中文🚀");
        let units = decode_utf16_le(&bytes);
        assert_eq!(units.last().copied(), Some(0));
        let decoded = String::from_utf16_lossy(&units[..units.len() - 1]);
        assert_eq!(decoded, "Hi 中文🚀");

        let stripped = decode_utf16_le(&encode_unicode_text("a\0b"));
        assert_eq!(stripped, vec![u16::from(b'a'), u16::from(b'b'), 0]);

        assert_eq!(encode_unicode_text(""), vec![0, 0]);
    }

    #[test]
    fn native_drag_active_flag_tracks_start_and_finish() {
        mark_native_drag_finished();
        assert!(!is_native_drag_active());
        mark_native_drag_started();
        assert!(is_native_drag_active());
        mark_native_drag_finished();
        assert!(!is_native_drag_active());
    }

    #[test]
    fn encode_uri_list_percent_encodes_spaces_and_unicode_paths() {
        let paths = vec![
            PathBuf::from("/home/user/my screenshot.png"),
            PathBuf::from("/tmp/文档#1.txt"),
        ];
        let encoded = String::from_utf8_lossy(&encode_uri_list(&paths)).into_owned();
        assert_eq!(
            encoded,
            "file:///home/user/my%20screenshot.png\r\nfile:///tmp/%E6%96%87%E6%A1%A3%231.txt\r\n"
        );
        assert!(encode_uri_list(&[]).is_empty());
    }

    #[test]
    fn detects_single_line_http_and_https_urls() {
        assert!(is_http_url("https://github.com/GXSZone/ClipboardX"));
        assert!(is_http_url("  http://localhost:8080/test?q=1  "));
        assert!(!is_http_url("https://example.com two words"));
        assert!(!is_http_url("ftp://example.com"));
        assert!(!is_http_url("https://"));
        assert!(!is_http_url(""));
    }

    #[test]
    fn encode_drop_files_builds_valid_wide_dropfiles_header_and_double_nul_list() {
        let paths = vec![
            PathBuf::from(r"C:\Temp\first.png"),
            PathBuf::from(r"D:\文档\second file.txt"),
        ];
        let bytes = encode_drop_files(&paths);
        assert!(bytes.len() > DROPFILES_HEADER_BYTES);

        // Verify 20-byte DROPFILES header fields.
        let p_files = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let f_wide = i32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        assert_eq!(p_files, DROPFILES_HEADER_BYTES as u32);
        assert_eq!(f_wide, 1);

        // Verify NUL-separated UTF-16LE paths + double-NUL ending.
        let payload_units = decode_utf16_le(&bytes[DROPFILES_HEADER_BYTES..]);
        let len = payload_units.len();
        assert!(len >= 2);
        assert_eq!(payload_units[len - 2], 0);
        assert_eq!(payload_units[len - 1], 0);

        let parts: Vec<String> = payload_units[..len - 1]
            .split(|&u| u == 0)
            .filter(|seg| !seg.is_empty())
            .map(String::from_utf16_lossy)
            .collect();
        assert_eq!(
            parts,
            vec![
                r"C:\Temp\first.png".to_owned(),
                r"D:\文档\second file.txt".to_owned(),
            ]
        );
    }

    #[test]
    fn encode_drop_files_handles_empty_list_with_double_nul() {
        let bytes = encode_drop_files(&[]);
        assert_eq!(bytes.len(), DROPFILES_HEADER_BYTES + 4);
        assert_eq!(&bytes[DROPFILES_HEADER_BYTES..], &[0, 0, 0, 0]);
    }

    #[test]
    fn start_native_drag_cancels_cleanly_for_empty_payloads() {
        assert_eq!(
            start_native_drag(&NativeDragData::Text(String::new())),
            NativeDragOutcome::Cancelled
        );
        assert_eq!(
            start_native_drag(&NativeDragData::Files(Vec::new())),
            NativeDragOutcome::Cancelled
        );
    }

    #[test]
    fn temp_drag_png_write_and_cleanup_removes_only_stale_png_files() {
        let unique_dir = std::env::temp_dir().join(format!(
            "clipboardx-drag-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));

        let png_res = write_temp_drag_png_in(&unique_dir, b"\x89PNG\r\n\x1a\n", "../shot 01?");
        assert!(png_res.is_ok());
        if let Ok(png_path) = png_res {
            assert!(png_path.exists());
            assert_eq!(png_path.parent(), Some(unique_dir.as_path()));
            let name = png_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            assert!(name.starts_with("shot01-"));
            assert!(name.ends_with(".png"));

            let keep_txt = unique_dir.join("keep.txt");
            assert!(std::fs::write(&keep_txt, b"keep").is_ok());

            // Fresh PNG must not be removed when max_age is 1 hour.
            assert_eq!(
                cleanup_temp_drag_dir_older_than(&unique_dir, Duration::from_secs(3600)),
                0
            );
            assert!(png_path.exists());
            assert!(keep_txt.exists());

            // With max_age == 0, stale PNG is removed while non-PNG files remain intact.
            assert_eq!(
                cleanup_temp_drag_dir_older_than(&unique_dir, Duration::ZERO),
                1
            );
            assert!(!png_path.exists());
            assert!(keep_txt.exists());
        }

        let _ = std::fs::remove_dir_all(&unique_dir);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_com_data_object_and_drop_source_satisfy_ole_contract() {
        windows_ole::test_helpers::verify_com_data_object_and_drop_source_roundtrip();
    }
}
