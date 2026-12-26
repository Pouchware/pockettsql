//! Process-wide shared read-only `mmap` SQLite VFS (`xFetch` / `xUnfetch`).
//!
//! By default, SQLite creates one independent `mmap()` VMA per `Connection` when
//! `PRAGMA mmap_size > 0`. On Linux, `/proc/<pid>/status` `RssFile` (`MM_FILEPAGES`)
//! accounts faulted pages per VMA, multiplying reported file RSS by the number of
//! open connections (e.g. 8–64× DB size) and fragmenting dTLB entries.
//!
//! This VFS shim forwards all file I/O, locking, and WAL `-shm` operations to the
//! default OS VFS while serving `xFetch` pointers from a single shared
//! `Arc<SharedReadOnlyMmap>` per `(st_dev, st_ino)`. Active mappings are never
//! `munmap`'d while any connection holds unfetched `xFetch` pointers (`retired_maps`
//! stays pinned until `active_fetches == 0`), and mappings are reclaimed automatically
//! when the last connection closes or the file is truncated/evicted.

#[cfg(unix)]
use std::alloc::{Layout, alloc_zeroed, dealloc};
#[cfg(unix)]
use std::collections::HashMap;
#[cfg(unix)]
use std::ffi::{CStr, c_char, c_int, c_void};
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
#[cfg(unix)]
use std::ptr;
#[cfg(unix)]
use std::sync::{Arc, Once, OnceLock};

#[cfg(unix)]
use parking_lot::RwLock;
#[cfg(unix)]
use rusqlite::ffi;

pub const SHARED_MMAP_VFS_NAME: &str = "pockettsql_shared_mmap";

#[inline]
pub const fn is_available() -> bool {
    cfg!(unix)
}

#[cfg(unix)]
pub struct SharedReadOnlyMmap {
    ptr: *mut c_void,
    len: usize,
    dev: u64,
    ino: u64,
}

#[cfg(unix)]
unsafe impl Send for SharedReadOnlyMmap {}
#[cfg(unix)]
unsafe impl Sync for SharedReadOnlyMmap {}

#[cfg(unix)]
impl SharedReadOnlyMmap {
    /// Map `len` bytes of `file` read-only with `MAP_SHARED` without inserting
    /// into the global registry (ideal for transient `-shm` or `-wal` scans).
    pub fn map_file_uncached(file: &File) -> Option<Self> {
        let meta = file.metadata().ok()?;
        let len = usize::try_from(meta.len()).ok()?;
        Self::map_fd(file.as_raw_fd(), len, meta.dev(), meta.ino())
    }

    fn map_fd(fd: std::os::unix::io::RawFd, len: usize, dev: u64, ino: u64) -> Option<Self> {
        unsafe extern "C" {
            fn mmap(
                addr: *mut c_void,
                len: usize,
                prot: c_int,
                flags: c_int,
                fd: c_int,
                offset: i64,
            ) -> *mut c_void;
        }
        if len == 0 {
            return None;
        }
        const PROT_READ: c_int = 1;
        const MAP_SHARED: c_int = 1;
        let ptr = unsafe { mmap(ptr::null_mut(), len, PROT_READ, MAP_SHARED, fd, 0) };
        if ptr.is_null() || ptr == (!0usize as *mut c_void) {
            return None;
        }
        Some(Self { ptr, len, dev, ino })
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn dev_ino(&self) -> (u64, u64) {
        (self.dev, self.ino)
    }
}

#[cfg(unix)]
impl Drop for SharedReadOnlyMmap {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn munmap(addr: *mut c_void, len: usize) -> c_int;
        }
        unsafe {
            let _ = munmap(self.ptr, self.len);
        }
    }
}

#[cfg(unix)]
type SharedRegistry = RwLock<HashMap<(u64, u64), Arc<SharedReadOnlyMmap>>>;

#[cfg(unix)]
fn registry() -> &'static SharedRegistry {
    static REG: OnceLock<SharedRegistry> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Obtain or create a shared read-only mapping for `path` (reusing the same
/// process-wide VMA served to SQLite `xFetch` connections).
#[cfg(unix)]
pub fn get_or_map_shared(path: &Path) -> Option<Arc<SharedReadOnlyMmap>> {
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    let len = usize::try_from(meta.len()).ok()?;
    if len == 0 {
        return None;
    }
    let key = (meta.dev(), meta.ino());
    get_or_map_for_range(path, key, len, len)
}

#[cfg(unix)]
fn get_or_map_for_range(
    path: &Path,
    key: (u64, u64),
    needed_end: usize,
    target_len: usize,
) -> Option<Arc<SharedReadOnlyMmap>> {
    if target_len == 0 || needed_end > target_len {
        return None;
    }
    {
        let r = registry().read();
        if let Some(existing) = r.get(&key)
            && existing.len >= needed_end
            && existing.len <= target_len
        {
            return Some(Arc::clone(existing));
        }
    }
    let file = File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if (meta.dev(), meta.ino()) != key {
        return None;
    }
    let actual_len = usize::try_from(meta.len()).ok()?;
    let map_len = target_len.min(actual_len);
    if map_len < needed_end || map_len == 0 {
        return None;
    }
    let mapped = Arc::new(SharedReadOnlyMmap::map_fd(
        file.as_raw_fd(),
        map_len,
        key.0,
        key.1,
    )?);
    let mut w = registry().write();
    if let Some(existing) = w.get(&key)
        && existing.len >= map_len
        && existing.len <= actual_len
    {
        return Some(Arc::clone(existing));
    }
    w.insert(key, Arc::clone(&mapped));
    Some(mapped)
}

/// Number of distinct file mappings currently cached in the global registry.
#[cfg(unix)]
pub fn active_shared_mapping_count() -> usize {
    registry().read().len()
}

/// Remove any cached shared mapping for `path` (e.g. before dropping/replacing a DB).
/// Connections with live `xFetch` pointers keep their own `Arc` alive until unfetch/close.
pub fn evict_path(path: &Path) {
    #[cfg(unix)]
    {
        if let Ok(meta) = std::fs::metadata(path) {
            registry().write().remove(&(meta.dev(), meta.ino()));
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

#[cfg(unix)]
fn evict_key(key: (u64, u64)) {
    if key != (0, 0) {
        registry().write().remove(&key);
    }
}

#[cfg(unix)]
fn prune_key_if_unshared(key: (u64, u64)) {
    if key == (0, 0) {
        return;
    }
    let mut w = registry().write();
    if let Some(entry) = w.get(&key)
        && Arc::strong_count(entry) == 1
    {
        w.remove(&key);
    }
}

#[cfg(unix)]
struct SharedFileState {
    path: PathBuf,
    key: (u64, u64),
    current_map: Option<Arc<SharedReadOnlyMmap>>,
    retired_maps: Vec<Arc<SharedReadOnlyMmap>>,
    active_fetches: usize,
}

#[cfg(unix)]
#[repr(C)]
struct SharedMmapFile {
    base: ffi::sqlite3_file,
    inner: *mut ffi::sqlite3_file,
    inner_sz: usize,
    is_main_db: bool,
    mmap_limit: i64,
    state: *mut SharedFileState,
}

#[cfg(unix)]
static REGISTER_ONCE: Once = Once::new();
#[cfg(unix)]
static SHARED_VFS_NAME_C: &[u8] = b"pockettsql_shared_mmap\0";

#[cfg(unix)]
static SHARED_IO_METHODS_V3: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 3,
    xClose: Some(sm_close),
    xRead: Some(sm_read),
    xWrite: Some(sm_write),
    xTruncate: Some(sm_truncate),
    xSync: Some(sm_sync),
    xFileSize: Some(sm_file_size),
    xLock: Some(sm_lock),
    xUnlock: Some(sm_unlock),
    xCheckReservedLock: Some(sm_check_reserved_lock),
    xFileControl: Some(sm_file_control),
    xSectorSize: Some(sm_sector_size),
    xDeviceCharacteristics: Some(sm_device_characteristics),
    xShmMap: Some(sm_shm_map),
    xShmLock: Some(sm_shm_lock),
    xShmBarrier: Some(sm_shm_barrier),
    xShmUnmap: Some(sm_shm_unmap),
    xFetch: Some(sm_fetch),
    xUnfetch: Some(sm_unfetch),
};

#[cfg(unix)]
static SHARED_IO_METHODS_V2: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 2,
    xClose: Some(sm_close),
    xRead: Some(sm_read),
    xWrite: Some(sm_write),
    xTruncate: Some(sm_truncate),
    xSync: Some(sm_sync),
    xFileSize: Some(sm_file_size),
    xLock: Some(sm_lock),
    xUnlock: Some(sm_unlock),
    xCheckReservedLock: Some(sm_check_reserved_lock),
    xFileControl: Some(sm_file_control),
    xSectorSize: Some(sm_sector_size),
    xDeviceCharacteristics: Some(sm_device_characteristics),
    xShmMap: Some(sm_shm_map),
    xShmLock: Some(sm_shm_lock),
    xShmBarrier: Some(sm_shm_barrier),
    xShmUnmap: Some(sm_shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

pub fn ensure_shared_mmap_vfs_registered() {
    #[cfg(unix)]
    REGISTER_ONCE.call_once(|| unsafe {
        let base = ffi::sqlite3_vfs_find(ptr::null());
        if base.is_null() {
            return;
        }
        let base_ref = &*base;
        let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
            iVersion: 3.min(base_ref.iVersion),
            szOsFile: std::mem::size_of::<SharedMmapFile>() as c_int,
            mxPathname: base_ref.mxPathname,
            pNext: ptr::null_mut(),
            zName: SHARED_VFS_NAME_C.as_ptr() as *const c_char,
            pAppData: base as *mut c_void,
            xOpen: Some(sm_open),
            xDelete: base_ref.xDelete.map(|_| sm_delete as _),
            xAccess: base_ref.xAccess.map(|_| sm_access as _),
            xFullPathname: base_ref.xFullPathname.map(|_| sm_full_pathname as _),
            xDlOpen: base_ref.xDlOpen,
            xDlError: base_ref.xDlError,
            xDlSym: base_ref.xDlSym,
            xDlClose: base_ref.xDlClose,
            xRandomness: base_ref.xRandomness.map(|_| sm_randomness as _),
            xSleep: base_ref.xSleep.map(|_| sm_sleep as _),
            xCurrentTime: base_ref.xCurrentTime.map(|_| sm_current_time as _),
            xGetLastError: base_ref.xGetLastError.map(|_| sm_get_last_error as _),
            xCurrentTimeInt64: base_ref.xCurrentTimeInt64.map(|_| sm_current_time_int64 as _),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        }));
        ffi::sqlite3_vfs_register(vfs as *mut ffi::sqlite3_vfs, 0);
    });
}

#[cfg(unix)]
#[inline]
fn ffi_guard<F: FnOnce() -> c_int>(fallback: c_int, f: F) -> c_int {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(fallback)
}

#[cfg(unix)]
#[inline]
unsafe fn base_vfs(p_vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    unsafe { (*p_vfs).pAppData as *mut ffi::sqlite3_vfs }
}

#[cfg(unix)]
unsafe extern "C" fn sm_open(
    p_vfs: *mut ffi::sqlite3_vfs,
    z_name: ffi::sqlite3_filename,
    p_file: *mut ffi::sqlite3_file,
    flags: c_int,
    p_out_flags: *mut c_int,
) -> c_int {
    ffi_guard(ffi::SQLITE_ERROR, || unsafe {
        let base = base_vfs(p_vfs);
        let Some(open_fn) = (*base).xOpen else {
            return ffi::SQLITE_ERROR;
        };
        let inner_sz = ((*base).szOsFile as usize).max(std::mem::size_of::<ffi::sqlite3_file>());
        let Ok(layout) = Layout::from_size_align(inner_sz, 16) else {
            return ffi::SQLITE_NOMEM;
        };
        let inner = alloc_zeroed(layout) as *mut ffi::sqlite3_file;
        if inner.is_null() {
            return ffi::SQLITE_NOMEM;
        }
        let rc = open_fn(base, z_name, inner, flags, p_out_flags);
        if (*inner).pMethods.is_null() {
            dealloc(inner as *mut u8, layout);
            (*p_file).pMethods = ptr::null();
            return rc;
        }

        let is_main_db = (flags & ffi::SQLITE_OPEN_MAIN_DB) != 0 && !z_name.is_null();
        let state = if is_main_db {
            let p_str = CStr::from_ptr(z_name).to_string_lossy();
            let path = PathBuf::from(p_str.as_ref());
            let key = std::fs::metadata(&path)
                .map(|m| (m.dev(), m.ino()))
                .unwrap_or((0, 0));
            Box::into_raw(Box::new(SharedFileState {
                path,
                key,
                current_map: None,
                retired_maps: Vec::new(),
                active_fetches: 0,
            }))
        } else {
            ptr::null_mut()
        };

        let sf = &mut *(p_file as *mut SharedMmapFile);
        sf.base.pMethods = if is_main_db {
            &SHARED_IO_METHODS_V3
        } else {
            &SHARED_IO_METHODS_V2
        };
        sf.inner = inner;
        sf.inner_sz = inner_sz;
        sf.is_main_db = is_main_db;
        sf.mmap_limit = 0;
        sf.state = state;
        rc
    })
}

#[cfg(unix)]
unsafe extern "C" fn sm_close(p_file: *mut ffi::sqlite3_file) -> c_int {
    ffi_guard(ffi::SQLITE_IOERR_CLOSE, || unsafe {
        let sf = &mut *(p_file as *mut SharedMmapFile);
        if !sf.state.is_null() {
            let mut st = Box::from_raw(sf.state);
            sf.state = ptr::null_mut();
            let key = st.key;
            st.current_map = None;
            st.retired_maps.clear();
            drop(st);
            prune_key_if_unshared(key);
        }
        let mut rc = ffi::SQLITE_OK;
        if !sf.inner.is_null() {
            if let Some(m) = (*sf.inner).pMethods.as_ref()
                && let Some(f) = m.xClose
            {
                rc = f(sf.inner);
            }
            if let Ok(layout) = Layout::from_size_align(sf.inner_sz, 16) {
                dealloc(sf.inner as *mut u8, layout);
            }
            sf.inner = ptr::null_mut();
        }
        sf.base.pMethods = ptr::null();
        rc
    })
}

#[cfg(unix)]
unsafe extern "C" fn sm_fetch(
    p_file: *mut ffi::sqlite3_file,
    i_ofst: ffi::sqlite3_int64,
    i_amt: c_int,
    pp: *mut *mut c_void,
) -> c_int {
    ffi_guard(ffi::SQLITE_OK, || unsafe {
        *pp = ptr::null_mut();
        let sf = &mut *(p_file as *mut SharedMmapFile);
        if !sf.is_main_db || sf.state.is_null() || sf.mmap_limit <= 0 || i_ofst < 0 || i_amt <= 0 {
            return ffi::SQLITE_OK;
        }
        // Match SQLite's own `unixFetch` invariant (`nEofBuffer = 256`):
        // SQLite's `vdbeRecordCompareInt` / `sqlite3Get8byte` can read a few bytes
        // past the end of a fetched page, which causes SIGBUS/SIGSEGV when the
        // fetched page sits at the exact end of an OS-page-aligned `mmap`.
        const EOF_BUFFER: i64 = 256;
        let Some(end_i64) = i_ofst
            .checked_add(i64::from(i_amt))
            .and_then(|v| v.checked_add(EOF_BUFFER))
        else {
            return ffi::SQLITE_OK;
        };
        if end_i64 > sf.mmap_limit {
            return ffi::SQLITE_OK;
        }
        let Ok(ofst) = usize::try_from(i_ofst) else {
            return ffi::SQLITE_OK;
        };
        let Ok(end) = usize::try_from(end_i64) else {
            return ffi::SQLITE_OK;
        };
        let st = &mut *sf.state;

        // Fast path: already pinned a shared mapping that covers [ofst..end + 256].
        if let Some(ref m) = st.current_map
            && end <= m.len
        {
            st.active_fetches += 1;
            *pp = m.ptr.add(ofst);
            return ffi::SQLITE_OK;
        }

        // Slow path: initial fetch or DB file grew beyond previous mapping.
        let mut file_sz: ffi::sqlite3_int64 = 0;
        let Some(size_fn) = (*(*sf.inner).pMethods).xFileSize else {
            return ffi::SQLITE_OK;
        };
        if size_fn(sf.inner, &mut file_sz) != ffi::SQLITE_OK || end_i64 > file_sz || file_sz <= 0 {
            return ffi::SQLITE_OK;
        }
        if st.key == (0, 0)
            && let Ok(meta) = std::fs::metadata(&st.path)
        {
            st.key = (meta.dev(), meta.ino());
        }
        if st.key == (0, 0) {
            return ffi::SQLITE_OK;
        }
        let target_len = (file_sz as usize).min(sf.mmap_limit as usize);
        let Some(new_map) = get_or_map_for_range(&st.path, st.key, end, target_len) else {
            return ffi::SQLITE_OK;
        };
        if let Some(old) = st.current_map.take()
            && st.active_fetches > 0
        {
            // Keep the old mapping alive until SQLite calls xUnfetch on all live pages.
            st.retired_maps.push(old);
        }
        let ptr = new_map.ptr.add(ofst);
        st.current_map = Some(new_map);
        st.active_fetches += 1;
        *pp = ptr;
        ffi::SQLITE_OK
    })
}

#[cfg(unix)]
unsafe extern "C" fn sm_unfetch(
    p_file: *mut ffi::sqlite3_file,
    _i_ofst: ffi::sqlite3_int64,
    p_page: *mut c_void,
) -> c_int {
    ffi_guard(ffi::SQLITE_OK, || unsafe {
        let sf = &mut *(p_file as *mut SharedMmapFile);
        if sf.state.is_null() {
            return ffi::SQLITE_OK;
        }
        let st = &mut *sf.state;
        if p_page.is_null() {
            // SQLite passes NULL to release all mapped references (e.g. before VACUUM/truncate).
            st.active_fetches = 0;
            st.retired_maps.clear();
            st.current_map = None;
            evict_key(st.key);
        } else {
            st.active_fetches = st.active_fetches.saturating_sub(1);
            if st.active_fetches == 0 && !st.retired_maps.is_empty() {
                st.retired_maps.clear();
            }
        }
        ffi::SQLITE_OK
    })
}

#[cfg(unix)]
unsafe extern "C" fn sm_read(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *mut c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xRead
            .map(|f| f(sf.inner, z_buf, i_amt, i_ofst))
            .unwrap_or(ffi::SQLITE_IOERR_READ)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_write(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *const c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xWrite
            .map(|f| f(sf.inner, z_buf, i_amt, i_ofst))
            .unwrap_or(ffi::SQLITE_IOERR_WRITE)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_truncate(
    p_file: *mut ffi::sqlite3_file,
    size: ffi::sqlite3_int64,
) -> c_int {
    ffi_guard(ffi::SQLITE_IOERR_TRUNCATE, || unsafe {
        let sf = &mut *(p_file as *mut SharedMmapFile);
        if !sf.state.is_null() {
            let st = &mut *sf.state;
            evict_key(st.key);
            if st.active_fetches == 0 {
                st.current_map = None;
                st.retired_maps.clear();
            }
        }
        (*(*sf.inner).pMethods)
            .xTruncate
            .map(|f| f(sf.inner, size))
            .unwrap_or(ffi::SQLITE_IOERR_TRUNCATE)
    })
}

#[cfg(unix)]
unsafe extern "C" fn sm_sync(p_file: *mut ffi::sqlite3_file, flags: c_int) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xSync
            .map(|f| f(sf.inner, flags))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_file_size(
    p_file: *mut ffi::sqlite3_file,
    p_size: *mut ffi::sqlite3_int64,
) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xFileSize
            .map(|f| f(sf.inner, p_size))
            .unwrap_or(ffi::SQLITE_IOERR)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_lock(p_file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xLock
            .map(|f| f(sf.inner, level))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_unlock(p_file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xUnlock
            .map(|f| f(sf.inner, level))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_check_reserved_lock(
    p_file: *mut ffi::sqlite3_file,
    p_res: *mut c_int,
) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xCheckReservedLock
            .map(|f| f(sf.inner, p_res))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_file_control(
    p_file: *mut ffi::sqlite3_file,
    op: c_int,
    p_arg: *mut c_void,
) -> c_int {
    ffi_guard(ffi::SQLITE_NOTFOUND, || unsafe {
        let sf = &mut *(p_file as *mut SharedMmapFile);
        if op == ffi::SQLITE_FCNTL_MMAP_SIZE && sf.is_main_db && !p_arg.is_null() {
            let requested = *(p_arg as *mut ffi::sqlite3_int64);
            if requested >= 0 {
                sf.mmap_limit = requested;
                if requested == 0 && !sf.state.is_null() {
                    let st = &mut *sf.state;
                    if st.active_fetches == 0 {
                        st.current_map = None;
                        st.retired_maps.clear();
                    }
                }
            }
            // Keep the inner VFS's private mmap disabled so all connections share our single VMA.
            let mut inner_zero: ffi::sqlite3_int64 = 0;
            if let Some(f) = (*(*sf.inner).pMethods).xFileControl {
                let _ = f(
                    sf.inner,
                    ffi::SQLITE_FCNTL_MMAP_SIZE,
                    (&mut inner_zero as *mut ffi::sqlite3_int64).cast::<c_void>(),
                );
            }
            *(p_arg as *mut ffi::sqlite3_int64) = sf.mmap_limit;
            return ffi::SQLITE_OK;
        }
        (*(*sf.inner).pMethods)
            .xFileControl
            .map(|f| f(sf.inner, op, p_arg))
            .unwrap_or(ffi::SQLITE_NOTFOUND)
    })
}

#[cfg(unix)]
unsafe extern "C" fn sm_sector_size(p_file: *mut ffi::sqlite3_file) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xSectorSize
            .map(|f| f(sf.inner))
            .unwrap_or(4096)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_device_characteristics(p_file: *mut ffi::sqlite3_file) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xDeviceCharacteristics
            .map(|f| f(sf.inner))
            .unwrap_or(0)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_shm_map(
    p_file: *mut ffi::sqlite3_file,
    i_pg: c_int,
    pgsz: c_int,
    is_write: c_int,
    pp: *mut *mut c_void,
) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xShmMap
            .map(|f| f(sf.inner, i_pg, pgsz, is_write, pp))
            .unwrap_or(ffi::SQLITE_IOERR_SHMMAP)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_shm_lock(
    p_file: *mut ffi::sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xShmLock
            .map(|f| f(sf.inner, offset, n, flags))
            .unwrap_or(ffi::SQLITE_IOERR_SHMLOCK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_shm_barrier(p_file: *mut ffi::sqlite3_file) {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        if let Some(f) = (*(*sf.inner).pMethods).xShmBarrier {
            f(sf.inner);
        }
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_shm_unmap(p_file: *mut ffi::sqlite3_file, delete_flag: c_int) -> c_int {
    unsafe {
        let sf = &*(p_file as *mut SharedMmapFile);
        (*(*sf.inner).pMethods)
            .xShmUnmap
            .map(|f| f(sf.inner, delete_flag))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_delete(
    p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    sync_dir: c_int,
) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xDelete
            .map(|f| f(base, z_name, sync_dir))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_access(
    p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    flags: c_int,
    p_res: *mut c_int,
) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xAccess
            .map(|f| f(base, z_name, flags, p_res))
            .unwrap_or(ffi::SQLITE_IOERR_ACCESS)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_full_pathname(
    p_vfs: *mut ffi::sqlite3_vfs,
    z_name: *const c_char,
    n_out: c_int,
    z_out: *mut c_char,
) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xFullPathname
            .map(|f| f(base, z_name, n_out, z_out))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_randomness(
    p_vfs: *mut ffi::sqlite3_vfs,
    n_byte: c_int,
    z_out: *mut c_char,
) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xRandomness
            .map(|f| f(base, n_byte, z_out))
            .unwrap_or(0)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_sleep(p_vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xSleep
            .map(|f| f(base, microseconds))
            .unwrap_or(0)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_current_time(p_vfs: *mut ffi::sqlite3_vfs, pr_now: *mut f64) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xCurrentTime
            .map(|f| f(base, pr_now))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_get_last_error(
    p_vfs: *mut ffi::sqlite3_vfs,
    n_buf: c_int,
    z_buf: *mut c_char,
) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xGetLastError
            .map(|f| f(base, n_buf, z_buf))
            .unwrap_or(0)
    }
}

#[cfg(unix)]
unsafe extern "C" fn sm_current_time_int64(
    p_vfs: *mut ffi::sqlite3_vfs,
    pi_now: *mut ffi::sqlite3_int64,
) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xCurrentTimeInt64
            .map(|f| f(base, pi_now))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use rusqlite::{Connection, OpenFlags};
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn shared_mmap_vfs_shares_single_mapping_under_concurrent_read_write_and_growth() {
        ensure_shared_mmap_vfs_registered();
        let dir = std::env::temp_dir().join(format!(
            "pt-shared-mmap-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("shared.db");

        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let writer =
            Connection::open_with_flags_and_vfs(&db_path, flags, SHARED_MMAP_VFS_NAME).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA mmap_size = 67108864;
                 CREATE TABLE items (id INTEGER PRIMARY KEY, payload BLOB);",
            )
            .unwrap();
        {
            let tx = writer.unchecked_transaction().unwrap();
            for i in 0..200_i64 {
                tx.execute(
                    "INSERT INTO items(id, payload) VALUES (?1, zeroblob(2048))",
                    [i],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        let _: (i64, i64, i64) = writer
            .query_row("PRAGMA wal_checkpoint(TRUNCATE);", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();

        let meta = std::fs::metadata(&db_path).unwrap();
        let key = (meta.dev(), meta.ino());

        // Open 8 concurrent readers + 1 writer growing and checkpointing the DB.
        let stop = Arc::new(AtomicBool::new(false));
        let mut readers = Vec::new();
        for _ in 0..8 {
            let p = db_path.clone();
            let stop_c = Arc::clone(&stop);
            readers.push(std::thread::spawn(move || {
                let conn = Connection::open_with_flags_and_vfs(
                    &p,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    SHARED_MMAP_VFS_NAME,
                )
                .unwrap();
                conn.execute_batch("PRAGMA mmap_size = 67108864; PRAGMA busy_timeout = 5000;")
                    .unwrap();
                let mut reads = 0usize;
                while !stop_c.load(Ordering::Relaxed) || reads < 10 {
                    let (cnt, bytes): (i64, i64) = conn
                        .query_row(
                            "SELECT COUNT(*), COALESCE(SUM(length(payload)), 0) FROM items",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .unwrap();
                    assert!(cnt >= 200);
                    assert_eq!(bytes, cnt * 2048);
                    reads += 1;
                }
            }));
        }

        // Grow the DB file significantly across multiple checkpoints while readers actively fetch.
        for batch in 0..5_i64 {
            let tx = writer.unchecked_transaction().unwrap();
            for j in 0..100_i64 {
                let id = 200 + batch * 100 + j;
                tx.execute(
                    "INSERT INTO items(id, payload) VALUES (?1, zeroblob(2048))",
                    [id],
                )
                .unwrap();
            }
            tx.commit().unwrap();
            let _ = writer.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }

        // Verify all connections share ONE registry entry for this inode.
        assert!(registry().read().contains_key(&key));

        stop.store(true, Ordering::Relaxed);
        for r in readers {
            r.join().unwrap();
        }
        // Verify VACUUM (truncation + xUnfetch(NULL)) succeeds cleanly.
        writer.execute_batch("DELETE FROM items WHERE id >= 400; VACUUM;").unwrap();
        let final_cnt: i64 = writer
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(final_cnt, 400);
        drop(writer);

        // After the last connection closes, the shared mapping is automatically pruned.
        assert!(!registry().read().contains_key(&key));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
