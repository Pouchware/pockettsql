use std::alloc::{Layout, alloc_zeroed, dealloc};
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Once, OnceLock};

use aes::Aes256;
use ctr::Ctr64LE;
use ctr::cipher::{KeyIvInit, StreamCipher, StreamCipherSeek};
use pockettsql_types::SqlError;
use parking_lot::RwLock;
use rusqlite::ffi;
use sha2::{Digest, Sha256};

pub const AES_VFS_NAME: &str = "pockettsql_aes256";
type Aes256Ctr = Ctr64LE<Aes256>;

fn key_registry() -> &'static RwLock<HashMap<PathBuf, [u8; 32]>> {
    static REG: OnceLock<RwLock<HashMap<PathBuf, [u8; 32]>>> = OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

fn default_vfs_ptr() -> *mut ffi::sqlite3_vfs {
    unsafe { ffi::sqlite3_vfs_find(ptr::null()) }
}

fn normalize_windows_verbatim_prefix(s: &str, lowercase_for_win: bool) -> String {
    let stripped = if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        s.to_string()
    };
    if lowercase_for_win {
        stripped.replace('/', r"\").to_ascii_lowercase()
    } else {
        stripped
    }
}

fn normalize_db_key_path_impl(p: &Path, win_norm: bool) -> PathBuf {
    let raw_str = p.to_string_lossy();
    let pre_norm = normalize_windows_verbatim_prefix(&raw_str, win_norm);
    let pre_path = Path::new(&pre_norm);
    let file_name = pre_path.file_name().and_then(|s| s.to_str()).unwrap_or("");
    let base_name = file_name
        .strip_suffix("-wal")
        .or_else(|| file_name.strip_suffix("-journal"))
        .unwrap_or(file_name);
    let base_path = match pre_path.parent() {
        Some(parent) => parent.join(base_name),
        None => PathBuf::from(base_name),
    };
    let resolved = if let (Some(parent), Some(fname)) = (base_path.parent(), base_path.file_name())
        && let Ok(canon_parent) = std::fs::canonicalize(parent)
    {
        canon_parent.join(fname)
    } else {
        base_path
    };
    PathBuf::from(normalize_windows_verbatim_prefix(
        &resolved.to_string_lossy(),
        win_norm,
    ))
}

fn normalize_db_key_path(p: &Path) -> PathBuf {
    normalize_db_key_path_impl(p, cfg!(windows))
}

fn suffix_tag_for_path(p: &Path) -> &'static str {
    let s = p.file_name().and_then(|x| x.to_str()).unwrap_or("");
    if s.ends_with("-wal") {
        "wal"
    } else if s.ends_with("-journal") {
        "journal"
    } else {
        "db"
    }
}

pub fn file_iv(key: &[u8; 32], suffix_tag: &str) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(b"pockettsql-aes-ctr-v1:");
    h.update(suffix_tag.as_bytes());
    h.update(key);
    let digest = h.finalize();
    let mut iv = [0u8; 16];
    iv.copy_from_slice(&digest[..16]);
    iv
}

pub fn register_encrypted_db_path(db_path: &Path, key: [u8; 32]) {
    let norm = normalize_db_key_path(db_path);
    key_registry().write().insert(norm, key);
}

pub fn unregister_encrypted_db_path(db_path: &Path) {
    let norm = normalize_db_key_path(db_path);
    key_registry().write().remove(&norm);
}

pub fn is_registered_encrypted_path(db_path: &Path) -> bool {
    let norm = normalize_db_key_path(db_path);
    key_registry().read().contains_key(&norm)
}

pub fn has_registered_encrypted_paths() -> bool {
    !key_registry().read().is_empty()
}

fn apply_ctr(key: &[u8; 32], iv: &[u8; 16], offset: u64, data: &mut [u8]) {
    let mut cipher = Aes256Ctr::new(key.into(), iv.into());
    cipher.seek(offset);
    cipher.apply_keystream(data);
}

fn replace_file_cross_platform(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(not(windows))]
    {
        std::fs::rename(src, dst)
    }
    #[cfg(windows)]
    {
        let backup = dst.with_extension("tde_old");
        let mut last_err = None;
        for attempt in 0..10 {
            let mut moved_old = false;
            if dst.exists() {
                let _ = std::fs::remove_file(&backup);
                match std::fs::rename(dst, &backup) {
                    Ok(()) => moved_old = true,
                    Err(e)
                        if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 9 =>
                    {
                        last_err = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        continue;
                    }
                    Err(e) => return Err(e),
                }
            }
            match std::fs::rename(src, dst) {
                Ok(()) => {
                    if moved_old {
                        let _ = std::fs::remove_file(&backup);
                    }
                    return Ok(());
                }
                Err(e) => {
                    if moved_old {
                        let _ = std::fs::rename(&backup, dst);
                    }
                    if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 9 {
                        last_err = Some(e);
                        std::thread::sleep(std::time::Duration::from_millis(25));
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Failed replacing file after retries",
            )
        }))
    }
}

/// Encrypt or decrypt an on-disk SQLite file (symmetrical CTR XOR) atomically.
pub fn transform_file_ctr(path: &Path, key: &[u8; 32], suffix_tag: &str) -> Result<(), SqlError> {
    if !path.exists() {
        return Ok(());
    }
    let mut bytes = std::fs::read(path)
        .map_err(|e| SqlError::internal(format!("Failed reading file for TDE transform: {e}")))?;
    if !bytes.is_empty() {
        let iv = file_iv(key, suffix_tag);
        apply_ctr(key, &iv, 0, &mut bytes);
    }
    let tmp = path.with_extension("tde_tmp");
    std::fs::write(&tmp, &bytes)
        .map_err(|e| SqlError::internal(format!("Failed writing TDE temp file: {e}")))?;
    replace_file_cross_platform(&tmp, path)
        .map_err(|e| SqlError::internal(format!("Failed replacing file during TDE transform: {e}")))?;
    Ok(())
}

#[repr(C)]
struct AesFile {
    base: ffi::sqlite3_file,
    inner: *mut ffi::sqlite3_file,
    inner_sz: usize,
    has_key: bool,
    key: [u8; 32],
    iv: [u8; 16],
}

static REGISTER_ONCE: Once = Once::new();
static AES_VFS_NAME_C: &[u8] = b"pockettsql_aes256\0";

static AES_IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 2,
    xClose: Some(aes_close),
    xRead: Some(aes_read),
    xWrite: Some(aes_write),
    xTruncate: Some(aes_truncate),
    xSync: Some(aes_sync),
    xFileSize: Some(aes_file_size),
    xLock: Some(aes_lock),
    xUnlock: Some(aes_unlock),
    xCheckReservedLock: Some(aes_check_reserved_lock),
    xFileControl: Some(aes_file_control),
    xSectorSize: Some(aes_sector_size),
    xDeviceCharacteristics: Some(aes_device_characteristics),
    xShmMap: Some(aes_shm_map),
    xShmLock: Some(aes_shm_lock),
    xShmBarrier: Some(aes_shm_barrier),
    xShmUnmap: Some(aes_shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

pub fn ensure_aes_vfs_registered() {
    REGISTER_ONCE.call_once(|| unsafe {
        let base = default_vfs_ptr();
        if base.is_null() {
            return;
        }
        let base_ref = &*base;
        let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
            iVersion: 3.min(base_ref.iVersion),
            szOsFile: std::mem::size_of::<AesFile>() as c_int,
            mxPathname: base_ref.mxPathname,
            pNext: ptr::null_mut(),
            zName: AES_VFS_NAME_C.as_ptr() as *const c_char,
            pAppData: base as *mut c_void,
            xOpen: Some(aes_open),
            xDelete: base_ref.xDelete.map(|_| aes_delete as _),
            xAccess: base_ref.xAccess.map(|_| aes_access as _),
            xFullPathname: base_ref.xFullPathname.map(|_| aes_full_pathname as _),
            xDlOpen: base_ref.xDlOpen,
            xDlError: base_ref.xDlError,
            xDlSym: base_ref.xDlSym,
            xDlClose: base_ref.xDlClose,
            xRandomness: base_ref.xRandomness.map(|_| aes_randomness as _),
            xSleep: base_ref.xSleep.map(|_| aes_sleep as _),
            xCurrentTime: base_ref.xCurrentTime.map(|_| aes_current_time as _),
            xGetLastError: base_ref.xGetLastError.map(|_| aes_get_last_error as _),
            xCurrentTimeInt64: base_ref.xCurrentTimeInt64.map(|_| aes_current_time_int64 as _),
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        }));
        ffi::sqlite3_vfs_register(vfs as *mut ffi::sqlite3_vfs, 0);
    });
}

#[inline]
fn ffi_guard<F: FnOnce() -> c_int>(fallback: c_int, f: F) -> c_int {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(fallback)
}

#[inline]
unsafe fn base_vfs(p_vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    unsafe { (*p_vfs).pAppData as *mut ffi::sqlite3_vfs }
}

unsafe extern "C" fn aes_open(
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

        let (has_key, key, iv) = if !z_name.is_null() {
            let p_str = CStr::from_ptr(z_name).to_string_lossy();
            let p = Path::new(p_str.as_ref());
            let norm = normalize_db_key_path(p);
            if let Some(&k) = key_registry().read().get(&norm) {
                let tag = suffix_tag_for_path(p);
                (true, k, file_iv(&k, tag))
            } else {
                (false, [0u8; 32], [0u8; 16])
            }
        } else {
            (false, [0u8; 32], [0u8; 16])
        };

        let af = &mut *(p_file as *mut AesFile);
        af.base.pMethods = &AES_IO_METHODS;
        af.inner = inner;
        af.inner_sz = inner_sz;
        af.has_key = has_key;
        af.key = key;
        af.iv = iv;
        rc
    })
}

unsafe extern "C" fn aes_close(p_file: *mut ffi::sqlite3_file) -> c_int {
    ffi_guard(ffi::SQLITE_IOERR_CLOSE, || unsafe {
        let af = &mut *(p_file as *mut AesFile);
        let mut rc = ffi::SQLITE_OK;
        if !af.inner.is_null() {
            if let Some(m) = (*af.inner).pMethods.as_ref()
                && let Some(f) = m.xClose
            {
                rc = f(af.inner);
            }
            if let Ok(layout) = Layout::from_size_align(af.inner_sz, 16) {
                dealloc(af.inner as *mut u8, layout);
            }
            af.inner = ptr::null_mut();
        }
        af.base.pMethods = ptr::null();
        rc
    })
}

unsafe extern "C" fn aes_read(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *mut c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    ffi_guard(ffi::SQLITE_IOERR_READ, || unsafe {
        let af = &*(p_file as *mut AesFile);
        let m = &*(*af.inner).pMethods;
        let mut file_sz: ffi::sqlite3_int64 = 0;
        if af.has_key
            && let Some(fs_fn) = m.xFileSize
        {
            let _ = fs_fn(af.inner, &mut file_sz);
        }
        let Some(read_fn) = m.xRead else {
            return ffi::SQLITE_IOERR_READ;
        };
        let rc = read_fn(af.inner, z_buf, i_amt, i_ofst);
        if af.has_key && i_amt > 0 && (rc == ffi::SQLITE_OK || rc == ffi::SQLITE_IOERR_SHORT_READ) {
            let decrypt_len = if rc == ffi::SQLITE_OK {
                i_amt as usize
            } else {
                let avail = file_sz.saturating_sub(i_ofst).max(0) as usize;
                (i_amt as usize).min(avail)
            };
            if decrypt_len > 0 {
                let slice = std::slice::from_raw_parts_mut(z_buf as *mut u8, decrypt_len);
                apply_ctr(&af.key, &af.iv, i_ofst as u64, slice);
            }
        }
        rc
    })
}

unsafe extern "C" fn aes_write(
    p_file: *mut ffi::sqlite3_file,
    z_buf: *const c_void,
    i_amt: c_int,
    i_ofst: ffi::sqlite3_int64,
) -> c_int {
    ffi_guard(ffi::SQLITE_IOERR_WRITE, || unsafe {
        let af = &*(p_file as *mut AesFile);
        let Some(write_fn) = (*(*af.inner).pMethods).xWrite else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        if !af.has_key || i_amt <= 0 {
            return write_fn(af.inner, z_buf, i_amt, i_ofst);
        }
        let plain = std::slice::from_raw_parts(z_buf as *const u8, i_amt as usize);
        let mut enc = plain.to_vec();
        apply_ctr(&af.key, &af.iv, i_ofst as u64, &mut enc);
        write_fn(af.inner, enc.as_ptr() as *const c_void, i_amt, i_ofst)
    })
}

unsafe extern "C" fn aes_truncate(p_file: *mut ffi::sqlite3_file, size: ffi::sqlite3_int64) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xTruncate
            .map(|f| f(af.inner, size))
            .unwrap_or(ffi::SQLITE_IOERR_TRUNCATE)
    }
}

unsafe extern "C" fn aes_sync(p_file: *mut ffi::sqlite3_file, flags: c_int) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xSync
            .map(|f| f(af.inner, flags))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

unsafe extern "C" fn aes_file_size(
    p_file: *mut ffi::sqlite3_file,
    p_size: *mut ffi::sqlite3_int64,
) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xFileSize
            .map(|f| f(af.inner, p_size))
            .unwrap_or(ffi::SQLITE_IOERR)
    }
}

unsafe extern "C" fn aes_lock(p_file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xLock
            .map(|f| f(af.inner, level))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

unsafe extern "C" fn aes_unlock(p_file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xUnlock
            .map(|f| f(af.inner, level))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

unsafe extern "C" fn aes_check_reserved_lock(
    p_file: *mut ffi::sqlite3_file,
    p_res: *mut c_int,
) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xCheckReservedLock
            .map(|f| f(af.inner, p_res))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

unsafe extern "C" fn aes_file_control(
    p_file: *mut ffi::sqlite3_file,
    op: c_int,
    p_arg: *mut c_void,
) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        if op == ffi::SQLITE_FCNTL_MMAP_SIZE && af.has_key && !p_arg.is_null() {
            // Never permit direct mmap bypassing xRead/xWrite decryption.
            *(p_arg as *mut ffi::sqlite3_int64) = 0;
            return ffi::SQLITE_OK;
        }
        (*(*af.inner).pMethods)
            .xFileControl
            .map(|f| f(af.inner, op, p_arg))
            .unwrap_or(ffi::SQLITE_NOTFOUND)
    }
}

unsafe extern "C" fn aes_sector_size(p_file: *mut ffi::sqlite3_file) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xSectorSize
            .map(|f| f(af.inner))
            .unwrap_or(4096)
    }
}

unsafe extern "C" fn aes_device_characteristics(p_file: *mut ffi::sqlite3_file) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xDeviceCharacteristics
            .map(|f| f(af.inner))
            .unwrap_or(0)
    }
}

unsafe extern "C" fn aes_shm_map(
    p_file: *mut ffi::sqlite3_file,
    i_pg: c_int,
    pgsz: c_int,
    is_write: c_int,
    pp: *mut *mut c_void,
) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xShmMap
            .map(|f| f(af.inner, i_pg, pgsz, is_write, pp))
            .unwrap_or(ffi::SQLITE_IOERR_SHMMAP)
    }
}

unsafe extern "C" fn aes_shm_lock(
    p_file: *mut ffi::sqlite3_file,
    offset: c_int,
    n: c_int,
    flags: c_int,
) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xShmLock
            .map(|f| f(af.inner, offset, n, flags))
            .unwrap_or(ffi::SQLITE_IOERR_SHMLOCK)
    }
}

unsafe extern "C" fn aes_shm_barrier(p_file: *mut ffi::sqlite3_file) {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        if let Some(f) = (*(*af.inner).pMethods).xShmBarrier {
            f(af.inner);
        }
    }
}

unsafe extern "C" fn aes_shm_unmap(p_file: *mut ffi::sqlite3_file, delete_flag: c_int) -> c_int {
    unsafe {
        let af = &*(p_file as *mut AesFile);
        (*(*af.inner).pMethods)
            .xShmUnmap
            .map(|f| f(af.inner, delete_flag))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

unsafe extern "C" fn aes_delete(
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

unsafe extern "C" fn aes_access(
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

unsafe extern "C" fn aes_full_pathname(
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

unsafe extern "C" fn aes_randomness(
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

unsafe extern "C" fn aes_sleep(p_vfs: *mut ffi::sqlite3_vfs, microseconds: c_int) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xSleep
            .map(|f| f(base, microseconds))
            .unwrap_or(0)
    }
}

unsafe extern "C" fn aes_current_time(p_vfs: *mut ffi::sqlite3_vfs, pr_now: *mut f64) -> c_int {
    unsafe {
        let base = base_vfs(p_vfs);
        (*base)
            .xCurrentTime
            .map(|f| f(base, pr_now))
            .unwrap_or(ffi::SQLITE_OK)
    }
}

unsafe extern "C" fn aes_get_last_error(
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

unsafe extern "C" fn aes_current_time_int64(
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_key_path_handles_windows_verbatim_and_replace_roundtrip() {
        assert_eq!(
            normalize_windows_verbatim_prefix(r"\\?\UNC\server\share\App.db", true),
            r"\\server\share\app.db"
        );
        let p1 = normalize_db_key_path_impl(Path::new(r"\\?\C:\Data\App.db-wal"), true);
        let p2 = normalize_db_key_path_impl(Path::new("c:/data/app.db"), true);
        assert_eq!(p1, p2);

        let dir = std::env::temp_dir().join(format!("pockettsql_replace_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("new.bin");
        let dst = dir.join("cur.bin");
        std::fs::write(&dst, b"old").unwrap();
        std::fs::write(&src, b"new-payload").unwrap();
        replace_file_cross_platform(&src, &dst).unwrap();
        assert_eq!(std::fs::read(&dst).unwrap(), b"new-payload");
        assert!(!src.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
