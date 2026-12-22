use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use pockettsql_catalog::Instance;
use pockettsql_engine::{CompiledRowSink, Engine, FastCellRef, FastRpcVal};
use pockettsql_server::{ServerOptions, ServerStorage, start_server_with_shutdown};
use pockettsql_tds::login7::decode_utf16le_into;
use pockettsql_tds::rpc::{RpcFastScratch, try_parse_sp_executesql_fast};
use pockettsql_tds::tokens::{encode_colmetadata_ext, encode_done, encode_fast_column_with_max_body};
use pockettsql_tds::{TdsClient, TdsClientConfig, TdsEncryptMode, TlsPolicy};
use pockettsql_types::{ColumnMeta, SqlValue};

thread_local! {
    static COUNT_ON_THREAD: Cell<bool> = const { Cell::new(false) };
}

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static ALLOC_BYTES: AtomicUsize = AtomicUsize::new(0);
static PERF_TEST_MUTEX: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct CountingAlloc;

// SAFETY: Delegates directly to `System`; atomic counters use `try_with` on thread-local
// storage so allocations/deallocations during TLS teardown or inside allocator hooks never allocate.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNT_ON_THREAD.try_with(|c| c.get()).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if COUNT_ON_THREAD.try_with(|c| c.get()).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
        }
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNT_ON_THREAD.try_with(|c| c.get()).unwrap_or(false) {
            ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
            ALLOC_BYTES.fetch_add(new_size, Ordering::Relaxed);
        }
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL_ALLOC: CountingAlloc = CountingAlloc;

struct AllocMeasureGuard;

impl AllocMeasureGuard {
    fn start() -> Self {
        ALLOC_COUNT.store(0, Ordering::SeqCst);
        ALLOC_BYTES.store(0, Ordering::SeqCst);
        COUNT_ON_THREAD.with(|c| c.set(true));
        Self
    }

    fn finish(self) -> (usize, usize) {
        COUNT_ON_THREAD.with(|c| c.set(false));
        std::mem::forget(self);
        (
            ALLOC_COUNT.load(Ordering::SeqCst),
            ALLOC_BYTES.load(Ordering::SeqCst),
        )
    }
}

impl Drop for AllocMeasureGuard {
    fn drop(&mut self) {
        let _ = COUNT_ON_THREAD.try_with(|c| c.set(false));
    }
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{prefix}_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct TestTdsSink<'a> {
    buf: &'a mut Vec<u8>,
    client_ce: bool,
    max_body: usize,
    rows: u64,
    aborted: bool,
}

impl CompiledRowSink for TestTdsSink<'_> {
    #[inline]
    fn on_columns(&mut self, cols: &[ColumnMeta]) {
        encode_colmetadata_ext(self.buf, cols, self.client_ce);
    }

    #[inline]
    fn on_columns_cached(
        &mut self,
        cols: &[ColumnMeta],
        wire_cache: &std::sync::OnceLock<Box<[u8]>>,
    ) {
        let bytes = wire_cache.get_or_init(|| {
            let mut tmp = Vec::with_capacity(cols.len() * 32 + 16);
            encode_colmetadata_ext(&mut tmp, cols, self.client_ce);
            tmp.into_boxed_slice()
        });
        self.buf.extend_from_slice(bytes);
    }

    #[inline]
    fn on_row_start(&mut self) {
        self.buf.push(0xD1);
        self.rows += 1;
    }

    #[inline]
    fn on_cell(&mut self, col: &ColumnMeta, cell: FastCellRef<'_>) {
        encode_fast_column_with_max_body(self.buf, col, cell, self.max_body).unwrap();
        if self.rows > 64 || self.buf.len() > 65_536 {
            self.aborted = true;
        }
    }

    #[inline]
    fn should_abort(&self) -> bool {
        self.aborted
    }
}

fn encode_utf16le_vec(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len() * 2);
    for u in s.encode_utf16() {
        out.extend_from_slice(&u.to_le_bytes());
    }
    out
}

fn push_rpc_param_hdr(buf: &mut Vec<u8>, name: &str) {
    let chars: Vec<u16> = name.encode_utf16().collect();
    buf.push(chars.len() as u8);
    for u in chars {
        buf.extend_from_slice(&u.to_le_bytes());
    }
    buf.push(0x00); // status flags: input, unencrypted
}

fn push_rpc_nvarchar(buf: &mut Vec<u8>, name: &str, max_len: u16, val: &str) {
    push_rpc_param_hdr(buf, name);
    buf.push(0xE7); // NVARCHARTYPE
    buf.extend_from_slice(&max_len.to_le_bytes());
    buf.extend_from_slice(&[0x09, 0x04, 0xD0, 0x00, 0x34]); // default collation
    let raw = encode_utf16le_vec(val);
    buf.extend_from_slice(&(raw.len() as u16).to_le_bytes());
    buf.extend_from_slice(&raw);
}

fn push_rpc_int(buf: &mut Vec<u8>, name: &str, val: i32) {
    push_rpc_param_hdr(buf, name);
    buf.push(0x26); // INTNTYPE
    buf.push(4);
    buf.push(4);
    buf.extend_from_slice(&val.to_le_bytes());
}

fn build_sp_executesql_rpc(stmt_sql: &str, pdef_sql: &str, id_val: i32, name_val: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    // ProcID = 10 (sp_executesql)
    payload.extend_from_slice(&0xFFFFu16.to_le_bytes());
    payload.extend_from_slice(&10u16.to_le_bytes());
    // OptionFlags = 0
    payload.extend_from_slice(&0u16.to_le_bytes());
    push_rpc_nvarchar(&mut payload, "@stmt", 4000, stmt_sql);
    push_rpc_nvarchar(&mut payload, "@params", 4000, pdef_sql);
    push_rpc_int(&mut payload, "@p0", id_val);
    push_rpc_nvarchar(&mut payload, "@p1", 64, name_val);
    payload
}

#[cfg(target_os = "macos")]
fn get_process_rss_bytes() -> usize {
    #[repr(C)]
    #[derive(Default)]
    struct MachTaskBasicInfo {
        virtual_size: u64,
        resident_size: u64,
        resident_size_max: u64,
        user_time: [i32; 2],
        system_time: [i32; 2],
        policy: i32,
        suspend_count: i32,
    }
    const MACH_TASK_BASIC_INFO: i32 = 20;
    const MACH_TASK_BASIC_INFO_COUNT: u32 =
        (std::mem::size_of::<MachTaskBasicInfo>() / std::mem::size_of::<i32>()) as u32;

    unsafe extern "C" {
        static mach_task_self_: u32;
        fn task_info(
            target_task: u32,
            flavor: i32,
            task_info_out: *mut MachTaskBasicInfo,
            task_info_out_cnt: *mut u32,
        ) -> i32;
    }

    let mut info = MachTaskBasicInfo::default();
    let mut count = MACH_TASK_BASIC_INFO_COUNT;
    let rc = unsafe { task_info(mach_task_self_, MACH_TASK_BASIC_INFO, &mut info, &mut count) };
    if rc == 0 {
        info.resident_size as usize
    } else {
        0
    }
}

#[cfg(target_os = "linux")]
fn get_process_rss_bytes() -> usize {
    let Ok(statm) = std::fs::read_to_string("/proc/self/statm") else {
        return 0;
    };
    let pages: usize = statm
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    pages * 4096
}

#[cfg(target_os = "windows")]
fn get_process_rss_bytes() -> usize {
    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
        fn K32GetProcessMemoryInfo(
            process: *mut std::ffi::c_void,
            ppsmem_counters: *mut ProcessMemoryCounters,
            cb: u32,
        ) -> i32;
    }

    let mut counters = ProcessMemoryCounters {
        cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
        ..Default::default()
    };
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb)
    };
    if ok != 0 {
        counters.working_set_size
    } else {
        0
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
fn get_process_rss_bytes() -> usize {
    0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zero_alloc_steady_state_tds_select_and_sp_executesql() {
    let _serial_guard = PERF_TEST_MUTEX.lock().await;
    let dir = TempDirGuard::new("pockettsql_zero_alloc");
    let instance = Arc::new(Instance::open_dir(&dir.0).unwrap());
    let engine = Engine::new(Arc::clone(&instance));
    let mut session = engine.open_session("master", "sa").unwrap();

    session
        .execute_batch(
            "CREATE TABLE dbo.Items (
                Id INT PRIMARY KEY,
                BigV BIGINT NOT NULL,
                Name NVARCHAR(64) NOT NULL,
                Amt DECIMAL(12, 2) NOT NULL,
                Uid UNIQUEIDENTIFIER NOT NULL,
                Active BIT NOT NULL
            );
            INSERT INTO dbo.Items VALUES
                (1, 9000000000001, N'alpha', 123.45, '11111111-2222-3333-4444-555555555555', 1),
                (2, 9000000000002, N'beta',  678.90, 'aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee', 0);",
        )
        .unwrap();

    let batch_sql = "SELECT Id, BigV, Name, Amt, Uid, Active FROM dbo.Items WHERE Id = 1";
    let batch_wire = encode_utf16le_vec(batch_sql);

    let rpc_stmt = "SELECT Id, BigV, Name, Amt, Uid, Active FROM dbo.Items WHERE Id = @p0 AND Name = @p1";
    let rpc_pdef = "@p0 INT, @p1 NVARCHAR(64)";
    let rpc_wire = build_sp_executesql_rpc(rpc_stmt, rpc_pdef, 1, "alpha");

    let mut sql_scratch = String::with_capacity(512);
    let mut resp_buf = Vec::with_capacity(4096);
    let mut rpc_scratch = RpcFastScratch::with_default_cap();
    let max_body = 4088usize;

    // Warm up caches, prepared statement cache, QueryStore entries, and scratch capacities.
    for _ in 0..8 {
        sql_scratch.clear();
        decode_utf16le_into(&batch_wire, &mut sql_scratch);
        resp_buf.clear();
        let mut sink = TestTdsSink {
            buf: &mut resp_buf,
            client_ce: false,
            max_body,
            rows: 0,
            aborted: false,
        };
        let rows = session
            .execute_compiled_select_streaming(&sql_scratch, "", &[], false, &mut sink)
            .unwrap();
        assert_eq!(rows, Some(1));
        encode_done(&mut resp_buf, 0xFD, 0x0010, 0x00C1, 1);
        assert!(!resp_buf.is_empty());

        let fast_exec = try_parse_sp_executesql_fast(&rpc_wire, &mut rpc_scratch).unwrap();
        let mut stack_args = [("", FastRpcVal::Null); 32];
        let n_args = fast_exec.fill_args(&mut stack_args);
        resp_buf.clear();
        let mut sink = TestTdsSink {
            buf: &mut resp_buf,
            client_ce: false,
            max_body,
            rows: 0,
            aborted: false,
        };
        let rows = session
            .execute_compiled_select_streaming(
                fast_exec.stmt_sql,
                fast_exec.pdef_sql,
                &stack_args[..n_args],
                false,
                &mut sink,
            )
            .unwrap();
        assert_eq!(rows, Some(1));
        encode_done(&mut resp_buf, 0xFF, 0x0011, 0x00C1, 1);
        encode_done(&mut resp_buf, 0xFE, 0x0000, 0x00E0, 0);
        assert!(!resp_buf.is_empty());
    }

    let mut total_rows = 0u64;
    let mut last_batch_len = 0usize;
    let mut last_rpc_len = 0usize;

    let guard = AllocMeasureGuard::start();
    for _ in 0..1000 {
        // 1) Plain SqlBatch zero-alloc path
        sql_scratch.clear();
        decode_utf16le_into(&batch_wire, &mut sql_scratch);
        resp_buf.clear();
        {
            let mut sink = TestTdsSink {
                buf: &mut resp_buf,
                client_ce: false,
                max_body,
                rows: 0,
                aborted: false,
            };
            if let Ok(Some(r)) =
                session.execute_compiled_select_streaming(&sql_scratch, "", &[], false, &mut sink)
            {
                total_rows += r;
            }
        }
        encode_done(&mut resp_buf, 0xFD, 0x0010, 0x00C1, 1);
        last_batch_len = resp_buf.len();

        // 2) Parameterized sp_executesql RPC zero-alloc path
        if let Some(fast_exec) = try_parse_sp_executesql_fast(&rpc_wire, &mut rpc_scratch) {
            let mut stack_args = [("", FastRpcVal::Null); 32];
            let n_args = fast_exec.fill_args(&mut stack_args);
            resp_buf.clear();
            {
                let mut sink = TestTdsSink {
                    buf: &mut resp_buf,
                    client_ce: false,
                    max_body,
                    rows: 0,
                    aborted: false,
                };
                if let Ok(Some(r)) = session.execute_compiled_select_streaming(
                    fast_exec.stmt_sql,
                    fast_exec.pdef_sql,
                    &stack_args[..n_args],
                    false,
                    &mut sink,
                ) {
                    total_rows += r;
                }
            }
            encode_done(&mut resp_buf, 0xFF, 0x0011, 0x00C1, 1);
            encode_done(&mut resp_buf, 0xFE, 0x0000, 0x00E0, 0);
            last_rpc_len = resp_buf.len();
        }
    }
    let (alloc_count, alloc_bytes) = guard.finish();

    println!(
        "[perf_zero_alloc_test] 2000 steady-state queries (1000 SqlBatch + 1000 sp_executesql RPC): total_rows={total_rows}, alloc_count={alloc_count}, alloc_bytes={alloc_bytes}"
    );
    assert_eq!(total_rows, 2000);
    assert!(last_batch_len > 0 && last_rpc_len > 0);
    assert_eq!(
        alloc_count, 0,
        "Expected 0 heap allocations in steady-state OLTP fast path, got {alloc_count} ({alloc_bytes} bytes)"
    );
    assert_eq!(alloc_bytes, 0);

    // Drop direct Session/Engine cleanly before starting live TCP server over the same directory.
    drop(session);
    drop(engine);
    drop(instance);

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (addr, _health, srv_handle) = start_server_with_shutdown(
        ServerOptions {
            storage: ServerStorage::Directory(dir.0.clone()),
            sa_password: Some("PerfPass!2026".to_string()),
            tls_policy: TlsPolicy::Optional,
            ..Default::default()
        },
        shutdown_rx,
    )
    .await
    .unwrap();

    let mut cfg = TdsClientConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        user: "sa".to_string(),
        password: "PerfPass!2026".to_string(),
        database: "master".to_string(),
        encrypt: TdsEncryptMode::Disable,
        trust_server_certificate: true,
        connect_timeout: Duration::from_secs(10),
        query_timeout: Duration::from_secs(30),
        ..Default::default()
    };
    cfg.app_name = "perf_zero_alloc_test".to_string();

    let mut client = TdsClient::connect(cfg).await.unwrap();
    let rs_batch = client.query(batch_sql).await.unwrap();
    assert_eq!(rs_batch.rows.len(), 1);
    assert_eq!(rs_batch.rows[0][0], SqlValue::Int(1));
    assert_eq!(rs_batch.rows[0][1], SqlValue::BigInt(9_000_000_000_001));
    assert_eq!(rs_batch.rows[0][2], SqlValue::String("alpha".to_string()));
    assert_eq!(rs_batch.rows[0][3].to_display_string(), "123.45");
    assert_eq!(
        rs_batch.rows[0][4].to_display_string().to_ascii_lowercase(),
        "11111111-2222-3333-4444-555555555555"
    );
    assert_eq!(rs_batch.rows[0][5], SqlValue::Bit(true));

    let rs_exec = client
        .query("EXEC sp_executesql N'SELECT Id, BigV, Name, Amt, Uid, Active FROM dbo.Items WHERE Id = @p0 AND Name = @p1', N'@p0 INT, @p1 NVARCHAR(64)', @p0 = 1, @p1 = N'alpha'")
        .await
        .unwrap();
    assert_eq!(rs_exec.rows, rs_batch.rows);

    drop(client);
    let _ = shutdown_tx.send(true);
    let _ = srv_handle.await;
}

async fn run_mixed_client_wave(
    mut client: TdsClient,
    conn_idx: usize,
    iters: usize,
    stride: usize,
) -> TdsClient {
    for i in 0..iters {
        let id = ((conn_idx * stride + i) % 5000) + 1;
        if i % 100 == 99 || (iters <= 400 && i == 0) {
            let rs = client
                .query("SELECT Body FROM dbo.BigPayloads WHERE Id = 1")
                .await
                .unwrap();
            assert_eq!(rs.rows.len(), 1);
        } else if i % 5 == 0 {
            let sql = format!(
                "EXEC sp_executesql N'SELECT Id, Val, Payload FROM dbo.BenchItems WHERE Id = @id', N'@id INT', @id = {id}"
            );
            let rs = client.query(&sql).await.unwrap();
            assert_eq!(rs.rows.len(), 1);
        } else {
            let sql = format!("SELECT Id, Val, Payload FROM dbo.BenchItems WHERE Id = {id}");
            let rs = client.query(&sql).await.unwrap();
            assert_eq!(rs.rows.len(), 1);
        }
    }
    client
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn high_concurrency_flat_rss_and_throughput() {
    let _serial_guard = PERF_TEST_MUTEX.lock().await;
    let dir = TempDirGuard::new("pockettsql_flat_rss");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (addr, _health, srv_handle) = start_server_with_shutdown(
        ServerOptions {
            storage: ServerStorage::Directory(dir.0.clone()),
            sa_password: Some("PerfPass!2026".to_string()),
            tls_policy: TlsPolicy::Optional,
            ..Default::default()
        },
        shutdown_rx,
    )
    .await
    .unwrap();

    let client_cfg = TdsClientConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        user: "sa".to_string(),
        password: "PerfPass!2026".to_string(),
        database: "master".to_string(),
        encrypt: TdsEncryptMode::Disable,
        trust_server_certificate: true,
        connect_timeout: Duration::from_secs(15),
        query_timeout: Duration::from_secs(60),
        ..Default::default()
    };

    // Seed 5,000-row table + a >96 KiB payload row to exercise buffer shrinking.
    {
        let mut setup = TdsClient::connect(client_cfg.clone()).await.unwrap();
        setup
            .query(
                "CREATE TABLE dbo.BenchItems (
                    Id INT PRIMARY KEY,
                    Val INT NOT NULL,
                    Payload NVARCHAR(200) NOT NULL
                );
                CREATE TABLE dbo.BigPayloads (
                    Id INT PRIMARY KEY,
                    Body NVARCHAR(MAX) NOT NULL
                );",
            )
            .await
            .unwrap();
        setup
            .query(
                ";WITH N AS (
                    SELECT 1 AS n
                    UNION ALL
                    SELECT n + 1 FROM N WHERE n < 5000
                )
                INSERT INTO dbo.BenchItems (Id, Val, Payload)
                SELECT n, n * 7, CONCAT(N'item_', CAST(n AS NVARCHAR(16)))
                FROM N
                OPTION (MAXRECURSION 5000);",
            )
            .await
            .unwrap();
        let big_body = "X".repeat(98_304);
        setup
            .query(&format!(
                "INSERT INTO dbo.BigPayloads (Id, Body) VALUES (1, N'{big_body}');"
            ))
            .await
            .unwrap();
    }

    const CONNS: usize = 64;
    const WARMUP_PER_CONN: usize = 400;
    const LOAD_PER_CONN: usize = 500;

    let mut clients = Vec::with_capacity(CONNS);
    for _ in 0..CONNS {
        clients.push(TdsClient::connect(client_cfg.clone()).await.unwrap());
    }

    // Wave 1: Warmup across all 64 persistent connections
    let mut warmup_set = tokio::task::JoinSet::new();
    for (idx, client) in clients.into_iter().enumerate() {
        warmup_set.spawn(run_mixed_client_wave(client, idx, WARMUP_PER_CONN, 53));
    }

    let mut warm_clients = Vec::with_capacity(CONNS);
    while let Some(res) = warmup_set.join_next().await {
        warm_clients.push(res.unwrap());
    }

    let rss_after_warmup = get_process_rss_bytes();

    // Wave 2: 64 concurrent connections × 500 queries = 32,000 queries
    let load_start = Instant::now();
    let mut load_set = tokio::task::JoinSet::new();
    for (idx, client) in warm_clients.into_iter().enumerate() {
        load_set.spawn(run_mixed_client_wave(client, idx, LOAD_PER_CONN, 53));
    }

    let mut done_clients = Vec::with_capacity(CONNS);
    while let Some(res) = load_set.join_next().await {
        done_clients.push(res.unwrap());
    }
    let elapsed = load_start.elapsed();
    let rss_after_load = get_process_rss_bytes();
    let total_queries = CONNS * LOAD_PER_CONN;
    let qps = total_queries as f64 / elapsed.as_secs_f64();
    let rss_delta_bytes = rss_after_load.saturating_sub(rss_after_warmup);

    println!(
        "[perf_zero_alloc_test] 64-conn RSS warmup={} KiB, post_load={} KiB, delta={} KiB, queries={total_queries}, elapsed={:.3}s, qps={qps:.1}",
        rss_after_warmup / 1024,
        rss_after_load / 1024,
        rss_delta_bytes / 1024,
        elapsed.as_secs_f64()
    );

    // Wave 3: Pure OLTP 64-conn (no 196 KiB BigPayloads) to isolate OLTP TCP throughput
    let pure_start = Instant::now();
    let mut pure_set = tokio::task::JoinSet::new();
    for (idx, mut client) in done_clients.into_iter().enumerate() {
        pure_set.spawn(async move {
            for i in 0..LOAD_PER_CONN {
                let id = ((idx * 53 + i) % 5000) + 1;
                let sql = format!("SELECT Id, Val, Payload FROM dbo.BenchItems WHERE Id = {id}");
                let rs = client.query(&sql).await.unwrap();
                debug_assert_eq!(rs.rows.len(), 1);
            }
            client
        });
    }
    let mut done_pure = Vec::with_capacity(CONNS);
    while let Some(res) = pure_set.join_next().await {
        done_pure.push(res.unwrap());
    }
    let pure_elapsed = pure_start.elapsed();
    let pure_qps = total_queries as f64 / pure_elapsed.as_secs_f64();
    println!(
        "[perf_zero_alloc_test] 64-conn PURE-OLTP TCP: queries={total_queries}, elapsed={:.3}s, qps={pure_qps:.1}",
        pure_elapsed.as_secs_f64()
    );

    drop(done_pure);
    let _ = shutdown_tx.send(true);
    let _ = srv_handle.await;

    // Raw TCP 64-conn loopback echo ceiling on this exact 8-thread Tokio runtime
    {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = listener.local_addr().unwrap();
        let accept_task = tokio::spawn(async move {
            let mut tasks = Vec::new();
            for _ in 0..CONNS {
                let (mut s, _) = listener.accept().await.unwrap();
                let _ = s.set_nodelay(true);
                tasks.push(tokio::spawn(async move {
                    let mut buf = [0u8; 256];
                    loop {
                        let n = match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        if s.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                    }
                }));
            }
            tasks
        });
        let mut echo_clients = Vec::with_capacity(CONNS);
        for _ in 0..CONNS {
            let s = tokio::net::TcpStream::connect(echo_addr).await.unwrap();
            let _ = s.set_nodelay(true);
            echo_clients.push(s);
        }
        let _srv_tasks = accept_task.await.unwrap();
        let echo_start = Instant::now();
        let mut echo_set = tokio::task::JoinSet::new();
        for mut s in echo_clients {
            echo_set.spawn(async move {
                let req = [0x41u8; 140];
                let mut resp = [0u8; 140];
                for _ in 0..LOAD_PER_CONN {
                    s.write_all(&req).await.unwrap();
                    s.read_exact(&mut resp).await.unwrap();
                }
            });
        }
        while let Some(r) = echo_set.join_next().await {
            r.unwrap();
        }
        let echo_elapsed = echo_start.elapsed();
        let echo_qps = total_queries as f64 / echo_elapsed.as_secs_f64();
        println!(
            "[perf_zero_alloc_test] 64-conn RAW-TCP-ECHO ceiling: queries={total_queries}, elapsed={:.3}s, qps={echo_qps:.1} (pockettsql pure-OLTP = {:.1}% of raw TCP echo!)",
            echo_elapsed.as_secs_f64(),
            (pure_qps / echo_qps) * 100.0,
        );
    }

    assert!(
        rss_after_warmup > 0 && rss_after_load > 0,
        "RSS measurement failed: warmup={rss_after_warmup}, post_load={rss_after_load}"
    );
    assert!(
        rss_delta_bytes < 12 * 1024 * 1024,
        "Expected RSS growth across 64 concurrent connections < 12 MiB, got {} bytes",
        rss_delta_bytes
    );
}

struct NullBenchSink {
    rows: u64,
    checksum: u64,
}

impl CompiledRowSink for NullBenchSink {
    #[inline]
    fn on_columns(&mut self, _cols: &[ColumnMeta]) {}
    #[inline]
    fn on_columns_cached(
        &mut self,
        _cols: &[ColumnMeta],
        _wire_cache: &std::sync::OnceLock<Box<[u8]>>,
    ) {}
    #[inline]
    fn on_row_start(&mut self) {
        self.rows += 1;
    }
    #[inline]
    fn on_cell(&mut self, _col: &ColumnMeta, cell: FastCellRef<'_>) {
        match cell {
            FastCellRef::Int(v) => self.checksum = self.checksum.wrapping_add(v as u64),
            FastCellRef::Str(s) => self.checksum = self.checksum.wrapping_add(s.len() as u64),
            _ => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn raw_sqlite_vs_pockettsql_engine_qps() {
    let _serial_guard = PERF_TEST_MUTEX.lock().await;
    let dir = TempDirGuard::new("pockettsql_vs_raw");
    let instance = Arc::new(Instance::open_dir(&dir.0).unwrap());
    let engine = Arc::new(Engine::new(Arc::clone(&instance)));

    {
        let mut setup = engine.open_session("master", "sa").unwrap();
        setup
            .execute_batch(
                "CREATE TABLE dbo.BenchItems (
                    Id INT PRIMARY KEY,
                    Val INT NOT NULL,
                    Payload NVARCHAR(200) NOT NULL
                );
                ;WITH N AS (
                    SELECT 1 AS n
                    UNION ALL
                    SELECT n + 1 FROM N WHERE n < 5000
                )
                INSERT INTO dbo.BenchItems (Id, Val, Payload)
                SELECT n, n * 7, CONCAT(N'item_', CAST(n AS NVARCHAR(16)))
                FROM N
                OPTION (MAXRECURSION 5000);
                CHECKPOINT;",
            )
            .unwrap();
    }

    let db_path = dir.0.join("master.db");
    const ITERS_1T: usize = 50_000;
    const THREADS: usize = 8;
    const ITERS_MT: usize = 25_000;

    // 1) Raw rusqlite (1 thread, prepared stmt, reading all 3 columns)
    let raw_1t_qps = {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        let _ = conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA cache_size = -16000; PRAGMA temp_store = MEMORY;");
        let mut stmt = conn
            .prepare_cached("SELECT \"Id\", \"Val\", \"Payload\" FROM \"dbo__BenchItems\" WHERE \"Id\" = ?1")
            .unwrap();
        let mut checksum = 0u64;
        let t0 = Instant::now();
        for i in 0..ITERS_1T {
            let id = ((i % 5000) + 1) as i64;
            let mut rows = stmt.query([id]).unwrap();
            while let Some(r) = rows.next().unwrap() {
                let c0: i64 = r.get_unwrap(0);
                let c1: i64 = r.get_unwrap(1);
                let c2 = r.get_ref_unwrap(2).as_str().unwrap().len() as u64;
                checksum = checksum.wrapping_add(c0 as u64 + c1 as u64 + c2);
            }
        }
        let dt = t0.elapsed();
        assert!(checksum > 0);
        ITERS_1T as f64 / dt.as_secs_f64()
    };

    // 2) pockettsql Engine RPC (1 thread, parameterized sp_executesql)
    let pockettsql_rpc_1t_qps = {
        let mut sess = engine.open_session("master", "sa").unwrap();
        let stmt_sql = "SELECT Id, Val, Payload FROM dbo.BenchItems WHERE Id = @id";
        let pdef_sql = "@id INT";
        let mut sink = NullBenchSink { rows: 0, checksum: 0 };
        for i in 0..16 {
            let args = [("@id", FastRpcVal::Int((i % 5000 + 1) as i64))];
            let r = sess.execute_compiled_select_streaming(stmt_sql, pdef_sql, &args, false, &mut sink).unwrap();
            assert_eq!(r, Some(1));
        }
        sink.rows = 0;
        let t0 = Instant::now();
        for i in 0..ITERS_1T {
            let id = ((i % 5000) + 1) as i64;
            let args = [("@id", FastRpcVal::Int(id))];
            let r = sess.execute_compiled_select_streaming(stmt_sql, pdef_sql, &args, false, &mut sink).unwrap();
            debug_assert_eq!(r, Some(1));
        }
        let dt = t0.elapsed();
        assert_eq!(sink.rows, ITERS_1T as u64);
        assert!(sink.checksum > 0);
        ITERS_1T as f64 / dt.as_secs_f64()
    };

    // 3) pockettsql Engine Ad-hoc SqlBatch (1 thread, Simple Parameterization)
    let pockettsql_adhoc_1t_qps = {
        let mut sess = engine.open_session("master", "sa").unwrap();
        let queries: Vec<String> = (1..=5000)
            .map(|id| format!("SELECT Id, Val, Payload FROM dbo.BenchItems WHERE Id = {id}"))
            .collect();
        let mut sink = NullBenchSink { rows: 0, checksum: 0 };
        for q in &queries[..16] {
            let r = sess.execute_compiled_select_streaming(q, "", &[], false, &mut sink).unwrap();
            assert_eq!(r, Some(1));
        }
        sink.rows = 0;
        let t0 = Instant::now();
        for i in 0..ITERS_1T {
            let q = &queries[i % 5000];
            let r = sess.execute_compiled_select_streaming(q, "", &[], false, &mut sink).unwrap();
            debug_assert_eq!(r, Some(1));
        }
        let dt = t0.elapsed();
        assert_eq!(sink.rows, ITERS_1T as u64);
        ITERS_1T as f64 / dt.as_secs_f64()
    };

    // 4) Raw rusqlite (8 threads parallel)
    let raw_8t_qps = {
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(THREADS);
        for tid in 0..THREADS {
            let p = db_path.clone();
            handles.push(std::thread::spawn(move || {
                let conn = rusqlite::Connection::open(&p).unwrap();
                let _ = conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA cache_size = -16000; PRAGMA temp_store = MEMORY;");
                let mut stmt = conn
                    .prepare_cached("SELECT \"Id\", \"Val\", \"Payload\" FROM \"dbo__BenchItems\" WHERE \"Id\" = ?1")
                    .unwrap();
                let mut checksum = 0u64;
                for i in 0..ITERS_MT {
                    let id = (((tid * 53 + i) % 5000) + 1) as i64;
                    let mut rows = stmt.query([id]).unwrap();
                    while let Some(r) = rows.next().unwrap() {
                        let c0: i64 = r.get_unwrap(0);
                        let c1: i64 = r.get_unwrap(1);
                        let c2 = r.get_ref_unwrap(2).as_str().unwrap().len() as u64;
                        checksum = checksum.wrapping_add(c0 as u64 + c1 as u64 + c2);
                    }
                }
                checksum
            }));
        }
        for h in handles {
            assert!(h.join().unwrap() > 0);
        }
        (THREADS * ITERS_MT) as f64 / t0.elapsed().as_secs_f64()
    };

    // 4b) Raw rusqlite (8 threads parallel inside BEGIN DEFERRED + mmap_size)
    let raw_8t_tx_qps = {
        let mut conns: Vec<_> = (0..THREADS)
            .map(|_| {
                let conn = rusqlite::Connection::open(&db_path).unwrap();
                let _ = conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA cache_size = -16000; PRAGMA temp_store = MEMORY; PRAGMA mmap_size = 268435456;");
                conn
            })
            .collect();
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(THREADS);
        for (tid, conn) in conns.drain(..).enumerate() {
            handles.push(std::thread::spawn(move || {
                conn.execute_batch("BEGIN DEFERRED;").unwrap();
                let mut stmt = conn
                    .prepare_cached("SELECT \"Id\", \"Val\", \"Payload\" FROM \"dbo__BenchItems\" WHERE \"Id\" = ?1")
                    .unwrap();
                let mut checksum = 0u64;
                for i in 0..ITERS_MT {
                    let id = (((tid * 53 + i) % 5000) + 1) as i64;
                    let mut rows = stmt.query([id]).unwrap();
                    while let Some(r) = rows.next().unwrap() {
                        let c0: i64 = r.get_unwrap(0);
                        let c1: i64 = r.get_unwrap(1);
                        let c2 = r.get_ref_unwrap(2).as_str().unwrap().len() as u64;
                        checksum = checksum.wrapping_add(c0 as u64 + c1 as u64 + c2);
                    }
                }
                let _ = conn.execute_batch("COMMIT;");
                checksum
            }));
        }
        for h in handles {
            assert!(h.join().unwrap() > 0);
        }
        (THREADS * ITERS_MT) as f64 / t0.elapsed().as_secs_f64()
    };

    // 5) pockettsql Engine RPC (8 threads parallel)
    let pockettsql_rpc_8t_qps = {
        let mut sessions: Vec<_> = (0..THREADS)
            .map(|_| {
                let mut s = engine.open_session("master", "sa").unwrap();
                let mut sink = NullBenchSink { rows: 0, checksum: 0 };
                let args = [("@id", FastRpcVal::Int(1))];
                let _ = s.execute_compiled_select_streaming(
                    "SELECT Id, Val, Payload FROM dbo.BenchItems WHERE Id = @id",
                    "@id INT",
                    &args,
                    false,
                    &mut sink,
                );
                s
            })
            .collect();
        let t0 = Instant::now();
        let mut handles = Vec::with_capacity(THREADS);
        for (tid, mut sess) in sessions.drain(..).enumerate() {
            handles.push(std::thread::spawn(move || {
                let stmt_sql = "SELECT Id, Val, Payload FROM dbo.BenchItems WHERE Id = @id";
                let pdef_sql = "@id INT";
                let mut sink = NullBenchSink { rows: 0, checksum: 0 };
                for i in 0..ITERS_MT {
                    let id = (((tid * 53 + i) % 5000) + 1) as i64;
                    let args = [("@id", FastRpcVal::Int(id))];
                    let r = sess.execute_compiled_select_streaming(stmt_sql, pdef_sql, &args, false, &mut sink).unwrap();
                    debug_assert_eq!(r, Some(1));
                }
                sink.checksum
            }));
        }
        for h in handles {
            assert!(h.join().unwrap() > 0);
        }
        (THREADS * ITERS_MT) as f64 / t0.elapsed().as_secs_f64()
    };

    println!(
        "[raw_vs_pockettsql] 1T: raw_sqlite={raw_1t_qps:.0} QPS | pockettsql_rpc={pockettsql_rpc_1t_qps:.0} QPS ({:.1}%) | pockettsql_adhoc={pockettsql_adhoc_1t_qps:.0} QPS ({:.1}%)",
        (pockettsql_rpc_1t_qps / raw_1t_qps) * 100.0,
        (pockettsql_adhoc_1t_qps / raw_1t_qps) * 100.0,
    );
    println!(
        "[raw_vs_pockettsql] 8T: raw_sqlite_autocommit={raw_8t_qps:.0} QPS | raw_sqlite_snap={raw_8t_tx_qps:.0} QPS | pockettsql_rpc={pockettsql_rpc_8t_qps:.0} QPS ({:.1}% of snap)",
        (pockettsql_rpc_8t_qps / raw_8t_tx_qps) * 100.0,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn write_qps_and_tls_64conn_benchmark() {
    let _serial_guard = PERF_TEST_MUTEX.lock().await;
    let dir = TempDirGuard::new("pockettsql_write_tls");
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let (addr, _health, srv_handle) = start_server_with_shutdown(
        ServerOptions {
            storage: ServerStorage::Directory(dir.0.clone()),
            sa_password: Some("PerfPass!2026".to_string()),
            tls_policy: TlsPolicy::Optional,
            ..Default::default()
        },
        shutdown_rx,
    )
    .await
    .unwrap();

    let plain_cfg = TdsClientConfig {
        host: "127.0.0.1".to_string(),
        port: addr.port(),
        user: "sa".to_string(),
        password: "PerfPass!2026".to_string(),
        database: "master".to_string(),
        encrypt: TdsEncryptMode::Disable,
        trust_server_certificate: true,
        connect_timeout: Duration::from_secs(15),
        query_timeout: Duration::from_secs(60),
        ..Default::default()
    };

    {
        let mut setup = TdsClient::connect(plain_cfg.clone()).await.unwrap();
        setup
            .query(
                "CREATE TABLE dbo.WriteBench (
                    Id INT PRIMARY KEY,
                    Val INT NOT NULL,
                    Tag NVARCHAR(64) NOT NULL
                );
                CREATE TABLE dbo.TlsBench (
                    Id INT PRIMARY KEY,
                    Val INT NOT NULL,
                    Payload NVARCHAR(100) NOT NULL
                );
                ;WITH N AS (
                    SELECT 1 AS n UNION ALL SELECT n + 1 FROM N WHERE n < 2000
                )
                INSERT INTO dbo.TlsBench (Id, Val, Payload)
                SELECT n, n * 3, CONCAT(N'tls_', CAST(n AS NVARCHAR(16))) FROM N
                OPTION (MAXRECURSION 2000);
                CHECKPOINT;",
            )
            .await
            .unwrap();
    }

    // 1) 1-conn sequential INSERT QPS (2,000 rows)
    const W1_ITERS: usize = 2000;
    let w1_qps = {
        let mut c = TdsClient::connect(plain_cfg.clone()).await.unwrap();
        let t0 = Instant::now();
        for i in 1..=W1_ITERS {
            let sql = format!("INSERT INTO dbo.WriteBench (Id, Val, Tag) VALUES ({i}, {}, N't{i}')", i * 10);
            c.query(&sql).await.unwrap();
        }
        W1_ITERS as f64 / t0.elapsed().as_secs_f64()
    };

    // 2) 64-conn concurrent UPDATE QPS (64 * 200 = 12,800 updates via WriteCoordinator group commit)
    const W64_CONNS: usize = 64;
    const W64_ITERS: usize = 200;
    let w64_qps = {
        let mut clients = Vec::with_capacity(W64_CONNS);
        for _ in 0..W64_CONNS {
            clients.push(TdsClient::connect(plain_cfg.clone()).await.unwrap());
        }
        // Brief warmup so all 64 connections have L1 compiled write plan & writer handle cached.
        let mut wset = tokio::task::JoinSet::new();
        for (idx, mut c) in clients.into_iter().enumerate() {
            wset.spawn(async move {
                for i in 0..5 {
                    let id = ((idx * 31 + i) % W1_ITERS) + 1;
                    let sql = format!("UPDATE dbo.WriteBench SET Val = {} WHERE Id = {id}", i);
                    c.query(&sql).await.unwrap();
                }
                c
            });
        }
        let mut warm = Vec::with_capacity(W64_CONNS);
        while let Some(r) = wset.join_next().await {
            warm.push(r.unwrap());
        }
        let t0 = Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for (idx, mut c) in warm.into_iter().enumerate() {
            set.spawn(async move {
                for i in 0..W64_ITERS {
                    let id = ((idx * 31 + i) % W1_ITERS) + 1;
                    let val = (idx * 1000 + i) as i32;
                    let sql = format!("UPDATE dbo.WriteBench SET Val = {val} WHERE Id = {id}");
                    c.query(&sql).await.unwrap();
                }
            });
        }
        while let Some(r) = set.join_next().await {
            r.unwrap();
        }
        (W64_CONNS * W64_ITERS) as f64 / t0.elapsed().as_secs_f64()
    };

    // 3) Raw SQLite WAL vs pockettsql Engine in-process 1-conn auto-commit INSERT (same NORMAL sync, 2,000 rows)
    let (raw_w1_qps, inproc_w1_qps) = {
        let raw_dir = TempDirGuard::new("pockettsql_raw_write");
        let conn = rusqlite::Connection::open(raw_dir.0.join("raw.db")).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA temp_store = MEMORY;
             CREATE TABLE WriteBench (Id INTEGER PRIMARY KEY, Val INTEGER NOT NULL, Tag TEXT NOT NULL);",
        )
        .unwrap();
        let mut stmt = conn
            .prepare_cached("INSERT INTO WriteBench (Id, Val, Tag) VALUES (?1, ?2, ?3)")
            .unwrap();
        let t0 = Instant::now();
        for i in 1..=W1_ITERS {
            stmt.execute(rusqlite::params![i as i64, (i * 10) as i64, format!("t{i}")])
                .unwrap();
        }
        let raw_qps = W1_ITERS as f64 / t0.elapsed().as_secs_f64();

        let eng_dir = TempDirGuard::new("pockettsql_inproc_write");
        let inst = Arc::new(Instance::open_dir(&eng_dir.0).unwrap());
        let eng = Engine::new(Arc::clone(&inst));
        let mut sess = eng.open_session("master", "sa").unwrap();
        sess.execute_batch(
            "CREATE TABLE dbo.WriteBench (Id INT PRIMARY KEY, Val INT NOT NULL, Tag NVARCHAR(64) NOT NULL);",
        )
        .unwrap();
        // Warm up 1st insert so compiled write plan is cached
        let _ = sess
            .execute_compiled_dml_fast(
                "INSERT INTO dbo.WriteBench (Id, Val, Tag) VALUES (0, 0, N't0')",
                "",
                &[],
            )
            .unwrap();
        let t1 = Instant::now();
        for i in 1..=W1_ITERS {
            let tag = format!("t{i}");
            let args = [
                ("@p0", FastRpcVal::Int(i as i64)),
                ("@p1", FastRpcVal::Int((i * 10) as i64)),
                ("@p2", FastRpcVal::Str(&tag)),
            ];
            let out = sess
                .execute_compiled_dml_fast(
                    "INSERT INTO dbo.WriteBench (Id, Val, Tag) VALUES (@p0, @p1, @p2)",
                    "@p0 INT, @p1 INT, @p2 NVARCHAR(64)",
                    &args,
                )
                .unwrap();
            assert!(out.is_some());
        }
        let inproc_qps = W1_ITERS as f64 / t1.elapsed().as_secs_f64();
        (raw_qps, inproc_qps)
    };

    // 4) 64-conn TLS (Encrypt=Require, TDS 7.4 TLS) Pure-OLTP SELECT QPS (64 * 250 = 16,000 queries)
    const TLS_CONNS: usize = 64;
    const TLS_ITERS: usize = 250;
    let tls_cfg = TdsClientConfig {
        encrypt: TdsEncryptMode::Require,
        ..plain_cfg.clone()
    };
    let tls_64_qps = {
        let mut clients = Vec::with_capacity(TLS_CONNS);
        for _ in 0..TLS_CONNS {
            clients.push(TdsClient::connect(tls_cfg.clone()).await.unwrap());
        }
        // Warmup
        let mut wset = tokio::task::JoinSet::new();
        for (idx, mut c) in clients.into_iter().enumerate() {
            wset.spawn(async move {
                for i in 0..20 {
                    let id = ((idx * 17 + i) % 2000) + 1;
                    let sql = format!("SELECT Id, Val, Payload FROM dbo.TlsBench WHERE Id = {id}");
                    let rs = c.query(&sql).await.unwrap();
                    debug_assert_eq!(rs.rows.len(), 1);
                }
                c
            });
        }
        let mut warm = Vec::with_capacity(TLS_CONNS);
        while let Some(r) = wset.join_next().await {
            warm.push(r.unwrap());
        }
        let t0 = Instant::now();
        let mut set = tokio::task::JoinSet::new();
        for (idx, mut c) in warm.into_iter().enumerate() {
            set.spawn(async move {
                for i in 0..TLS_ITERS {
                    let id = ((idx * 17 + i) % 2000) + 1;
                    let sql = format!("SELECT Id, Val, Payload FROM dbo.TlsBench WHERE Id = {id}");
                    let rs = c.query(&sql).await.unwrap();
                    debug_assert_eq!(rs.rows.len(), 1);
                }
            });
        }
        while let Some(r) = set.join_next().await {
            r.unwrap();
        }
        (TLS_CONNS * TLS_ITERS) as f64 / t0.elapsed().as_secs_f64()
    };

    println!(
        "[write_and_tls_bench] 1-conn INSERT: raw_sqlite={raw_w1_qps:.0} QPS | pockettsql_inproc={inproc_w1_qps:.0} QPS ({:.1}%) | pockettsql_tcp={w1_qps:.0} QPS",
        (inproc_w1_qps / raw_w1_qps) * 100.0
    );
    println!("[write_and_tls_bench] 64-conn UPDATE (group commit): pockettsql={w64_qps:.0} QPS");
    println!("[write_and_tls_bench] 64-conn TLS (Encrypt=Require) SELECT: pockettsql={tls_64_qps:.0} QPS");

    let _ = shutdown_tx.send(true);
    let _ = srv_handle.await;
}

#[tokio::test]
async fn bounded_rpc_values_borrow_caller_storage_after_warmup() {
    let _serial_guard = PERF_TEST_MUTEX.lock().await;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let mut sink = NullBenchSink { rows: 0, checksum: 0 };
    let unicode = "😀".repeat(50);
    let ascii = "x".repeat(100);
    let bytes = [0x41; 100];
    let args = [
        ("@n", FastRpcVal::Str(&unicode)),
        ("@v", FastRpcVal::Str(&ascii)),
        ("@b", FastRpcVal::Bin(&bytes)),
    ];
    let mut query = || {
        s.execute_compiled_select_streaming(
            "SELECT @n, @v, @b",
            "@n NVARCHAR(100), @v VARCHAR(100), @b VARBINARY(100)",
            &args, false, &mut sink,
        ).unwrap()
    };
    for _ in 0..16 {
        assert_eq!(query(), Some(1));
    }
    let guard = AllocMeasureGuard::start();
    for _ in 0..1000 {
        assert_eq!(query(), Some(1));
    }
    let (allocations, bytes) = guard.finish();
    assert_eq!(sink.checksum, 1016 * 300);
    assert_eq!(allocations, 0, "bounded RPC allocated {bytes} Rust heap bytes");
}

#[tokio::test]
async fn bounded_rpc_dml_does_not_copy_fitting_values() {
    let _serial_guard = PERF_TEST_MUTEX.lock().await;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut s = engine.open_session("master", "sa").unwrap();
    let unicode = "😀".repeat(50);
    let ascii = "x".repeat(100);
    let bytes = [0x41; 100];
    let args = [
        ("@n", FastRpcVal::Str(&unicode)),
        ("@v", FastRpcVal::Str(&ascii)),
        ("@b", FastRpcVal::Bin(&bytes)),
    ];
    let mut measure = |name: &str, limit: &str| {
        s.execute_batch(&format!("CREATE TABLE {name}(n NVARCHAR({limit}), v VARCHAR({limit}), b VARBINARY({limit}))")).unwrap();
        let sql = format!("INSERT {name} VALUES(@n,@v,@b)");
        let mut write = || {
            assert!(s.execute_compiled_dml_fast(&sql,
                "@n NVARCHAR(100), @v VARCHAR(100), @b VARBINARY(100)", &args).unwrap().is_some());
        };
        for _ in 0..16 { write(); }
        let guard = AllocMeasureGuard::start();
        for _ in 0..1000 { write(); }
        guard.finish()
    };
    let control = measure("FreeSize", "MAX");
    let bounded = measure("WithSize", "100");
    eprintln!("Rust allocations and bytes over 1000 inserts: MAX={control:?} bounded={bounded:?}");
    // The files in memory grow in large chunks, not with each insert.
    assert!(control.0 < 100, "{control:?}");
    assert!(bounded.0 < 100, "{bounded:?}");
    let result = s.execute_batch("SELECT n,v,b FROM WithSize").unwrap();
    let expected = vec![SqlValue::String(unicode), SqlValue::String(ascii), SqlValue::Binary(bytes.to_vec())];
    assert!(result.iter().any(|event| matches!(event,
        pockettsql_types::ExecOutput::ResultSet(r) if r.rows.len() == 1016
            && r.rows.iter().all(|row| row == &expected)
    )));
}

#[tokio::test]
async fn bounded_rpc_rebinds_and_encodes_exact_tds_rows_without_allocating() {
    let _serial_guard = PERF_TEST_MUTEX.lock().await;
    let engine = Engine::new(Instance::in_memory().unwrap());
    let mut session = engine.open_session("master", "sa").unwrap();
    let inputs = [
        ("😀".repeat(50), "x".repeat(100), vec![0x81; 100]),
        ("İ\0 ".to_owned(), "a\0b ".to_owned(), vec![0, 255]),
        (String::new(), String::new(), Vec::new()),
    ];
    let expected = inputs.each_ref().map(|(n, v, b)| {
        let mut row = vec![0xD1];
        let wide = encode_utf16le_vec(n);
        for bytes in [wide.as_slice(), v.as_bytes(), b.as_slice()] {
            row.extend_from_slice(&u16::try_from(bytes.len()).unwrap().to_le_bytes());
            row.extend_from_slice(bytes);
        }
        row
    });
    let mut buf = Vec::with_capacity(4096);
    let mut query = |i: usize| {
        let (n, v, b) = &inputs[i];
        let args = [
            ("@n", FastRpcVal::Str(n)),
            ("@v", FastRpcVal::Str(v)),
            ("@b", FastRpcVal::Bin(b)),
        ];
        buf.clear();
        let mut sink = TestTdsSink { buf: &mut buf, client_ce: false, max_body: 4088, rows: 0, aborted: false };
        let result = session.execute_compiled_select_streaming(
            "SELECT @n, @v, @b", "@n NVARCHAR(100), @v VARCHAR(100), @b VARBINARY(100)",
            &args, false, &mut sink,
        ).unwrap();
        assert_eq!(result, Some(1));
        assert!(!sink.aborted);
        assert!(buf.ends_with(&expected[i]));
    };
    for i in 0..16 { query(i % inputs.len()); }
    let guard = AllocMeasureGuard::start();
    for i in 0..1000 { query(i % inputs.len()); }
    assert_eq!(guard.finish(), (0, 0));
}
