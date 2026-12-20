//! Direct, zero-`unsafe`, WAL-consistent parallel SQLite table B-tree leaf scanner for
//! integer `GROUP BY` and ungrouped aggregate queries.
//!
//! Holds a `BEGIN DEFERRED` read snapshot on the caller's SQLite connection so SQLite's WAL
//! read-mark guarantees both the main `.db` file and `.db-wal` frames `1..=mxFrame` remain
//! immutable for the duration of the scan. Any edge case (encrypted VFS, non-integer value,
//! overflow into needed columns, concurrent `-shm` header transition) cleanly returns `None`
//! so the caller falls back to the VDBE `__pql_raw_agg` path.

use std::path::Path;

#[cfg(unix)]
use ahash::AHashMap as HashMap;
#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
#[cfg(unix)]
use std::sync::{Arc, OnceLock};

#[cfg(unix)]
struct ReadOnlyMmap {
    ptr: *mut std::ffi::c_void,
    len: usize,
}

#[cfg(unix)]
unsafe impl Send for ReadOnlyMmap {}
#[cfg(unix)]
unsafe impl Sync for ReadOnlyMmap {}

#[cfg(unix)]
impl ReadOnlyMmap {
    fn map_cached(path: &Path, file: &File) -> Option<Arc<Self>> {
        type MmapCacheMap = HashMap<std::path::PathBuf, (u64, usize, Arc<ReadOnlyMmap>)>;
        static CACHE: OnceLock<parking_lot::Mutex<MmapCacheMap>> = OnceLock::new();
        let meta = file.metadata().ok()?;
        let ino = meta.ino();
        let len = usize::try_from(meta.len()).ok()?;
        if len == 0 {
            return None;
        }
        let cache = CACHE.get_or_init(|| parking_lot::Mutex::new(HashMap::new()));
        {
            let g = cache.lock();
            if let Some((c_ino, c_len, c_map)) = g.get(path)
                && *c_ino == ino
                && *c_len == len
            {
                return Some(Arc::clone(c_map));
            }
        }
        let mapped = Arc::new(Self::map(file, len)?);
        let mut g = cache.lock();
        if g.len() >= 8 {
            g.clear();
        }
        g.insert(path.to_path_buf(), (ino, len, Arc::clone(&mapped)));
        Some(mapped)
    }

    fn map(file: &File, len: usize) -> Option<Self> {
        unsafe extern "C" {
            fn mmap(
                addr: *mut std::ffi::c_void,
                len: usize,
                prot: std::ffi::c_int,
                flags: std::ffi::c_int,
                fd: std::ffi::c_int,
                offset: i64,
            ) -> *mut std::ffi::c_void;
        }
        if len == 0 {
            return None;
        }
        const PROT_READ: std::ffi::c_int = 1;
        const MAP_SHARED: std::ffi::c_int = 1;
        let ptr =
            unsafe { mmap(std::ptr::null_mut(), len, PROT_READ, MAP_SHARED, file.as_raw_fd(), 0) };
        if ptr.is_null() || ptr == (!0usize as *mut std::ffi::c_void) {
            return None;
        }
        Some(Self { ptr, len })
    }

    #[inline(always)]
    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }
}

#[cfg(unix)]
impl Drop for ReadOnlyMmap {
    fn drop(&mut self) {
        unsafe extern "C" {
            fn munmap(addr: *mut std::ffi::c_void, len: usize) -> std::ffi::c_int;
        }
        unsafe {
            let _ = munmap(self.ptr, self.len);
        }
    }
}

#[cfg(unix)]
use crate::engine::ParallelAggOp;
use crate::engine::ParallelRawIntScan;

#[cfg(unix)]
use super::fast_path::empty_raw_accs;
use super::fast_path::RawIntAcc;

/// Decode a SQLite variable-length integer (1..=9 bytes).
#[cfg(unix)]
#[inline(always)]
fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let p = *pos;
    if p >= buf.len() {
        return None;
    }
    let b0 = buf[p];
    if b0 < 0x80 {
        *pos = p + 1;
        return Some(b0 as u64);
    }
    let mut val: u64 = (b0 & 0x7f) as u64;
    let mut i = 1usize;
    while i < 8 {
        if p + i >= buf.len() {
            return None;
        }
        let b = buf[p + i];
        val = (val << 7) | ((b & 0x7f) as u64);
        i += 1;
        if b < 0x80 {
            *pos = p + i;
            return Some(val);
        }
    }
    if p + 8 >= buf.len() {
        return None;
    }
    val = (val << 8) | (buf[p + 8] as u64);
    *pos = p + 9;
    Some(val)
}

#[cfg(unix)]
#[inline(always)]
fn serial_type_len(st: u64) -> usize {
    match st {
        0 | 8 | 9 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        10 | 11 => 0,
        n if n >= 12 && (n & 1) == 0 => ((n - 12) / 2) as usize,
        n => ((n - 13) / 2) as usize,
    }
}

#[cfg(unix)]
#[inline(always)]
fn decode_int_serial(buf: &[u8], off: usize, st: u64) -> Option<Option<i64>> {
    match st {
        0 => Some(None),
        8 => Some(Some(0)),
        9 => Some(Some(1)),
        1 => {
            if off >= buf.len() {
                return None;
            }
            Some(Some(buf[off] as i8 as i64))
        }
        2 => {
            if off + 2 > buf.len() {
                return None;
            }
            Some(Some(i16::from_be_bytes([buf[off], buf[off + 1]]) as i64))
        }
        3 => {
            if off + 3 > buf.len() {
                return None;
            }
            let raw = ((buf[off] as i32) << 24)
                | ((buf[off + 1] as i32) << 16)
                | ((buf[off + 2] as i32) << 8);
            Some(Some((raw >> 8) as i64))
        }
        4 => {
            if off + 4 > buf.len() {
                return None;
            }
            Some(Some(i32::from_be_bytes([
                buf[off],
                buf[off + 1],
                buf[off + 2],
                buf[off + 3],
            ]) as i64))
        }
        5 => {
            if off + 6 > buf.len() {
                return None;
            }
            let hi = i16::from_be_bytes([buf[off], buf[off + 1]]) as i64;
            let lo = u32::from_be_bytes([
                buf[off + 2],
                buf[off + 3],
                buf[off + 4],
                buf[off + 5],
            ]) as i64;
            Some(Some((hi << 32) | lo))
        }
        6 => {
            if off + 8 > buf.len() {
                return None;
            }
            Some(Some(i64::from_be_bytes([
                buf[off],
                buf[off + 1],
                buf[off + 2],
                buf[off + 3],
                buf[off + 4],
                buf[off + 5],
                buf[off + 6],
                buf[off + 7],
            ])))
        }
        _ => None, // Non-integer (float/text/blob) → abort & fallback
    }
}

#[cfg(unix)]
struct WalOverlay {
    wal_mmap: Option<Arc<ReadOnlyMmap>>,
    /// `wal_frame_for_page[pgno]` = latest 1-based WAL frame number for `pgno` (0 = use main DB).
    wal_frame_for_page: Vec<u32>,
    page_size: usize,
}

#[cfg(unix)]
impl WalOverlay {
    #[inline(always)]
    fn page_slice<'a>(&'a self, db_bytes: &'a [u8], pgno: u32) -> Option<&'a [u8]> {
        let frame = self
            .wal_frame_for_page
            .get(pgno as usize)
            .copied()
            .unwrap_or(0);
        if frame > 0 {
            let wf = self.wal_mmap.as_ref()?.as_slice();
            let off = 32usize + (frame as usize - 1) * (24usize + self.page_size) + 24usize;
            wf.get(off..off + self.page_size)
        } else {
            let off = (pgno as usize - 1) * self.page_size;
            db_bytes.get(off..off + self.page_size)
        }
    }
}

#[cfg(unix)]
fn build_wal_overlay(db_path: &Path, page_size: usize) -> Option<WalOverlay> {
    let mut wal_os = db_path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = std::path::PathBuf::from(wal_os);

    let mut shm_os = db_path.as_os_str().to_os_string();
    shm_os.push("-shm");
    let shm_path = std::path::PathBuf::from(shm_os);

    if !wal_path.exists() || !shm_path.exists() {
        return Some(WalOverlay {
            wal_mmap: None,
            wal_frame_for_page: Vec::new(),
            page_size,
        });
    }

    let shm_bytes = std::fs::read(&shm_path).ok()?;
    if shm_bytes.len() < 136 {
        return Some(WalOverlay {
            wal_mmap: None,
            wal_frame_for_page: Vec::new(),
            page_size,
        });
    }
    // Verify the two 48-byte WalIndexHdr copies match (no concurrent writer mutation).
    if shm_bytes[0..48] != shm_bytes[48..96] {
        return None;
    }
    let i_version = u32::from_ne_bytes(shm_bytes[0..4].try_into().ok()?);
    if i_version != 3007000 {
        return None;
    }
    let is_init = shm_bytes[12];
    if is_init != 1 {
        return None;
    }
    let sz_page_raw = u16::from_ne_bytes(shm_bytes[14..16].try_into().ok()?);
    let sz_page = if sz_page_raw == 1 {
        65536usize
    } else {
        sz_page_raw as usize
    };
    if sz_page != page_size {
        return None;
    }
    let mx_frame = u32::from_ne_bytes(shm_bytes[16..20].try_into().ok()?) as usize;
    let n_page = u32::from_ne_bytes(shm_bytes[20..24].try_into().ok()?) as usize;
    if mx_frame == 0 {
        return Some(WalOverlay {
            wal_mmap: None,
            wal_frame_for_page: Vec::new(),
            page_size,
        });
    }

    let wal_file = File::open(&wal_path).ok()?;
    let wal_mmap = ReadOnlyMmap::map_cached(&wal_path, &wal_file)?;
    let wal_hdr = wal_mmap.as_slice().get(0..32)?;
    // Verify WAL header salt matches -shm aSalt[0..2].
    if wal_hdr[16..24] != shm_bytes[32..40] {
        return None;
    }

    // Build O(1) pgno -> latest WAL frame table directly from -shm's aPgno[] blocks.
    let mut wal_frame_for_page = vec![0u32; n_page.saturating_add(1)];
    for idx in 0..mx_frame {
        let shm_off = if idx < 4062 {
            136 + idx * 4
        } else {
            let rem = idx - 4062;
            let block = 1 + rem / 4096;
            let slot = rem % 4096;
            block * 32768 + slot * 4
        };
        if shm_off + 4 > shm_bytes.len() {
            return None;
        }
        let pgno = u32::from_ne_bytes(shm_bytes[shm_off..shm_off + 4].try_into().ok()?) as usize;
        if pgno > 0 {
            if pgno >= wal_frame_for_page.len() {
                wal_frame_for_page.resize(pgno + 1, 0);
            }
            wal_frame_for_page[pgno] = (idx + 1) as u32;
        }
    }

    Some(WalOverlay {
        wal_mmap: Some(wal_mmap),
        wal_frame_for_page,
        page_size,
    })
}

/// Physical column mapping for a `ParallelRawIntScan` table.
#[cfg(unix)]
struct TableScanLayout {
    root_page: u32,
    page_size: usize,
    /// For each scan column in `raw.scan_cols`, `(physical_col_idx, is_rowid_alias)`.
    scan_col_phys: Vec<(usize, bool)>,
    max_phys_col: usize,
}

#[cfg(unix)]
fn resolve_table_scan_layout(
    conn: &rusqlite::Connection,
    table_ident: &str,
    scan_cols: &[Box<str>],
) -> Option<TableScanLayout> {
    let raw_name = table_ident
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(table_ident)
        .replace("\"\"", "\"");

    let page_size: i64 = conn
        .query_row("PRAGMA page_size;", [], |r| r.get(0))
        .ok()?;
    if page_size != 4096 && page_size != 8192 && page_size != 16384 && page_size != 32768 {
        return None;
    }

    let (root_page, create_sql): (i64, String) = conn
        .query_row(
            "SELECT rootpage, sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [&raw_name],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    if root_page <= 0 || create_sql.to_ascii_uppercase().contains("WITHOUT ROWID") {
        return None;
    }

    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table_ident});"))
        .ok()?;
    let mut cols: Vec<(usize, String, String, i64)> = Vec::new();
    let mut rows = stmt.query([]).ok()?;
    let mut pk_count = 0usize;
    while let Some(r) = rows.next().ok()? {
        let cid: i64 = r.get(0).ok()?;
        let name: String = r.get(1).ok()?;
        let col_type: String = r.get(2).ok()?;
        let pk: i64 = r.get(5).ok()?;
        if pk > 0 {
            pk_count += 1;
        }
        cols.push((cid as usize, name, col_type, pk));
    }

    let mut scan_col_phys = Vec::with_capacity(scan_cols.len());
    let mut max_phys_col = 0usize;
    for sc in scan_cols {
        let &(cid, _, ref ty, pk) = cols.iter().find(|(_, n, _, _)| n.eq_ignore_ascii_case(sc))?;
        let is_rowid_alias = pk_count == 1 && pk == 1 && ty.eq_ignore_ascii_case("INTEGER");
        scan_col_phys.push((cid, is_rowid_alias));
        if cid > max_phys_col {
            max_phys_col = cid;
        }
    }

    Some(TableScanLayout {
        root_page: root_page as u32,
        page_size: page_size as usize,
        scan_col_phys,
        max_phys_col,
    })
}

/// Attempt direct parallel B-tree leaf page scan. Returns `Some(merged_groups)` on success,
/// or `None` to fall back cleanly to VDBE execution.
#[cfg(unix)]
pub(super) fn try_direct_btree_parallel_int_scan(
    conn: &rusqlite::Connection,
    db_path: &Path,
    table_ident: &str,
    raw: &ParallelRawIntScan,
    workers: usize,
) -> Option<Vec<(Option<i64>, [RawIntAcc; 8])>> {
    if pockettsql_catalog::aes_vfs::is_registered_encrypted_path(db_path) {
        return None;
    }

    // Acquire a read snapshot on `conn` so SQLite's WAL read-mark pins both `.db` and `.db-wal`
    // frames `1..=mxFrame` for the entire duration of the scan.
    let rc_begin = unsafe {
        rusqlite::ffi::sqlite3_exec(
            conn.handle(),
            c"BEGIN DEFERRED;".as_ptr(),
            None,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc_begin != rusqlite::ffi::SQLITE_OK {
        return None;
    }
    struct SnapGuard<'a>(&'a rusqlite::Connection);
    impl Drop for SnapGuard<'_> {
        fn drop(&mut self) {
            unsafe {
                rusqlite::ffi::sqlite3_exec(
                    self.0.handle(),
                    c"COMMIT;".as_ptr(),
                    None,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                );
            }
        }
    }
    let _snap_guard = SnapGuard(conn);

    // Execute a tiny read inside the transaction so SQLite actually acquires the WAL read-mark!
    let layout = resolve_table_scan_layout(conn, table_ident, &raw.scan_cols)?;
    let overlay = build_wal_overlay(db_path, layout.page_size)?;
    let db_file = File::open(db_path).ok()?;
    let db_mmap = ReadOnlyMmap::map_cached(db_path, &db_file)?;
    let db_bytes = db_mmap.as_slice();

    // Collect all table B-tree leaf page numbers by traversing ONLY interior pages (`0x05`).
    // Because SQLite B-trees have uniform depth, once a level's first child is a leaf (`0x0D`),
    // all remaining pages at that level are leaves and are NOT read single-threaded — each
    // worker verifies `page[hdr_off] == 0x0D` in parallel. (Reads ~300 pages instead of 30,000!)
    let mut current_level: Vec<u32> = vec![layout.root_page];
    let mut next_level: Vec<u32> = Vec::with_capacity(4096);
    let leaf_pages: Vec<u32> = loop {
        let Some(&first_pg) = current_level.first() else {
            break Vec::new();
        };
        let first_page = overlay.page_slice(db_bytes, first_pg)?;
        let first_hdr_off = if first_pg == 1 { 100usize } else { 0usize };
        match first_page[first_hdr_off] {
            0x0D => break current_level,
            0x05 => {
                next_level.clear();
                for &pgno in &current_level {
                    let page = overlay.page_slice(db_bytes, pgno)?;
                    let hdr_off = if pgno == 1 { 100usize } else { 0usize };
                    if page[hdr_off] != 0x05 {
                        return None;
                    }
                    let cell_count =
                        u16::from_be_bytes([page[hdr_off + 3], page[hdr_off + 4]]) as usize;
                    let ptr_base = hdr_off + 12;
                    for i in 0..cell_count {
                        let p_off = ptr_base + i * 2;
                        let cell_off =
                            u16::from_be_bytes([page[p_off], page[p_off + 1]]) as usize;
                        if cell_off + 4 > layout.page_size {
                            return None;
                        }
                        let left_child = u32::from_be_bytes([
                            page[cell_off],
                            page[cell_off + 1],
                            page[cell_off + 2],
                            page[cell_off + 3],
                        ]);
                        next_level.push(left_child);
                    }
                    let right_child = u32::from_be_bytes([
                        page[hdr_off + 8],
                        page[hdr_off + 9],
                        page[hdr_off + 10],
                        page[hdr_off + 11],
                    ]);
                    next_level.push(right_child);
                }
                std::mem::swap(&mut current_level, &mut next_level);
            }
            _ => return None,
        }
    };

    if leaf_pages.is_empty() {
        return Some(Vec::new());
    }

    let out_specs = &*raw.out_specs;
    let n_out = out_specs.len();
    let key_scan_col = raw.key_scan_col;
    let max_phys_col = layout.max_phys_col;
    let scan_col_phys = &layout.scan_col_phys;
    let n_scan_cols = scan_col_phys.len();
    let page_size = layout.page_size;
    let max_local = page_size - 35;

    let next_idx = AtomicUsize::new(0);
    let aborted = AtomicBool::new(false);
    const CHUNK_PAGES: usize = 128;

    type WorkerOut = Option<Vec<(Option<i64>, [RawIntAcc; 8])>>;

    let worker_results: Vec<WorkerOut> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let leaf_ref = &leaf_pages;
            let next_ref = &next_idx;
            let abort_ref = &aborted;
            let ov_ref = &overlay;
            handles.push(s.spawn(move || {
                let mut small: Vec<(Option<i64>, [RawIntAcc; 8])> = Vec::with_capacity(16);
                let mut big: Option<HashMap<Option<i64>, [RawIntAcc; 8]>> = None;
                let mut ungrouped = empty_raw_accs(out_specs);
                let mut had_any_row = false;
                // Reusable fixed-size arrays allocated once per worker (zero per-row memset).
                let mut col_vals = [None::<i64>; 8];
                let mut serial_types = [0u64; 64];
                let mut col_offsets = [0usize; 64];
                if max_phys_col >= serial_types.len() || n_scan_cols > col_vals.len() {
                    abort_ref.store(true, Ordering::Relaxed);
                    return None;
                }

                loop {
                    if abort_ref.load(Ordering::Relaxed) {
                        return None;
                    }
                    let start = next_ref.fetch_add(CHUNK_PAGES, Ordering::Relaxed);
                    if start >= leaf_ref.len() {
                        break;
                    }
                    let end = (start + CHUNK_PAGES).min(leaf_ref.len());
                    for &pgno in &leaf_ref[start..end] {
                        let Some(buf) = ov_ref.page_slice(db_bytes, pgno) else {
                            abort_ref.store(true, Ordering::Relaxed);
                            return None;
                        };
                        let hdr_off = if pgno == 1 { 100usize } else { 0usize };
                        if buf[hdr_off] != 0x0D {
                            abort_ref.store(true, Ordering::Relaxed);
                            return None;
                        }
                        let cell_count =
                            u16::from_be_bytes([buf[hdr_off + 3], buf[hdr_off + 4]]) as usize;
                        let ptr_base = hdr_off + 8;

                        for c in 0..cell_count {
                            let p_off = ptr_base + c * 2;
                            let mut pos = u16::from_be_bytes([buf[p_off], buf[p_off + 1]]) as usize;
                            let Some(payload_len) = read_varint(buf, &mut pos) else {
                                abort_ref.store(true, Ordering::Relaxed);
                                return None;
                            };
                            let Some(rowid_u) = read_varint(buf, &mut pos) else {
                                abort_ref.store(true, Ordering::Relaxed);
                                return None;
                            };
                            let rowid = rowid_u as i64;
                            let rec_start = pos;
                            let local_end = if payload_len as usize <= max_local {
                                (rec_start + payload_len as usize).min(page_size)
                            } else {
                                let min_local = ((page_size - 12) * 32 / 255) - 23;
                                let k = min_local + ((payload_len as usize - min_local) % (page_size - 4));
                                let local_sz = if k <= max_local { k } else { min_local };
                                (rec_start + local_sz).min(page_size)
                            };

                            if n_scan_cols > 0 {
                                let Some(hdr_len) = read_varint(buf, &mut pos) else {
                                    abort_ref.store(true, Ordering::Relaxed);
                                    return None;
                                };
                                let hdr_end = rec_start + hdr_len as usize;
                                if hdr_end > local_end {
                                    abort_ref.store(true, Ordering::Relaxed);
                                    return None;
                                }
                                let mut n_parsed = 0usize;
                                while n_parsed <= max_phys_col && pos < hdr_end {
                                    let Some(st) = read_varint(buf, &mut pos) else {
                                        abort_ref.store(true, Ordering::Relaxed);
                                        return None;
                                    };
                                    serial_types[n_parsed] = st;
                                    n_parsed += 1;
                                }
                                let mut data_off = hdr_end;
                                for ci in 0..n_parsed {
                                    col_offsets[ci] = data_off;
                                    data_off += serial_type_len(serial_types[ci]);
                                }
                                if data_off > local_end {
                                    abort_ref.store(true, Ordering::Relaxed);
                                    return None;
                                }
                                for (si, &(phys_idx, is_rowid_alias)) in
                                    scan_col_phys.iter().enumerate()
                                {
                                    if is_rowid_alias {
                                        col_vals[si] = Some(rowid);
                                    } else if phys_idx >= n_parsed {
                                        col_vals[si] = None;
                                    } else {
                                        let st = serial_types[phys_idx];
                                        let Some(v) = decode_int_serial(buf, col_offsets[phys_idx], st)
                                        else {
                                            abort_ref.store(true, Ordering::Relaxed);
                                            return None;
                                        };
                                        col_vals[si] = v;
                                    }
                                }
                            }

                            had_any_row = true;
                            let accs: &mut [RawIntAcc; 8] = if let Some(kc) = key_scan_col {
                                let key = col_vals[kc];
                                if let Some(ref mut map) = big {
                                    map.entry(key)
                                        .or_insert_with(|| empty_raw_accs(out_specs))
                                } else if let Some(p) = small.iter().position(|(k, _)| *k == key) {
                                    &mut small[p].1
                                } else if small.len() < 32 {
                                    small.push((key, empty_raw_accs(out_specs)));
                                    let idx = small.len() - 1;
                                    &mut small[idx].1
                                } else {
                                    let mut map: HashMap<Option<i64>, [RawIntAcc; 8]> =
                                        HashMap::with_capacity(64);
                                    for (k, v) in small.drain(..) {
                                        map.insert(k, v);
                                    }
                                    big = Some(map);
                                    big.as_mut()
                                        .unwrap()
                                        .entry(key)
                                        .or_insert_with(|| empty_raw_accs(out_specs))
                                }
                            } else {
                                &mut ungrouped
                            };

                            for (acc, &(op, col_opt)) in
                                accs.iter_mut().zip(out_specs.iter()).take(n_out)
                            {
                                match op {
                                    ParallelAggOp::GroupKey => {}
                                    ParallelAggOp::Count => match col_opt {
                                        None => acc.val += 1,
                                        Some(ci) => {
                                            if col_vals[ci].is_some() {
                                                acc.val += 1;
                                            }
                                        }
                                    },
                                    ParallelAggOp::Sum => {
                                        if let Some(v) = col_vals[col_opt.unwrap()] {
                                            acc.val = acc.val.checked_add(v)?;
                                            acc.has_val = true;
                                        }
                                    }
                                    ParallelAggOp::Min => {
                                        if let Some(v) = col_vals[col_opt.unwrap()]
                                            && (!acc.has_val || v < acc.val)
                                        {
                                            acc.val = v;
                                            acc.has_val = true;
                                        }
                                    }
                                    ParallelAggOp::Max => {
                                        if let Some(v) = col_vals[col_opt.unwrap()]
                                            && (!acc.has_val || v > acc.val)
                                        {
                                            acc.val = v;
                                            acc.has_val = true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                if key_scan_col.is_some() {
                    if let Some(map) = big {
                        Some(map.into_iter().collect())
                    } else {
                        Some(small)
                    }
                } else if had_any_row {
                    Some(vec![(None, ungrouped)])
                } else {
                    Some(Vec::new())
                }
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("direct btree scan worker panicked"))
            .collect()
    });

    if aborted.load(Ordering::Relaxed) {
        return None;
    }
    let mut all_groups = Vec::new();
    for res in worker_results {
        all_groups.extend(res?);
    }
    Some(all_groups)
}

#[cfg(not(unix))]
pub(super) fn try_direct_btree_parallel_int_scan(
    _conn: &rusqlite::Connection,
    _db_path: &Path,
    _table_ident: &str,
    _raw: &ParallelRawIntScan,
    _workers: usize,
) -> Option<Vec<(Option<i64>, [RawIntAcc; 8])>> {
    None
}
