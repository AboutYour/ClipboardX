//! Native OS drag-out bridge (Windows OLE `DoDragDrop` with `CF_UNICODETEXT` and `CF_HDROP`).
//!
//! Pure data encoding (`encode_unicode_text`, `encode_drop_files`) and temporary PNG drag export
//! cleanup utilities are safe cross-platform Rust. All Win32 COM / OLE `unsafe` code is strictly
//! isolated inside `mod windows_ole` with explicit `// SAFETY:` invariants.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

/// Encodes UTF-8 text into a NUL-terminated UTF-16LE byte buffer suitable for `CF_UNICODETEXT`.
pub fn encode_unicode_text(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len().saturating_mul(2).saturating_add(2));
    for unit in text.encode_utf16() {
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

/// Initiates an OS-native drag-and-drop operation carrying `data` to external applications.
pub fn start_native_drag(data: &NativeDragData) -> NativeDragOutcome {
    #[cfg(target_os = "windows")]
    {
        windows_ole::start_ole_drag(data)
    }
    #[cfg(not(target_os = "windows"))]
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
    use std::sync::atomic::{AtomicU32, Ordering, fence};

    use windows::Win32::Foundation::GlobalFree;
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    use super::{NativeDragData, NativeDragOutcome, encode_drop_files, encode_unicode_text};

    type Hresult = i32;

    const S_OK: Hresult = 0;
    const S_FALSE: Hresult = 1;
    const E_NOTIMPL: Hresult = 0x8000_4001u32 as i32;
    const E_NOINTERFACE: Hresult = 0x8000_4002u32 as i32;
    const E_POINTER: Hresult = 0x8000_4003u32 as i32;
    const E_INVALIDARG: Hresult = 0x8007_0057u32 as i32;
    const E_OUTOFMEMORY: Hresult = 0x8007_000Eu32 as i32;
    const DV_E_FORMATETC: Hresult = 0x8004_0064u32 as i32;
    const DV_E_LINDEX: Hresult = 0x8004_0068u32 as i32;
    const DV_E_TYMED: Hresult = 0x8004_0069u32 as i32;
    const DV_E_DVASPECT: Hresult = 0x8004_006Bu32 as i32;
    const OLE_E_ADVISENOTSUPPORTED: Hresult = 0x8004_0003u32 as i32;
    const DATA_S_SAMEFORMATETC: Hresult = 0x0004_0130;
    const DRAGDROP_S_DROP: Hresult = 0x0004_0100;
    const DRAGDROP_S_CANCEL: Hresult = 0x0004_0101;
    const DRAGDROP_S_USEDEFAULTCURSORS: Hresult = 0x0004_0102;

    const CF_UNICODETEXT: u16 = 13;
    const CF_HDROP: u16 = 15;
    const DVASPECT_CONTENT: u32 = 1;
    const TYMED_HGLOBAL: u32 = 1;
    const DATADIR_GET: u32 = 1;
    const DROPEFFECT_COPY: u32 = 1;
    const MK_LBUTTON: u32 = 0x0001;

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
        fn DoDragDrop(
            p_data_obj: *mut c_void,
            p_drop_source: *mut c_void,
            dw_ok_effects: u32,
            pdw_effect: *mut u32,
        ) -> Hresult;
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
        if escape_pressed != 0 {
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
        format: FormatEtc,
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
        fn new_raw(cf_format: u16, start_index: u32) -> *mut Self {
            Box::into_raw(Box::new(Self {
                vtable: &ENUM_FORMAT_ETC_VTABLE,
                ref_count: AtomicU32::new(1),
                format: FormatEtc {
                    cf_format,
                    ptd: null_mut(),
                    dw_aspect: DVASPECT_CONTENT,
                    lindex: -1,
                    tymed: TYMED_HGLOBAL,
                },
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
        let mut fetched = 0u32;
        if celt > 0
            && obj
                .index
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
        {
            // SAFETY: `rgelt` is non-null and can hold at least `celt >= 1` `FormatEtc` items.
            unsafe {
                *rgelt = obj.format;
            }
            fetched = 1;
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
        let prev = obj.index.load(Ordering::Acquire);
        let next = prev.saturating_add(celt).min(1);
        obj.index.store(next, Ordering::Release);
        if prev.saturating_add(celt) <= 1 {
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
        let cloned =
            FormatEtcEnumerator::new_raw(obj.format.cf_format, obj.index.load(Ordering::Acquire));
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
        cf_format: u16,
        payload: Vec<u8>,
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
        pub(super) fn new_raw(cf_format: u16, payload: Vec<u8>) -> *mut Self {
            Box::into_raw(Box::new(Self {
                vtable: &DATA_OBJECT_VTABLE,
                ref_count: AtomicU32::new(1),
                cf_format,
                payload,
            }))
        }

        fn validate_format(&self, fmt: &FormatEtc) -> Hresult {
            if fmt.cf_format != self.cf_format {
                return DV_E_FORMATETC;
            }
            if fmt.dw_aspect != DVASPECT_CONTENT && fmt.dw_aspect != 0 {
                return DV_E_DVASPECT;
            }
            if fmt.lindex != -1 {
                return DV_E_LINDEX;
            }
            if (fmt.tymed & TYMED_HGLOBAL) == 0 {
                return DV_E_TYMED;
            }
            S_OK
        }
    }

    fn alloc_hglobal_copy(bytes: &[u8]) -> Result<*mut c_void, Hresult> {
        let alloc_size = bytes.len().max(1);
        // SAFETY: `GlobalAlloc(GMEM_MOVEABLE, alloc_size)` allocates a Win32 movable global block
        // suitable for transferring ownership inside `STGMEDIUM::hGlobal`.
        let hglobal =
            unsafe { GlobalAlloc(GMEM_MOVEABLE, alloc_size) }.map_err(|_| E_OUTOFMEMORY)?;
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
        let status = obj.validate_format(fmt);
        if status != S_OK {
            return status;
        }
        match alloc_hglobal_copy(&obj.payload) {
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
        _this: *mut c_void,
        _pformatetc: *const FormatEtc,
        _pmedium: *mut StgMedium,
    ) -> Hresult {
        E_NOTIMPL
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
        obj.validate_format(fmt)
    }

    unsafe extern "system" fn data_obj_get_canonical_format_etc(
        _this: *mut c_void,
        _pformatetc_in: *const FormatEtc,
        pformatetc_out: *mut FormatEtc,
    ) -> Hresult {
        if pformatetc_out.is_null() {
            return E_POINTER;
        }
        // SAFETY: `pformatetc_out` was checked non-null.
        unsafe {
            (*pformatetc_out).ptd = null_mut();
        }
        DATA_S_SAMEFORMATETC
    }

    unsafe extern "system" fn data_obj_set_data(
        _this: *mut c_void,
        _pformatetc: *const FormatEtc,
        _pmedium: *const StgMedium,
        _frelease: i32,
    ) -> Hresult {
        E_NOTIMPL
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
        let enumerator = FormatEtcEnumerator::new_raw(obj.cf_format, 0);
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

    pub(super) fn start_ole_drag(data: &NativeDragData) -> NativeDragOutcome {
        let (cf_format, payload) = match data {
            NativeDragData::Text(text) => {
                if text.is_empty() {
                    return NativeDragOutcome::Cancelled;
                }
                (CF_UNICODETEXT, encode_unicode_text(text))
            }
            NativeDragData::Files(paths) => {
                if paths.iter().all(|p| p.as_os_str().is_empty()) {
                    return NativeDragOutcome::Cancelled;
                }
                (CF_HDROP, encode_drop_files(paths))
            }
        };

        let Some(_ole_guard) = OleInitGuard::enter() else {
            return NativeDragOutcome::Unsupported;
        };

        let data_obj = ComHandle {
            ptr: DragDataObject::new_raw(cf_format, payload).cast(),
            release_fn: data_obj_release,
        };
        let drop_source = ComHandle {
            ptr: SimpleDropSource::new_raw().cast(),
            release_fn: drop_source_release,
        };

        let mut effect = 0u32;
        // SAFETY: Both `data_obj.ptr` (`IDataObject`) and `drop_source.ptr` (`IDropSource`) are
        // valid refcounted COM interfaces alive across `DoDragDrop`; OLE is initialized by `_ole_guard`.
        let hr = unsafe { DoDragDrop(data_obj.ptr, drop_source.ptr, DROPEFFECT_COPY, &mut effect) };

        if hr == DRAGDROP_S_DROP && effect != 0 {
            NativeDragOutcome::Dropped
        } else if hr == DRAGDROP_S_CANCEL || hr == DRAGDROP_S_DROP {
            NativeDragOutcome::Cancelled
        } else {
            NativeDragOutcome::Unsupported
        }
    }

    #[cfg(test)]
    pub(super) mod test_helpers {
        use windows::Win32::Foundation::HGLOBAL;

        use super::*;

        pub(crate) fn verify_com_data_object_and_drop_source_roundtrip() {
            let encoded = encode_unicode_text("ClipboardX 拖出");
            let data_ptr =
                DragDataObject::new_raw(CF_UNICODETEXT, encoded.clone()).cast::<c_void>();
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

                let drop_vtbl = &*(*(drop_ptr as *const *const DropSourceVTable));
                assert_eq!(
                    (drop_vtbl.query_continue_drag)(drop_ptr, 1, MK_LBUTTON),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_utf16_le(bytes: &[u8]) -> Vec<u16> {
        bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect()
    }

    #[test]
    fn encode_unicode_text_appends_utf16le_nul_terminator() {
        let bytes = encode_unicode_text("Hi 中文🚀");
        let units = decode_utf16_le(&bytes);
        assert_eq!(units.last().copied(), Some(0));
        let decoded = String::from_utf16_lossy(&units[..units.len() - 1]);
        assert_eq!(decoded, "Hi 中文🚀");

        assert_eq!(encode_unicode_text(""), vec![0, 0]);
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
            if cfg!(target_os = "windows") {
                NativeDragOutcome::Cancelled
            } else {
                NativeDragOutcome::Unsupported
            }
        );
        assert_eq!(
            start_native_drag(&NativeDragData::Files(Vec::new())),
            if cfg!(target_os = "windows") {
                NativeDragOutcome::Cancelled
            } else {
                NativeDragOutcome::Unsupported
            }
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
