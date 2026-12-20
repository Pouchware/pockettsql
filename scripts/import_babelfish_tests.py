#!/usr/bin/env python3
"""
Packages all upstream Babelfish for Aurora PostgreSQL test suites (JDBC, dotnet, python)
into:
  - tests/babelfish-suite/upstream_babelfish_tests.zip
  - tests/babelfish-suite/manifest.json

Usage:
  python3 scripts/import_babelfish_tests.py /tmp/babelfish_tests_ref
"""

from __future__ import annotations

import glob
import json
import os
import shutil
import subprocess
import sys
import zipfile

import re

PG_INTERNAL_MARKERS = (
    "pg_catalog.",
    "pg_class",
    "pg_proc",
    "pg_namespace",
    "pg_stat_",
    "pg_settings",
    "pg_typeof(",
    "pg_backend_pid(",
    "pg_db_role_setting",
    "pg_sleep(",
    "pg_roles",
    "pg_database",
    "pg_attribute",
    "pg_type",
    "pg_index",
    "pg_trigger",
    "pg_depend",
    "pg_extension",
    "pg_get_",
    "pg_is_",
    "::bytea",
    "as bytea",
    " bytea",
    "regclass",
    "regtype",
    "babelfishpg_tsql.",
    "babelfishpg_tds.",
    "babelfish_function_ext",
    "babelfish_namespace_ext",
    "babelfish_sysdatabases",
    "babelfish_authid_",
)

PG_CFG_RE = re.compile(
    r"^\s*(?:exec(?:ute)?\s+sp_babelfish_configure\b|select\s+(?:set_config|current_setting)\s*\(\s*'babelfishpg_tsql\.|--).*$",
    re.MULTILINE,
)


def has_pg_internal(text_lower: str) -> bool:
    stripped = PG_CFG_RE.sub("", text_lower)
    return any(m in stripped for m in PG_INTERNAL_MARKERS)


def has_psql_dialect(text_lower: str) -> bool:
    return "-- psql" in text_lower or "--psql" in text_lower


def vu_prefix_and_role(stem_base: str) -> tuple[str | None, int]:
    for idx, suf in enumerate(("-vu-prepare", "-vu-verify", "-vu-cleanup")):
        if suf in stem_base:
            return stem_base.split(suf)[0], idx
    return None, 3


def step_order_and_prefix(stem_base: str) -> tuple[str, int]:
    vu_prefix, idx = vu_prefix_and_role(stem_base)
    if vu_prefix is not None:
        return f"{vu_prefix}-vu", idx
    return stem_base, 3


def main() -> int:
    if len(sys.argv) != 2:
        print("Usage: import_babelfish_tests.py <path-to-babelfish_extensions>", file=sys.stderr)
        return 1

    src_root = os.path.abspath(sys.argv[1])
    repo_root = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    out_dir = os.path.join(repo_root, "tests", "babelfish-suite")
    os.makedirs(out_dir, exist_ok=True)
    zip_path = os.path.join(out_dir, "upstream_babelfish_tests.zip")
    manifest_path = os.path.join(out_dir, "manifest.json")

    commit_sha = (
        subprocess.check_output(["git", "-C", src_root, "rev-parse", "HEAD"], text=True)
        .strip()
    )

    # Keep redistribution notices alongside the fixtures from the same checkout.
    notices_dir = os.path.join(out_dir, "upstream")
    os.makedirs(notices_dir, exist_ok=True)
    for name in ("LICENSE.Apache2", "LICENSE.PostgreSQL", "NOTICE", "THIRD-PARTY-LICENSES.txt"):
        shutil.copyfile(os.path.join(src_root, name), os.path.join(notices_dir, name))

    # Parse jdbc_schedule ignores
    ignored: set[str] = set()
    sched_path = os.path.join(src_root, "test", "JDBC", "jdbc_schedule")
    with open(sched_path, errors="replace") as f:
        for line in f:
            s = line.strip()
            if s.startswith("ignore#!#"):
                ignored.add(s.split("#!#", 1)[1].strip())

    # Map expected files
    jdbc_exp_map: dict[str, str] = {}
    for p in sorted(glob.glob(os.path.join(src_root, "test", "JDBC", "expected", "**", "*.out"), recursive=True)):
        rel = os.path.relpath(p, os.path.join(src_root, "test", "JDBC", "expected")).replace(os.sep, "/")
        jdbc_exp_map[os.path.splitext(rel)[0]] = p
        jdbc_exp_map[os.path.splitext(os.path.basename(p))[0]] = p

    jdbc_sql_exp_map: dict[str, str] = {
        os.path.splitext(os.path.basename(p))[0]: p
        for p in sorted(glob.glob(os.path.join(src_root, "test", "JDBC", "sql_expected", "**", "*.out"), recursive=True))
    }

    zip_entries: dict[str, str] = {}
    excluded: list[dict[str, str]] = []
    jdbc_suite_map: dict[str, list[tuple[int, str, dict[str, object]]]] = {}
    excluded_vu_prefixes: set[str] = set()
    all_vu_prepare_prefixes: set[str] = set()
    include_targets: set[tuple[str, str]] = set()

    # Walk all files under test/JDBC/input
    jdbc_input_dir = os.path.join(src_root, "test", "JDBC", "input")
    for p in sorted(glob.glob(os.path.join(jdbc_input_dir, "**", "*"), recursive=True)):
        if not os.path.isfile(p):
            continue
        rel_in_input = os.path.relpath(p, jdbc_input_dir).replace(os.sep, "/")
        rel_from_root = os.path.relpath(p, src_root).replace(os.sep, "/")
        ext = os.path.splitext(p)[1].lower()
        stem_rel = os.path.splitext(rel_in_input)[0]
        stem_base = os.path.splitext(os.path.basename(p))[0]
        vu_prefix, vu_idx = vu_prefix_and_role(stem_base)
        if vu_prefix is not None and vu_idx == 0:
            all_vu_prepare_prefixes.add(vu_prefix)

        if ext not in (".sql", ".mix", ".txt"):
            excluded.append({"path": rel_from_root, "reason": f"non_tsql_helper_ext_{ext or 'none'}"})
            if vu_prefix is not None and vu_idx == 0:
                excluded_vu_prefixes.add(vu_prefix)
            continue
        if "-before-" in stem_base:
            excluded.append({"path": rel_from_root, "reason": "upgrade_script"})
            if vu_prefix is not None and vu_idx == 0:
                excluded_vu_prefixes.add(vu_prefix)
            continue
        if stem_base in ignored or stem_rel in ignored:
            excluded.append({"path": rel_from_root, "reason": "jdbc_schedule_ignored"})
            if vu_prefix is not None and vu_idx == 0:
                excluded_vu_prefixes.add(vu_prefix)
            continue

        with open(p, errors="replace") as f:
            txt = f.read()
        low = txt.lower()

        if ext == ".mix" and has_psql_dialect(low):
            excluded.append({"path": rel_from_root, "reason": "psql_cross_dialect"})
            if vu_prefix is not None and vu_idx == 0:
                excluded_vu_prefixes.add(vu_prefix)
            continue
        if has_pg_internal(low):
            excluded.append({"path": rel_from_root, "reason": "pg_catalog_internal"})
            if vu_prefix is not None and vu_idx == 0:
                excluded_vu_prefixes.add(vu_prefix)
            continue

        is_sql_server_exp = stem_base in jdbc_sql_exp_map
        out_p = jdbc_sql_exp_map.get(stem_base) or jdbc_exp_map.get(stem_rel) or jdbc_exp_map.get(stem_base)
        if not out_p:
            excluded.append({"path": rel_from_root, "reason": "missing_expected"})
            if vu_prefix is not None and vu_idx == 0:
                excluded_vu_prefixes.add(vu_prefix)
            continue

        exp_rel_from_root = os.path.relpath(out_p, src_root).replace(os.sep, "/")
        zip_entries[rel_from_root] = p
        zip_entries[exp_rel_from_root] = out_p

        if ext == ".txt":
            for line in txt.splitlines():
                if line.startswith("include#!#"):
                    inc_target = line.split("#!#", 1)[1].strip()
                    inc_abs = os.path.join(src_root, "test", "JDBC", inc_target)
                    if os.path.isfile(inc_abs):
                        include_targets.add((os.path.relpath(inc_abs, src_root).replace(os.sep, "/"), inc_abs))

        suite_name, order = step_order_and_prefix(stem_base)
        step = {
            "input": rel_from_root,
            "expected": exp_rel_from_root,
            "kind": ext.lstrip("."),
            "is_sql_server_expected": is_sql_server_exp,
            "order": order,
        }
        jdbc_suite_map.setdefault(suite_name, []).append((order, stem_base, step))

    # Drop orphan -vu-verify / -vu-cleanup steps whose -vu-prepare was excluded or missing
    filtered_jdbc_suite_map: dict[str, list[tuple[int, str, dict[str, object]]]] = {}
    for suite_name, entries in jdbc_suite_map.items():
        if suite_name.endswith("-vu"):
            vu_prefix = suite_name[:-3]
            has_prepare = any(order == 0 for order, _, _ in entries)
            if vu_prefix in excluded_vu_prefixes or (not has_prepare):
                for _, _, step in entries:
                    excluded.append({"path": str(step["input"]), "reason": "vu_prepare_excluded"})
                continue
        filtered_jdbc_suite_map[suite_name] = entries
    jdbc_suite_map = filtered_jdbc_suite_map

    # Prune zip_entries no longer referenced by any kept JDBC suite (except utils/includes added next)
    kept_paths = set()
    for entries in jdbc_suite_map.values():
        for _, _, step in entries:
            kept_paths.add(str(step["input"]))
            kept_paths.add(str(step["expected"]))
    zip_entries = {k: v for k, v in zip_entries.items() if k in kept_paths}

    for arc, abspath in sorted(include_targets):
        zip_entries[arc] = abspath

    for utils_sub in ("test/JDBC/utils", "test/dotnet/utils", "test/python/utils"):
        udir = os.path.join(src_root, utils_sub)
        if os.path.isdir(udir):
            for p in sorted(glob.glob(os.path.join(udir, "**", "*"), recursive=True)):
                if os.path.isfile(p):
                    zip_entries[os.path.relpath(p, src_root).replace(os.sep, "/")] = p

    jdbc_suites = []
    for name in sorted(jdbc_suite_map.keys()):
        steps_sorted = [s for _, _, s in sorted(jdbc_suite_map[name], key=lambda t: (t[0], t[1]))]
        for s in steps_sorted:
            s.pop("order", None)
        jdbc_suites.append({"name": name, "steps": steps_sorted})

    # Package test/dotnet
    dn_exp_map = {
        os.path.splitext(os.path.basename(p))[0]: p
        for p in sorted(glob.glob(os.path.join(src_root, "test", "dotnet", "ExpectedOutput", "**", "*.out"), recursive=True))
    }
    dotnet_suites = []
    dn_input_dir = os.path.join(src_root, "test", "dotnet", "input")
    for p in sorted(glob.glob(os.path.join(dn_input_dir, "**", "*"), recursive=True)):
        if not os.path.isfile(p):
            continue
        rel_from_root = os.path.relpath(p, src_root).replace(os.sep, "/")
        ext = os.path.splitext(p)[1].lower()
        stem_base = os.path.splitext(os.path.basename(p))[0]
        out_p = dn_exp_map.get(stem_base)
        if not out_p:
            excluded.append({"path": rel_from_root, "reason": "missing_expected"})
            continue
        with open(p, errors="replace") as f:
            low = f.read().lower()
        if has_pg_internal(low):
            excluded.append({"path": rel_from_root, "reason": "pg_catalog_internal"})
            continue
        exp_rel_from_root = os.path.relpath(out_p, src_root).replace(os.sep, "/")
        zip_entries[rel_from_root] = p
        zip_entries[exp_rel_from_root] = out_p
        dotnet_suites.append({
            "name": stem_base,
            "steps": [{
                "input": rel_from_root,
                "expected": exp_rel_from_root,
                "kind": ext.lstrip("."),
                "is_sql_server_expected": False,
            }],
        })

    # Package test/python (.sql, .txt, and .spec)
    py_sql_exp_map = {
        os.path.splitext(os.path.basename(p))[0]: p
        for p in sorted(glob.glob(os.path.join(src_root, "test", "python", "sql_expected", "**", "*.out"), recursive=True))
    }
    py_exp_pyodbc = {
        os.path.splitext(os.path.basename(p))[0]: p
        for p in sorted(glob.glob(os.path.join(src_root, "test", "python", "expected", "pyodbc", "**", "*.out"), recursive=True))
    }
    py_exp_pymssql = {
        os.path.splitext(os.path.basename(p))[0]: p
        for p in sorted(glob.glob(os.path.join(src_root, "test", "python", "expected", "pymssql", "**", "*.out"), recursive=True))
    }
    python_suites = []
    isolation_specs = []
    py_input_dir = os.path.join(src_root, "test", "python", "input")
    for p in sorted(glob.glob(os.path.join(py_input_dir, "**", "*"), recursive=True)):
        if not os.path.isfile(p):
            continue
        rel_from_root = os.path.relpath(p, src_root).replace(os.sep, "/")
        ext = os.path.splitext(p)[1].lower()
        stem_base = os.path.splitext(os.path.basename(p))[0]
        is_sql_srv = stem_base in py_sql_exp_map
        out_p = py_sql_exp_map.get(stem_base) or py_exp_pyodbc.get(stem_base) or py_exp_pymssql.get(stem_base)
        if not out_p:
            excluded.append({"path": rel_from_root, "reason": "missing_expected"})
            continue
        with open(p, errors="replace") as f:
            low = f.read().lower()
        if ext != ".spec" and has_pg_internal(low):
            excluded.append({"path": rel_from_root, "reason": "pg_catalog_internal"})
            continue
        exp_rel_from_root = os.path.relpath(out_p, src_root).replace(os.sep, "/")
        zip_entries[rel_from_root] = p
        zip_entries[exp_rel_from_root] = out_p
        entry = {
            "name": stem_base,
            "steps": [{
                "input": rel_from_root,
                "expected": exp_rel_from_root,
                "kind": ext.lstrip("."),
                "is_sql_server_expected": is_sql_srv,
            }],
        }
        if ext == ".spec":
            isolation_specs.append({
                "name": stem_base,
                "input": rel_from_root,
                "expected": exp_rel_from_root,
            })
        else:
            python_suites.append(entry)

    # Write deterministic DEFLATE zip (fixed DOS timestamp for reproducibility)
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for arcname in sorted(zip_entries.keys()):
            src_file = zip_entries[arcname]
            with open(src_file, "rb") as rf:
                data = rf.read()
            zi = zipfile.ZipInfo(filename=arcname, date_time=(2026, 1, 1, 0, 0, 0))
            zi.compress_type = zipfile.ZIP_DEFLATED
            zf.writestr(zi, data)

    manifest = {
        "upstream_commit": commit_sha,
        "counts": {
            "jdbc_suites": len(jdbc_suites),
            "jdbc_steps": sum(len(s["steps"]) for s in jdbc_suites),
            "dotnet_suites": len(dotnet_suites),
            "python_suites": len(python_suites),
            "isolation_specs": len(isolation_specs),
            "excluded_files": len(excluded),
            "zip_entries": len(zip_entries),
        },
        "jdbc_suites": jdbc_suites,
        "dotnet_suites": dotnet_suites,
        "python_suites": python_suites,
        "isolation_specs": isolation_specs,
        "excluded": excluded,
    }
    with open(manifest_path, "w") as wf:
        json.dump(manifest, wf, indent=2)

    zip_mb = os.path.getsize(zip_path) / (1024 * 1024)
    print(f"Packaged upstream Babelfish tests (commit {commit_sha[:12]}):")
    print(f"  zip archive     : {zip_path} ({zip_mb:.2f} MiB, {len(zip_entries)} entries)")
    print(f"  manifest        : {manifest_path}")
    print(f"  jdbc_suites     : {len(jdbc_suites)} ({manifest['counts']['jdbc_steps']} steps)")
    print(f"  dotnet_suites   : {len(dotnet_suites)}")
    print(f"  python_suites   : {len(python_suites)}")
    print(f"  isolation_specs : {len(isolation_specs)}")
    print(f"  excluded_files  : {len(excluded)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
