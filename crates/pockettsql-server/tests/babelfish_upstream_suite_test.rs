mod babelfish_harness;

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct VerifiedBaseline {
    upstream_commit: String,
    total_suites: usize,
    passed_count: usize,
    passing: Vec<String>,
}

fn baseline_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("workspace root")
        .join("tests")
        .join("babelfish-suite")
        .join("verified_passing.json")
}

#[test]
fn babelfish_upstream_suites_harness_and_baseline() {
    let filter_env = std::env::var("BABELFISH_FILTER").ok();
    let filter = filter_env
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let write_baseline = std::env::var("BABELFISH_WRITE_BASELINE").as_deref() == Ok("1");
    let report_env = std::env::var("BABELFISH_REPORT").as_deref() == Ok("1");
    let run_full =
        std::env::var("BABELFISH_FULL").as_deref() == Ok("1") || report_env || write_baseline;

    let (manifest, archive) = babelfish_harness::load_manifest_and_archive();
    assert!(
        manifest.counts.jdbc_suites >= 1300,
        "expected >= 1300 JDBC suites, got {}",
        manifest.counts.jdbc_suites
    );
    assert!(
        manifest.counts.dotnet_suites >= 60,
        "expected >= 60 dotnet suites, got {}",
        manifest.counts.dotnet_suites
    );
    assert!(
        manifest.counts.python_suites >= 45,
        "expected >= 45 python suites, got {}",
        manifest.counts.python_suites
    );
    assert_eq!(manifest.counts.isolation_specs, 5);
    assert_eq!(archive.len(), manifest.counts.zip_entries);

    let orphan_vu = manifest
        .jdbc_suites
        .iter()
        .filter(|s| {
            s.steps
                .iter()
                .any(|st| st.input.contains("-vu-verify") || st.input.contains("-vu-cleanup"))
                && !s.steps.iter().any(|st| st.input.contains("-vu-prepare"))
        })
        .count();
    assert_eq!(orphan_vu, 0, "manifest contains orphan -vu suites");

    let bpath = baseline_path();
    let baseline: Option<VerifiedBaseline> = if bpath.exists() {
        let f = std::fs::File::open(&bpath).expect("open verified_passing.json");
        Some(serde_json::from_reader(f).expect("parse verified_passing.json"))
    } else {
        None
    };

    if filter.is_some() || run_full {
        let summary = babelfish_harness::run_all_suites(filter);
        if report_env || filter.is_some() {
            babelfish_harness::print_report(&summary);
        }
        assert!(
            !summary.results.is_empty(),
            "no Babelfish suites matched filter={filter:?}"
        );

        if run_full
            && filter.is_none()
            && let Some(base) = baseline
        {
            let passed_now: HashSet<String> = summary
                .results
                .iter()
                .filter(|r| r.passed)
                .map(|r| format!("{}/{}", r.family, r.name))
                .collect();
            let regressions: Vec<String> = base
                .passing
                .iter()
                .filter(|lbl| !passed_now.contains(*lbl))
                .cloned()
                .collect();
            assert!(
                regressions.is_empty(),
                "{} regressions vs verified_passing.json:\n{}",
                regressions.len(),
                regressions.join("\n")
            );
        }

        if write_baseline {
            assert!(
                filter.is_none(),
                "BABELFISH_WRITE_BASELINE=1 requires unfiltered full run"
            );
            let passing: Vec<String> = summary
                .results
                .iter()
                .filter(|r| r.passed)
                .map(|r| format!("{}/{}", r.family, r.name))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            let doc = VerifiedBaseline {
                upstream_commit: manifest.upstream_commit.clone(),
                total_suites: summary.results.len(),
                passed_count: passing.len(),
                passing,
            };
            let json = serde_json::to_string_pretty(&doc).expect("serialize baseline");
            std::fs::write(&bpath, format!("{json}\n")).expect("write verified_passing.json");
        }

        if std::env::var("BABELFISH_STRICT").as_deref() == Ok("1") {
            let failed: Vec<_> = summary
                .results
                .iter()
                .filter(|r| !r.passed)
                .map(|r| format!("{}/{}: {}", r.family, r.name, r.detail))
                .collect();
            assert!(
                failed.is_empty(),
                "{} Babelfish suites failed under BABELFISH_STRICT=1:\n{}",
                failed.len(),
                failed.iter().take(20).cloned().collect::<Vec<_>>().join("\n")
            );
        }
        return;
    }

    // Default `cargo test --workspace` gate: verify 40 deterministic verified-passing suites
    // across all 4 families (JDBC, dotnet, python, isolation) with 0 failures.
    let base = baseline.expect(
        "tests/babelfish-suite/verified_passing.json missing; run BABELFISH_WRITE_BASELINE=1",
    );
    let mut selected: Vec<String> = Vec::new();
    let pinned = [
        "JDBC/BABEL-1531",
        "JDBC/BABEL-3299",
        "JDBC/BABEL-2079",
        "JDBC/BABEL-3036",
        "JDBC/BABEL-2347",
        "isolation/fk-contention",
    ];
    for p in pinned {
        if base.passing.iter().any(|x| x == p) {
            selected.push(p.to_string());
        }
    }
    for prefix in ["isolation/", "dotnet/", "python/"] {
        let cap = if prefix == "python/" { 12 } else { 8 };
        for lbl in base.passing.iter().filter(|x| x.starts_with(prefix)).take(cap) {
            if !selected.contains(lbl) {
                selected.push(lbl.clone());
            }
        }
    }
    for lbl in base.passing.iter().filter(|x| x.starts_with("JDBC/")) {
        if selected.len() >= 40 {
            break;
        }
        if !selected.contains(lbl) {
            selected.push(lbl.clone());
        }
    }
    assert!(
        !selected.is_empty(),
        "verified_passing.json contains no suites"
    );
    let smoke_filter = selected.join(",");
    let summary = babelfish_harness::run_all_suites(Some(&smoke_filter));
    assert_eq!(
        summary.results.len(),
        selected.len(),
        "smoke filter matched unexpected suite count"
    );
    let failed: Vec<_> = summary
        .results
        .iter()
        .filter(|r| !r.passed)
        .map(|r| format!("{}/{}: {}", r.family, r.name, r.detail))
        .collect();
    assert!(
        failed.is_empty(),
        "{} verified Babelfish smoke suites regressed:\n{}",
        failed.len(),
        failed.join("\n")
    );
}
