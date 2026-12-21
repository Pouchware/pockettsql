"""Isolate scalar cardinality overhead in local SQLite, outside the TDS server."""

import sqlite3
import statistics
import time

ROWS = 50_000
SOURCE = "SELECT v FROM source WHERE source.k = sink.k"
QUERIES = {
    "unchecked": SOURCE,
    "checked": f"""
        WITH src(v) AS ({SOURCE})
        SELECT CASE COUNT(*) WHEN 0 THEN NULL WHEN 1 THEN v ELSE tsql_err_512() END
        FROM (SELECT v FROM src LIMIT 2)
    """,
}


def fail():
    raise ValueError("unexpected duplicate in unique lookup")


def main():
    db = sqlite3.connect(":memory:")
    db.create_function("tsql_err_512", 0, fail, deterministic=True)
    db.executescript("""
        CREATE TABLE source(k INTEGER PRIMARY KEY, v INTEGER);
        CREATE TABLE sink(k INTEGER PRIMARY KEY);
    """)
    db.executemany("INSERT INTO source VALUES(?,?)", ((i, i + 1) for i in range(ROWS)))
    db.execute("INSERT INTO sink SELECT k FROM source")
    samples = {key: [] for key in QUERIES}
    for trial in range(24):
        for name in (reversed(QUERIES) if trial % 2 else QUERIES):
            query = f"SELECT SUM(({QUERIES[name]})) FROM sink"
            start = time.perf_counter_ns()
            total = db.execute(query).fetchone()[0]
            elapsed = time.perf_counter_ns() - start
            if total != ROWS * (ROWS + 1) // 2:
                raise ValueError(f"{name} produced an incorrect checksum")
            if trial >= 4:
                samples[name].append(elapsed / 1e6)
    print(f"SQLite {sqlite3.sqlite_version}, {ROWS} correlated primary key lookups")
    for name, times in samples.items():
        print(f"{name} median {statistics.median(times):.2f} ms")
    db.close()


if __name__ == "__main__":
    main()
