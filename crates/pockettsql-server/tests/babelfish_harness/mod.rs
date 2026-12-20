pub mod comparator;
pub mod executor;

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pockettsql_catalog::Instance;
use pockettsql_engine::Engine;
use parking_lot::Mutex;
use serde::Deserialize;
use zip::ZipArchive;

use comparator::{OutFormat, compare_outcomes, parse_expected_out};
use executor::{ExecContext, StepKind, run_isolation_spec, run_step};

pub type ArchiveMap = HashMap<String, String>;

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct Manifest {
    pub upstream_commit: String,
    pub counts: ManifestCounts,
    pub jdbc_suites: Vec<SuiteDef>,
    pub dotnet_suites: Vec<SuiteDef>,
    pub python_suites: Vec<SuiteDef>,
    pub isolation_specs: Vec<IsolationSpecDef>,
}

#[derive(Debug, Deserialize)]
#[allow(dead_code)]
pub struct ManifestCounts {
    pub jdbc_suites: usize,
    pub jdbc_steps: usize,
    pub dotnet_suites: usize,
    pub python_suites: usize,
    pub isolation_specs: usize,
    pub excluded_files: usize,
    pub zip_entries: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SuiteDef {
    pub name: String,
    pub steps: Vec<StepDef>,
}

#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)]
pub struct StepDef {
    pub input: String,
    pub expected: String,
    pub kind: String,
    pub is_sql_server_expected: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IsolationSpecDef {
    pub name: String,
    pub input: String,
    pub expected: String,
}

#[derive(Debug, Clone)]
pub struct SuiteResult {
    pub family: &'static str,
    pub name: String,
    pub passed: bool,
    pub detail: String,
    pub elapsed_ms: u128,
}

#[derive(Debug)]
pub struct SuiteRunSummary {
    pub results: Vec<SuiteResult>,
}

pub fn load_manifest_and_archive() -> (Manifest, Arc<ArchiveMap>) {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let suite_dir = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .join("tests")
        .join("babelfish-suite");

    let manifest_file = File::open(suite_dir.join("manifest.json"))
        .expect("open tests/babelfish-suite/manifest.json");
    let manifest: Manifest =
        serde_json::from_reader(manifest_file).expect("parse manifest.json");

    let zip_file = File::open(suite_dir.join("upstream_babelfish_tests.zip"))
        .expect("open upstream_babelfish_tests.zip");
    let mut zip = ZipArchive::new(zip_file).expect("open zip archive");
    let mut map = HashMap::with_capacity(zip.len());
    let mut buf = Vec::new();
    for idx in 0..zip.len() {
        let mut entry = zip.by_index(idx).expect("zip entry");
        if entry.is_dir() {
            continue;
        }
        buf.clear();
        entry.read_to_end(&mut buf).expect("read zip entry");
        let text = String::from_utf8_lossy(&buf).into_owned();
        map.insert(entry.name().expect("zip entry name").into_owned(), text);
    }

    (manifest, Arc::new(map))
}

#[derive(Clone)]
enum WorkItem {
    Standard {
        family: &'static str,
        origin: &'static str,
        format: OutFormat,
        suite: SuiteDef,
    },
    Isolation {
        spec: IsolationSpecDef,
    },
}

impl WorkItem {
    fn label(&self) -> String {
        match self {
            WorkItem::Standard { family, suite, .. } => format!("{family}/{}", suite.name),
            WorkItem::Isolation { spec } => format!("isolation/{}", spec.name),
        }
    }
}

pub fn run_all_suites(filter: Option<&str>) -> SuiteRunSummary {
    let (manifest, archive) = load_manifest_and_archive();

    let mut work = Vec::new();
    for s in manifest.jdbc_suites {
        work.push(WorkItem::Standard {
            family: "JDBC",
            origin: "JDBC",
            format: OutFormat::JdbcOrPyodbc,
            suite: s,
        });
    }
    for s in manifest.dotnet_suites {
        work.push(WorkItem::Standard {
            family: "dotnet",
            origin: "dotnet",
            format: OutFormat::Dotnet,
            suite: s,
        });
    }
    for s in manifest.python_suites {
        work.push(WorkItem::Standard {
            family: "python",
            origin: "python",
            format: OutFormat::JdbcOrPyodbc,
            suite: s,
        });
    }
    for sp in manifest.isolation_specs {
        work.push(WorkItem::Isolation { spec: sp });
    }

    if let Some(f) = filter {
        let pats: Vec<String> = f
            .split(',')
            .map(|p| p.trim().to_ascii_lowercase())
            .filter(|p| !p.is_empty())
            .collect();
        if !pats.is_empty() {
            work.retain(|w| {
                let lbl = w.label().to_ascii_lowercase();
                pats.iter().any(|p| {
                    if p.contains('/') {
                        lbl == *p
                    } else {
                        lbl.contains(p)
                    }
                })
            });
        }
    }

    let total = work.len();
    let next_idx = AtomicUsize::new(0);
    let completed = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(total));
    let in_flight: Mutex<HashMap<usize, (String, std::time::Instant)>> =
        Mutex::new(HashMap::new());
    let stop_watchdog = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let n_workers = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 8))
        .unwrap_or(4)
        .min(total.max(1));

    let work_ref = &work;
    let archive_ref = &archive;
    let next_ref = &next_idx;
    let completed_ref = &completed;
    let results_ref = &results;
    let in_flight_ref = &in_flight;
    let stop_wd_ref = Arc::clone(&stop_watchdog);
    let report_progress = std::env::var("BABELFISH_REPORT").as_deref() == Ok("1");

    std::thread::scope(|scope| {
        if report_progress {
            let completed_wd = completed_ref;
            let in_flight_wd = in_flight_ref;
            std::thread::Builder::new()
                .name("babelfish-watchdog".to_string())
                .spawn_scoped(scope, move || {
                    while !stop_wd_ref.load(Ordering::Relaxed) {
                        std::thread::sleep(std::time::Duration::from_secs(15));
                        if stop_wd_ref.load(Ordering::Relaxed) {
                            break;
                        }
                        let done = completed_wd.load(Ordering::Relaxed);
                        let stuck: Vec<String> = {
                            let map = in_flight_wd.lock();
                            map.iter()
                                .filter(|(_, (_, started))| started.elapsed().as_secs() >= 10)
                                .map(|(wid, (lbl, started))| {
                                    format!("w{wid}:{lbl}({}s)", started.elapsed().as_secs())
                                })
                                .collect()
                        };
                        if !stuck.is_empty() {
                            eprintln!(
                                "[babelfish watchdog] done={done}/{total}, running >=10s: {}",
                                stuck.join(", ")
                            );
                        }
                    }
                })
                .expect("spawn watchdog");
        }

        for wid in 0..n_workers {
            std::thread::Builder::new()
                .name(format!("babelfish-runner-{wid}"))
                .stack_size(16 * 1024 * 1024)
                .spawn_scoped(scope, move || {
                    loop {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= work_ref.len() {
                            break;
                        }
                        let item = &work_ref[idx];
                        let label = item.label();
                        let t0 = std::time::Instant::now();
                        in_flight_ref.lock().insert(wid, (label.clone(), t0));
                        let res = execute_work_item(item, archive_ref);
                        in_flight_ref.lock().remove(&wid);
                        let elapsed_ms = t0.elapsed().as_millis();
                        if report_progress && elapsed_ms >= 3000 {
                            eprintln!("[babelfish] slow suite ({elapsed_ms} ms): {label}");
                        }
                        let done = completed_ref.fetch_add(1, Ordering::Relaxed) + 1;
                        if report_progress && done.is_multiple_of(200) {
                            eprintln!("[babelfish] progress {done}/{total}");
                        }
                        let mut final_res = res;
                        final_res.elapsed_ms = elapsed_ms;
                        results_ref.lock().push(final_res);
                    }
                })
                .expect("spawn worker thread");
        }

        while completed_ref.load(Ordering::Relaxed) < total {
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        stop_watchdog.store(true, Ordering::Relaxed);
    });

    let mut out = results.into_inner();
    out.sort_by(|a, b| a.family.cmp(b.family).then_with(|| a.name.cmp(&b.name)));
    SuiteRunSummary { results: out }
}

fn execute_work_item(item: &WorkItem, archive: &Arc<ArchiveMap>) -> SuiteResult {
    struct TempDirGuard(std::path::PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    static ISO_DIR_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    let family = match item {
        WorkItem::Standard { family, .. } => *family,
        WorkItem::Isolation { .. } => "isolation",
    };
    let name = match item {
        WorkItem::Standard { suite, .. } => suite.name.clone(),
        WorkItem::Isolation { spec } => spec.name.clone(),
    };

    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let (_tmp_guard, instance_res) = match item {
            WorkItem::Isolation { .. } => {
                let seq = ISO_DIR_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let dir = std::env::temp_dir()
                    .join(format!("pockettsql_bf_iso_{}_{seq}", std::process::id()));
                let _ = std::fs::create_dir_all(&dir);
                (Some(TempDirGuard(dir.clone())), Instance::open_dir(&dir))
            }
            WorkItem::Standard { .. } => (None, Instance::in_memory()),
        };
        let instance = match instance_res {
            Ok(inst) => inst,
            Err(e) => {
                return SuiteResult {
                    family,
                    name: name.clone(),
                    passed: false,
                    detail: format!("instance init error: {e}"),
                    elapsed_ms: 0,
                };
            }
        };
        let engine = Engine::new(instance);

        match item {
            WorkItem::Standard {
                origin,
                format,
                suite,
                ..
            } => run_standard_suite(family, origin, *format, suite, &engine, archive),
            WorkItem::Isolation { spec } => {
                let Some(spec_txt) = archive.get(&spec.input) else {
                    return SuiteResult {
                        family,
                        name: name.clone(),
                        passed: false,
                        detail: format!("missing archive entry {}", spec.input),
                        elapsed_ms: 0,
                    };
                };
                let Some(exp_txt) = archive.get(&spec.expected) else {
                    return SuiteResult {
                        family,
                        name: name.clone(),
                        passed: false,
                        detail: format!("missing archive entry {}", spec.expected),
                        elapsed_ms: 0,
                    };
                };
                let actual = run_isolation_spec(&engine, spec_txt);
                let expected = parse_expected_out(exp_txt, OutFormat::JdbcOrPyodbc);
                match compare_outcomes(&expected, &actual, OutFormat::JdbcOrPyodbc) {
                    Ok(()) => SuiteResult {
                        family,
                        name: name.clone(),
                        passed: true,
                        detail: String::new(),
                        elapsed_ms: 0,
                    },
                    Err(m) => SuiteResult {
                        family,
                        name: name.clone(),
                        passed: false,
                        detail: m.detail,
                        elapsed_ms: 0,
                    },
                }
            }
        }
    }));

    match caught {
        Ok(r) => r,
        Err(panic_payload) => {
            let msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                (*s).to_string()
            } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                s.clone()
            } else {
                "non-string panic payload".to_string()
            };
            SuiteResult {
                family,
                name,
                passed: false,
                detail: format!("PANIC: {msg}"),
                elapsed_ms: 0,
            }
        }
    }
}

fn run_standard_suite(
    family: &'static str,
    origin: &str,
    format: OutFormat,
    suite: &SuiteDef,
    engine: &Arc<Engine>,
    archive: &Arc<ArchiveMap>,
) -> SuiteResult {
    let mut ctx = match ExecContext::new(engine, archive, origin, format) {
        Ok(c) => c,
        Err(e) => {
            return SuiteResult {
                family,
                name: suite.name.clone(),
                passed: false,
                detail: e,
                elapsed_ms: 0,
            };
        }
    };

    for step in &suite.steps {
        let Some(input_txt) = archive.get(&step.input) else {
            return SuiteResult {
                family,
                name: suite.name.clone(),
                passed: false,
                detail: format!("missing input {}", step.input),
                elapsed_ms: 0,
            };
        };
        let Some(exp_txt) = archive.get(&step.expected) else {
            return SuiteResult {
                family,
                name: suite.name.clone(),
                passed: false,
                detail: format!("missing expected {}", step.expected),
                elapsed_ms: 0,
            };
        };
        let kind = StepKind::parse(&step.kind);
        let actual = run_step(&mut ctx, &step.input, input_txt, kind);
        let expected = parse_expected_out(exp_txt, format);
        if let Err(m) = compare_outcomes(&expected, &actual, format) {
            if std::env::var("BABELFISH_DEBUG").as_deref() == Ok("1") {
                eprintln!("=== DEBUG {family}/{} [{}] ===", suite.name, step.input);
                eprintln!("EXPECTED ({}): {:?}", expected.len(), expected);
                eprintln!("ACTUAL ({}): {:?}", actual.len(), actual);
            }
            return SuiteResult {
                family,
                name: suite.name.clone(),
                passed: false,
                detail: format!("[{}] {}", step.input, m.detail),
                elapsed_ms: 0,
            };
        }
    }

    SuiteResult {
        family,
        name: suite.name.clone(),
        passed: true,
        detail: String::new(),
        elapsed_ms: 0,
    }
}

pub fn print_report(summary: &SuiteRunSummary) {
    let total = summary.results.len();
    let passed = summary.results.iter().filter(|r| r.passed).count();
    let failed = total - passed;
    let pct = if total > 0 {
        (passed as f64) * 100.0 / (total as f64)
    } else {
        100.0
    };
    println!(
        "\n=== Babelfish Upstream Suite Summary: {passed}/{total} passed ({pct:.1}%), {failed} failed ==="
    );

    for fam in ["JDBC", "dotnet", "python", "isolation"] {
        let fam_items: Vec<&SuiteResult> = summary
            .results
            .iter()
            .filter(|r| r.family == fam)
            .collect();
        if fam_items.is_empty() {
            continue;
        }
        let fp = fam_items.iter().filter(|r| r.passed).count();
        let ft = fam_items.len();
        let fpct = (fp as f64) * 100.0 / (ft as f64);
        println!("  {fam:10}: {fp:4}/{ft:4} ({fpct:5.1}%)");
    }

    let mut clusters: HashMap<String, (usize, Vec<String>)> = HashMap::new();
    for r in summary.results.iter().filter(|r| !r.passed) {
        let key = normalize_cluster_key(&r.detail);
        let entry = clusters.entry(key).or_insert_with(|| (0, Vec::new()));
        entry.0 += 1;
        if entry.1.len() < 4 {
            entry.1.push(format!(
                "{}/{}: {}",
                r.family,
                r.name,
                r.detail.chars().take(260).collect::<String>()
            ));
        }
    }

    let mut ranked: Vec<(String, usize, Vec<String>)> = clusters
        .into_iter()
        .map(|(k, (cnt, samples))| (k, cnt, samples))
        .collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    if !ranked.is_empty() {
        println!("\n=== Top Failure Clusters ({} unique clusters) ===", ranked.len());
        for (idx, (key, cnt, samples)) in ranked.iter().take(25).enumerate() {
            println!("  {:2}. [{:4} suites] {}", idx + 1, cnt, key);
            for s in samples.iter().take(2) {
                println!("      - {s}");
            }
        }
    }

    let mut slowest: Vec<&SuiteResult> = summary.results.iter().collect();
    slowest.sort_by_key(|r| std::cmp::Reverse(r.elapsed_ms));
    println!("\n=== Top 10 Slowest Suites ===");
    for r in slowest.iter().take(10) {
        println!("  {:6} ms | {}/{} ({})", r.elapsed_ms, r.family, r.name, if r.passed { "PASS" } else { "FAIL" });
    }
}

fn normalize_cluster_key(detail: &str) -> String {
    // Strip leading `[step/path]`
    let body = if let Some(rest) = detail.strip_prefix('[')
        && let Some((_, tail)) = rest.split_once("] ")
    {
        tail
    } else {
        detail
    };

    if let Some((_, sample)) = body.split_once("sample=err(") {
        let inner = sample.strip_suffix(')').unwrap_or(sample);
        if let Some((code, msg)) = inner.split_once(": ") {
            let short_msg: String = msg
                .split('\'')
                .enumerate()
                .map(|(i, part)| if i % 2 == 1 { "<id>" } else { part })
                .collect();
            return format!("err({code}: {})", short_msg.chars().take(80).collect::<String>());
        }
    }
    if body.contains("outcome count mismatch") {
        let prefix = body.split(';').next().unwrap_or(body);
        return prefix
            .split_whitespace()
            .map(|tok| {
                if tok.chars().all(|c| c.is_ascii_digit()) {
                    "N"
                } else {
                    tok
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
    }
    if body.contains("cell[") {
        return "cell value mismatch".to_string();
    }
    if body.contains("resultset row count mismatch") {
        return "resultset row count mismatch".to_string();
    }
    if body.contains("column count mismatch") {
        return "resultset column count mismatch".to_string();
    }
    if body.starts_with("PANIC:") {
        return body.chars().take(90).collect();
    }
    body.chars().take(80).collect()
}
