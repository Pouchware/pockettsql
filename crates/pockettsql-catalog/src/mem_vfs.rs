//! Database files that exist only in the memory of this process.
//!
//! The shared cache of SQLite locks each table that a transaction reads until
//! the transaction ends. These files support WAL instead, so readers and the
//! writer do not wait for each other, the same as with a data directory.
use std::collections::HashMap;
use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;
use std::sync::{Arc, Once, OnceLock, atomic::{Ordering, fence}};

use parking_lot::{Mutex, RwLock};
use rusqlite::{Connection, ffi};

const VFS_NAME: &CStr = c"pockettsql_memory";
/// No file system has this root, so nothing else opens such a name.
const ROOT: &str = "/:pockettsql-memory:/";
const CHUNK: usize = 64 * 1024;
const SHM_LOCKS: usize = ffi::SQLITE_SHM_NLOCK as usize;

pub fn uri(name: &str) -> String {
    ensure_registered();
    format!("file:{ROOT}{name}?vfs={}", VFS_NAME.to_string_lossy())
}

/// The path of the main database, if it is a file of the operating system.
pub fn path_on_disk(conn: &Connection) -> Option<&str> {
    conn.path().filter(|p| !p.is_empty() && !p.starts_with(ROOT))
}

/// The content in chunks, so that growth never moves what is there.
#[derive(Default)]
struct Content {
    chunks: Vec<Box<[u8]>>,
    len: usize,
}

impl Content {
    fn each(offset: usize, len: usize, mut f: impl FnMut(usize, usize, std::ops::Range<usize>)) {
        let mut done = 0;
        while done < len {
            let (chunk, start) = ((offset + done) / CHUNK, (offset + done) % CHUNK);
            let n = (CHUNK - start).min(len - done);
            f(chunk, start, done..done + n);
            done += n;
        }
    }

    /// Return whether the file had all of the bytes. The rest is zero.
    fn read(&self, offset: usize, out: &mut [u8]) -> bool {
        let there = self.len.saturating_sub(offset).min(out.len());
        Self::each(offset, there, |chunk, start, part| {
            let n = part.len();
            out[part].copy_from_slice(&self.chunks[chunk][start..start + n]);
        });
        out[there..].fill(0);
        there == out.len()
    }

    fn write(&mut self, offset: usize, data: &[u8]) {
        let end = offset + data.len();
        while self.chunks.len() * CHUNK < end {
            self.chunks.push(vec![0; CHUNK].into_boxed_slice());
        }
        Self::each(offset, data.len(), |chunk, start, part| {
            let n = part.len();
            self.chunks[chunk][start..start + n].copy_from_slice(&data[part]);
        });
        self.len = self.len.max(end);
    }

    fn truncate(&mut self, len: usize) {
        if len >= self.len {
            return;
        }
        self.chunks.truncate(len.div_ceil(CHUNK));
        // A later write behind the end must find zeros.
        if let Some(last) = self.chunks.last_mut().filter(|_| !len.is_multiple_of(CHUNK)) {
            last[len % CHUNK..].fill(0);
        }
        self.len = len;
    }
}

#[derive(Default)]
struct FileLocks {
    shared: usize,
    reserved: bool,
    /// Held while waiting for the last readers, and by the exclusive owner.
    pending: bool,
}

#[derive(Default)]
struct SharedIndex {
    /// Words keep the alignment that SQLite needs. A region never moves.
    regions: Vec<Box<[u64]>>,
    users: usize,
    /// The count of shared owners, or -1 for an exclusive one.
    slots: [i32; SHM_LOCKS],
}

#[derive(Default)]
struct File {
    content: RwLock<Content>,
    locks: Mutex<FileLocks>,
    index: Mutex<SharedIndex>,
    handles: Mutex<usize>,
}

fn files() -> &'static Mutex<HashMap<String, Arc<File>>> {
    static FILES: OnceLock<Mutex<HashMap<String, Arc<File>>>> = OnceLock::new();
    FILES.get_or_init(Mutex::default)
}

/// One open file. SQLite calls it from one thread at a time.
struct Handle {
    file: Arc<File>,
    /// None for a temporary file, which nobody else can open.
    name: Option<String>,
    main: bool,
    level: c_int,
    pending: bool,
    mapped: bool,
    shared: u32,
    exclusive: u32,
}

#[repr(C)]
struct MemFile {
    base: ffi::sqlite3_file,
    handle: *mut Handle,
}

impl Handle {
    fn lock(&mut self, level: c_int) -> c_int {
        if level <= self.level {
            return ffi::SQLITE_OK;
        }
        let mut locks = self.file.locks.lock();
        if self.level == ffi::SQLITE_LOCK_NONE {
            if locks.pending {
                return ffi::SQLITE_BUSY;
            }
            locks.shared += 1;
            self.level = ffi::SQLITE_LOCK_SHARED;
        }
        if level >= ffi::SQLITE_LOCK_RESERVED && self.level < ffi::SQLITE_LOCK_RESERVED {
            if locks.reserved {
                return ffi::SQLITE_BUSY;
            }
            locks.reserved = true;
            self.level = ffi::SQLITE_LOCK_RESERVED;
        }
        if level == ffi::SQLITE_LOCK_EXCLUSIVE {
            locks.pending = true;
            self.pending = true;
            if locks.shared > 1 {
                return ffi::SQLITE_BUSY;
            }
            self.level = level;
        }
        ffi::SQLITE_OK
    }

    fn unlock(&mut self, level: c_int) {
        let mut locks = self.file.locks.lock();
        if self.level > ffi::SQLITE_LOCK_SHARED && level <= ffi::SQLITE_LOCK_SHARED {
            locks.reserved = false;
            self.level = ffi::SQLITE_LOCK_SHARED;
        }
        if self.pending && level <= ffi::SQLITE_LOCK_SHARED {
            locks.pending = false;
            self.pending = false;
        }
        if self.level == ffi::SQLITE_LOCK_SHARED && level == ffi::SQLITE_LOCK_NONE {
            locks.shared -= 1;
            self.level = level;
        }
    }

    fn map(&mut self, region: usize, size: usize, extend: bool) -> *mut c_void {
        let mut index = self.file.index.lock();
        if !self.mapped {
            self.mapped = true;
            index.users += 1;
        }
        if index.regions.len() <= region && !extend {
            return ptr::null_mut();
        }
        while index.regions.len() <= region {
            index.regions.push(vec![0_u64; size.div_ceil(8)].into_boxed_slice());
        }
        index.regions[region].as_mut_ptr().cast()
    }

    fn lock_index(&mut self, first: usize, count: usize, flags: c_int) -> c_int {
        if first + count > SHM_LOCKS {
            return ffi::SQLITE_MISUSE;
        }
        let mut index = self.file.index.lock();
        let slots = first..first + count;
        if flags & ffi::SQLITE_SHM_UNLOCK != 0 {
            for slot in slots {
                let bit = 1 << slot;
                if self.exclusive & bit != 0 {
                    index.slots[slot] = 0;
                } else if self.shared & bit != 0 {
                    index.slots[slot] -= 1;
                }
                self.exclusive &= !bit;
                self.shared &= !bit;
            }
        } else if flags & ffi::SQLITE_SHM_SHARED != 0 {
            for slot in slots.clone() {
                if index.slots[slot] < 0 && self.exclusive & (1 << slot) == 0 {
                    return ffi::SQLITE_BUSY;
                }
            }
            for slot in slots {
                if (self.shared | self.exclusive) & (1 << slot) == 0 {
                    index.slots[slot] += 1;
                    self.shared |= 1 << slot;
                }
            }
        } else {
            for slot in slots.clone() {
                if index.slots[slot] != 0 && self.exclusive & (1 << slot) == 0 {
                    return ffi::SQLITE_BUSY;
                }
            }
            for slot in slots {
                index.slots[slot] = -1;
                self.exclusive |= 1 << slot;
            }
        }
        ffi::SQLITE_OK
    }

    fn unmap(&mut self) {
        if !self.mapped {
            return;
        }
        self.lock_index(0, SHM_LOCKS, ffi::SQLITE_SHM_UNLOCK);
        self.mapped = false;
        let mut index = self.file.index.lock();
        index.users -= 1;
        if index.users == 0 {
            // The next user reads the log again.
            index.regions.clear();
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.unmap();
        self.unlock(ffi::SQLITE_LOCK_NONE);
        let Some(name) = self.name.take() else { return };
        // Opening counts under the same lock.
        let mut files = files().lock();
        let mut handles = self.file.handles.lock();
        *handles -= 1;
        if *handles == 0 && self.main && files.get(&name).is_some_and(|f| Arc::ptr_eq(f, &self.file)) {
            files.remove(&name);
            files.remove(&format!("{name}-wal"));
            files.remove(&format!("{name}-journal"));
        }
    }
}

fn guard(fallback: c_int, f: impl FnOnce() -> c_int) -> c_int {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or(fallback)
}

/// # Safety
/// SQLite passes only files that `open` has filled in and `close` has not seen.
unsafe fn handle<'a>(file: *mut ffi::sqlite3_file) -> &'a mut Handle {
    unsafe { &mut *(*file.cast::<MemFile>()).handle }
}

unsafe fn name_of(name: *const c_char) -> String {
    unsafe { CStr::from_ptr(name) }.to_string_lossy().into_owned()
}

/// Whether the name belongs to the operating system. VACUUM INTO and ATTACH
/// open files on disk with the layer of the connection.
unsafe fn is_on_disk(name: *const c_char) -> bool {
    !name.is_null() && !unsafe { CStr::from_ptr(name) }.to_bytes().starts_with(ROOT.as_bytes())
}

unsafe extern "C" fn open(
    vfs: *mut ffi::sqlite3_vfs, name: ffi::sqlite3_filename, file: *mut ffi::sqlite3_file, flags: c_int, out_flags: *mut c_int,
) -> c_int {
    unsafe { (*file).pMethods = ptr::null() };
    if unsafe { is_on_disk(name) } {
        // There is room for either kind of file.
        return unsafe {
            let base = system(vfs);
            (*base).xOpen.map_or(ffi::SQLITE_CANTOPEN, |f| f(base, name, file, flags, out_flags))
        };
    }
    guard(ffi::SQLITE_CANTOPEN, || unsafe {
        let name = (!name.is_null()).then(|| name_of(name));
        let found = match &name {
            None => Arc::default(),
            Some(name) => {
                let mut files = files().lock();
                if !files.contains_key(name) {
                    if flags & ffi::SQLITE_OPEN_CREATE == 0 {
                        return ffi::SQLITE_CANTOPEN;
                    }
                    files.insert(name.clone(), Arc::default());
                }
                let found = Arc::clone(&files[name]);
                *found.handles.lock() += 1;
                found
            }
        };
        let main = flags & ffi::SQLITE_OPEN_MAIN_DB != 0;
        let handle = Handle { file: found, name, main, level: 0, pending: false, mapped: false, shared: 0, exclusive: 0 };
        let file = &mut *file.cast::<MemFile>();
        file.handle = Box::into_raw(Box::new(handle));
        file.base.pMethods = &IO_METHODS;
        if !out_flags.is_null() {
            *out_flags = flags;
        }
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn close(file: *mut ffi::sqlite3_file) -> c_int {
    guard(ffi::SQLITE_IOERR_CLOSE, || unsafe {
        let file = &mut *file.cast::<MemFile>();
        drop(Box::from_raw(std::mem::replace(&mut file.handle, ptr::null_mut())));
        file.base.pMethods = ptr::null();
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn read(file: *mut ffi::sqlite3_file, out: *mut c_void, len: c_int, offset: ffi::sqlite3_int64) -> c_int {
    guard(ffi::SQLITE_IOERR_READ, || unsafe {
        let out = std::slice::from_raw_parts_mut(out.cast::<u8>(), len as usize);
        let whole = handle(file).file.content.read().read(offset as usize, out);
        if whole { ffi::SQLITE_OK } else { ffi::SQLITE_IOERR_SHORT_READ }
    })
}

unsafe extern "C" fn write(file: *mut ffi::sqlite3_file, data: *const c_void, len: c_int, offset: ffi::sqlite3_int64) -> c_int {
    guard(ffi::SQLITE_IOERR_WRITE, || unsafe {
        let data = std::slice::from_raw_parts(data.cast::<u8>(), len as usize);
        handle(file).file.content.write().write(offset as usize, data);
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn truncate(file: *mut ffi::sqlite3_file, len: ffi::sqlite3_int64) -> c_int {
    guard(ffi::SQLITE_IOERR_TRUNCATE, || unsafe {
        handle(file).file.content.write().truncate(len as usize);
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn sync(_: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn file_size(file: *mut ffi::sqlite3_file, out: *mut ffi::sqlite3_int64) -> c_int {
    guard(ffi::SQLITE_IOERR_FSTAT, || unsafe {
        *out = handle(file).file.content.read().len as ffi::sqlite3_int64;
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    guard(ffi::SQLITE_IOERR_LOCK, || unsafe { handle(file).lock(level) })
}

unsafe extern "C" fn unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    guard(ffi::SQLITE_IOERR_UNLOCK, || unsafe {
        handle(file).unlock(level);
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn check_reserved_lock(file: *mut ffi::sqlite3_file, out: *mut c_int) -> c_int {
    guard(ffi::SQLITE_IOERR_CHECKRESERVEDLOCK, || unsafe {
        *out = c_int::from(handle(file).file.locks.lock().reserved);
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn file_control(_: *mut ffi::sqlite3_file, _: c_int, _: *mut c_void) -> c_int {
    ffi::SQLITE_NOTFOUND
}

unsafe extern "C" fn sector_size(_: *mut ffi::sqlite3_file) -> c_int {
    4096
}

unsafe extern "C" fn device_characteristics(_: *mut ffi::sqlite3_file) -> c_int {
    ffi::SQLITE_IOCAP_POWERSAFE_OVERWRITE | ffi::SQLITE_IOCAP_SAFE_APPEND | ffi::SQLITE_IOCAP_SEQUENTIAL
}

unsafe extern "C" fn shm_map(
    file: *mut ffi::sqlite3_file, region: c_int, size: c_int, extend: c_int, out: *mut *mut c_void,
) -> c_int {
    guard(ffi::SQLITE_IOERR_SHMMAP, || unsafe {
        *out = handle(file).map(region as usize, size as usize, extend != 0);
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn shm_lock(file: *mut ffi::sqlite3_file, first: c_int, count: c_int, flags: c_int) -> c_int {
    guard(ffi::SQLITE_IOERR_SHMLOCK, || unsafe { handle(file).lock_index(first as usize, count as usize, flags) })
}

unsafe extern "C" fn shm_barrier(_: *mut ffi::sqlite3_file) {
    fence(Ordering::SeqCst);
}

unsafe extern "C" fn shm_unmap(file: *mut ffi::sqlite3_file, _: c_int) -> c_int {
    guard(ffi::SQLITE_IOERR, || unsafe {
        handle(file).unmap();
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn delete(vfs: *mut ffi::sqlite3_vfs, name: *const c_char, sync: c_int) -> c_int {
    if unsafe { is_on_disk(name) } {
        return unsafe {
            let base = system(vfs);
            (*base).xDelete.map_or(ffi::SQLITE_IOERR_DELETE, |f| f(base, name, sync))
        };
    }
    guard(ffi::SQLITE_IOERR_DELETE, || unsafe {
        match files().lock().remove(&name_of(name)) {
            Some(_) => ffi::SQLITE_OK,
            None => ffi::SQLITE_IOERR_DELETE_NOENT,
        }
    })
}

unsafe extern "C" fn access(vfs: *mut ffi::sqlite3_vfs, name: *const c_char, flags: c_int, out: *mut c_int) -> c_int {
    if unsafe { is_on_disk(name) } {
        return unsafe {
            let base = system(vfs);
            (*base).xAccess.map_or(ffi::SQLITE_IOERR_ACCESS, |f| f(base, name, flags, out))
        };
    }
    guard(ffi::SQLITE_IOERR_ACCESS, || unsafe {
        *out = c_int::from(files().lock().contains_key(&name_of(name)));
        ffi::SQLITE_OK
    })
}

unsafe extern "C" fn full_pathname(vfs: *mut ffi::sqlite3_vfs, name: *const c_char, len: c_int, out: *mut c_char) -> c_int {
    unsafe {
        if is_on_disk(name) {
            let base = system(vfs);
            return (*base).xFullPathname.map_or(ffi::SQLITE_CANTOPEN, |f| f(base, name, len, out));
        }
        let bytes = CStr::from_ptr(name).to_bytes_with_nul();
        if bytes.len() > len as usize {
            return ffi::SQLITE_CANTOPEN;
        }
        ptr::copy_nonoverlapping(bytes.as_ptr().cast(), out, bytes.len());
        ffi::SQLITE_OK
    }
}

/// The clock, the random numbers and the sleep of the operating system.
unsafe fn system(vfs: *mut ffi::sqlite3_vfs) -> *mut ffi::sqlite3_vfs {
    unsafe { (*vfs).pAppData.cast() }
}

unsafe extern "C" fn randomness(vfs: *mut ffi::sqlite3_vfs, len: c_int, out: *mut c_char) -> c_int {
    unsafe {
        let base = system(vfs);
        (*base).xRandomness.map_or(0, |f| f(base, len, out))
    }
}

unsafe extern "C" fn sleep(vfs: *mut ffi::sqlite3_vfs, micros: c_int) -> c_int {
    unsafe {
        let base = system(vfs);
        (*base).xSleep.map_or(0, |f| f(base, micros))
    }
}

unsafe extern "C" fn current_time(vfs: *mut ffi::sqlite3_vfs, out: *mut f64) -> c_int {
    unsafe {
        let base = system(vfs);
        (*base).xCurrentTime.map_or(ffi::SQLITE_ERROR, |f| f(base, out))
    }
}

unsafe extern "C" fn last_error(_: *mut ffi::sqlite3_vfs, _: c_int, _: *mut c_char) -> c_int {
    0
}

static IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 2,
    xClose: Some(close),
    xRead: Some(read),
    xWrite: Some(write),
    xTruncate: Some(truncate),
    xSync: Some(sync),
    xFileSize: Some(file_size),
    xLock: Some(lock),
    xUnlock: Some(unlock),
    xCheckReservedLock: Some(check_reserved_lock),
    xFileControl: Some(file_control),
    xSectorSize: Some(sector_size),
    xDeviceCharacteristics: Some(device_characteristics),
    xShmMap: Some(shm_map),
    xShmLock: Some(shm_lock),
    xShmBarrier: Some(shm_barrier),
    xShmUnmap: Some(shm_unmap),
    xFetch: None,
    xUnfetch: None,
};

fn ensure_registered() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let base = ffi::sqlite3_vfs_find(ptr::null());
        if base.is_null() {
            return;
        }
        let vfs = Box::leak(Box::new(ffi::sqlite3_vfs {
            iVersion: 1,
            szOsFile: (*base).szOsFile.max(std::mem::size_of::<MemFile>() as c_int),
            mxPathname: (*base).mxPathname.max(1024),
            pNext: ptr::null_mut(),
            zName: VFS_NAME.as_ptr(),
            pAppData: base.cast(),
            xOpen: Some(open),
            xDelete: Some(delete),
            xAccess: Some(access),
            xFullPathname: Some(full_pathname),
            xDlOpen: None,
            xDlError: None,
            xDlSym: None,
            xDlClose: None,
            xRandomness: Some(randomness),
            xSleep: Some(sleep),
            xCurrentTime: Some(current_time),
            xGetLastError: Some(last_error),
            xCurrentTimeInt64: None,
            xSetSystemCall: None,
            xGetSystemCall: None,
            xNextSystemCall: None,
        }));
        ffi::sqlite3_vfs_register(vfs, 0);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::OpenFlags;

    fn connect(name: &str) -> Connection {
        let conn = Connection::open_with_flags(uri(name), OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_URI).unwrap();
        conn.busy_timeout(std::time::Duration::from_secs(20)).unwrap();
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)).unwrap();
        assert_eq!(mode, "wal");
        conn
    }

    fn sum(conn: &Connection) -> i64 {
        conn.query_row("SELECT coalesce(sum(v), 0) FROM t", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn a_reader_keeps_its_rows_while_another_writes() {
        let (writer, reader) = (connect("reader"), connect("reader"));
        writer.execute_batch("CREATE TABLE t(v); INSERT INTO t VALUES (1)").unwrap();
        reader.execute_batch("BEGIN").unwrap();
        assert_eq!(sum(&reader), 1);
        writer.execute_batch("INSERT INTO t VALUES (2)").unwrap();
        assert_eq!((sum(&reader), sum(&writer)), (1, 3));
        reader.execute_batch("COMMIT").unwrap();
        assert_eq!(sum(&reader), 3);
    }

    #[test]
    fn parallel_writers_lose_nothing() {
        let first = connect("parallel");
        first.execute_batch("CREATE TABLE t(v, pad); CREATE INDEX i ON t(v)").unwrap();
        std::thread::scope(|scope| for _ in 0..6 {
            scope.spawn(|| {
                let conn = connect("parallel");
                for turn in 0..60 {
                    conn.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES (1, randomblob(3000)); INSERT INTO t VALUES (-1, randomblob(9000)); INSERT INTO t VALUES (1, '')").unwrap();
                    conn.execute_batch(if turn % 3 == 0 { "ROLLBACK" } else { "COMMIT" }).unwrap();
                    assert!(sum(&conn) >= 0);
                    if turn % 20 == 0 {
                        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(())).unwrap();
                    }
                }
            });
        });
        assert_eq!(sum(&first), 240);
        let check: String = first.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
        assert_eq!(check, "ok");
    }

    #[test]
    fn the_last_connection_frees_the_database() {
        let kept = connect("freed");
        kept.execute_batch("CREATE TABLE t(v)").unwrap();
        drop(connect("freed"));
        assert_eq!(sum(&kept), 0);
        drop(kept);
        assert!(!files().lock().keys().any(|name| name.contains("freed")));
        assert!(connect("freed").prepare("SELECT * FROM t").is_err());
    }

    #[test]
    fn a_copy_on_disk_is_a_real_file() {
        let conn = connect("copied");
        conn.execute_batch("CREATE TABLE t(v); INSERT INTO t VALUES (5)").unwrap();
        let path = std::env::temp_dir().join(format!("pql-memory-copy-{}.db", std::process::id()));
        conn.execute("VACUUM INTO ?1", [path.to_str().unwrap()]).unwrap();
        let copy = Connection::open(&path).unwrap();
        assert_eq!(sum(&copy), 5);
        drop(copy);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn content_after_a_cut_is_zero() {
        let mut content = Content::default();
        content.write(CHUNK - 2, &[7; 4]);
        content.truncate(CHUNK - 1);
        content.write(CHUNK + 1, &[9]);
        let mut out = [1; 5];
        assert!(!content.read(CHUNK - 2, &mut out));
        assert_eq!(out, [7, 0, 0, 9, 0]);
    }
}
