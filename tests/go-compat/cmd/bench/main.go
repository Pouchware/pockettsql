package main

import (
	"context"
	"database/sql"
	"flag"
	"fmt"
	"log"
	"math/rand/v2"
	"net/url"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	_ "github.com/microsoft/go-mssqldb"
)

type benchResult struct {
	name string
	ops  int64
	dur  time.Duration
	qps  float64
	p50  time.Duration
	p95  time.Duration
	p99  time.Duration
	p999 time.Duration
}

// microHist is a zero-allocation fixed-bucket latency histogram covering 0..60s
// with 1us resolution up to 10ms, 10us up to 100ms, 100us up to 1s, and 1ms up to 60s.
// Total buckets = 10000 + 9000 + 9000 + 59000 = 87000 (~696 KB per worker, zero GC).
type microHist struct {
	b [87001]uint64
}

func (h *microHist) record(d time.Duration) {
	us := d.Microseconds()
	if us < 0 {
		us = 0
	}
	var idx int
	switch {
	case us < 10_000:
		idx = int(us)
	case us < 100_000:
		idx = 10_000 + int((us-10_000)/10)
	case us < 1_000_000:
		idx = 19_000 + int((us-100_000)/100)
	case us < 60_000_000:
		idx = 28_000 + int((us-1_000_000)/1_000)
	default:
		idx = 87_000
	}
	h.b[idx]++
}

func (h *microHist) merge(other *microHist) {
	for i := range h.b {
		h.b[i] += other.b[i]
	}
}

func (h *microHist) percentile(p float64) time.Duration {
	var total uint64
	for _, c := range h.b {
		total += c
	}
	if total == 0 {
		return 0
	}
	target := uint64(float64(total)*p + 0.5)
	if target == 0 {
		target = 1
	}
	var acc uint64
	for idx, c := range h.b {
		acc += c
		if acc >= target {
			var us int64
			switch {
			case idx < 10_000:
				us = int64(idx)
			case idx < 19_000:
				us = 10_000 + int64(idx-10_000)*10
			case idx < 28_000:
				us = 100_000 + int64(idx-19_000)*100
			case idx < 87_000:
				us = 1_000_000 + int64(idx-28_000)*1_000
			default:
				us = 60_000_000
			}
			return time.Duration(us) * time.Microsecond
		}
	}
	return 60 * time.Second
}

func makeDSN(host string, port int, user, pass, database string) string {
	u := &url.URL{
		Scheme: "sqlserver",
		User:   url.UserPassword(user, pass),
		Host:   fmt.Sprintf("%s:%d", host, port),
	}
	q := u.Query()
	q.Set("encrypt", "disable")
	q.Set("connection timeout", "15")
	if database != "" {
		q.Set("database", database)
	}
	u.RawQuery = q.Encode()
	return u.String()
}

func waitForReady(dsn string, timeout time.Duration) (time.Duration, error) {
	start := time.Now()
	deadline := start.Add(timeout)
	for {
		db, err := sql.Open("sqlserver", dsn)
		if err == nil {
			ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
			var one int
			err = db.QueryRowContext(ctx, "SELECT 1").Scan(&one)
			cancel()
			_ = db.Close()
			if err == nil && one == 1 {
				return time.Since(start), nil
			}
		}
		if time.Now().After(deadline) {
			return 0, fmt.Errorf("timed out waiting for server readiness after %v (last err: %v)", timeout, err)
		}
		time.Sleep(15 * time.Millisecond)
	}
}

func prewarmPool(ctx context.Context, db *sql.DB, n int) {
	var wg sync.WaitGroup
	conns := make([]*sql.Conn, n)
	for i := 0; i < n; i++ {
		wg.Add(1)
		go func(idx int) {
			defer wg.Done()
			c, err := db.Conn(ctx)
			if err != nil {
				log.Fatalf("prewarm conn %d: %v", idx, err)
			}
			var one int
			if err := c.QueryRowContext(ctx, "SELECT 1").Scan(&one); err != nil {
				log.Fatalf("prewarm ping %d: %v", idx, err)
			}
			conns[idx] = c
		}(i)
	}
	wg.Wait()
	for _, c := range conns {
		_ = c.Close()
	}
}

func runBenchOps(name string, concurrency, totalOps int, fn func(workerID, opIdx int) error) benchResult {
	latencies := make([]time.Duration, totalOps)
	var nextOp atomic.Int64
	var wg sync.WaitGroup
	var firstErr atomic.Value

	start := time.Now()
	for w := 0; w < concurrency; w++ {
		wg.Add(1)
		go func(workerID int) {
			defer wg.Done()
			for {
				idx := int(nextOp.Add(1) - 1)
				if idx >= totalOps {
					return
				}
				t0 := time.Now()
				if err := fn(workerID, idx); err != nil {
					firstErr.CompareAndSwap(nil, fmt.Errorf("worker %d op %d: %w", workerID, idx, err))
					return
				}
				latencies[idx] = time.Since(t0)
			}
		}(w)
	}
	wg.Wait()
	dur := time.Since(start)

	if v := firstErr.Load(); v != nil {
		log.Fatalf("[%s] FAILED: %v", name, v)
	}

	sort.Slice(latencies, func(i, j int) bool { return latencies[i] < latencies[j] })
	pct := func(p float64) time.Duration {
		if len(latencies) == 0 {
			return 0
		}
		i := int(float64(len(latencies)-1) * p)
		return latencies[i]
	}

	return benchResult{
		name: name,
		ops:  int64(totalOps),
		dur:  dur,
		qps:  float64(totalOps) / dur.Seconds(),
		p50:  pct(0.50),
		p95:  pct(0.95),
		p99:  pct(0.99),
		p999: pct(0.999),
	}
}

func runBenchTimed(name string, concurrency int, dur time.Duration, fn func(workerID int, rng *rand.Rand) error) benchResult {
	hists := make([]microHist, concurrency)
	counts := make([]int64, concurrency)
	var firstErr atomic.Value
	var wg sync.WaitGroup

	stopAt := time.Now().Add(dur)
	start := time.Now()
	for w := 0; w < concurrency; w++ {
		wg.Add(1)
		go func(workerID int) {
			defer wg.Done()
			rng := rand.New(rand.NewPCG(uint64(workerID+1)*0x9e3779b97f4a7c15, uint64(start.UnixNano())^uint64(workerID)))
			var localOps int64
			h := &hists[workerID]
			for time.Now().Before(stopAt) {
				t0 := time.Now()
				if err := fn(workerID, rng); err != nil {
					firstErr.CompareAndSwap(nil, fmt.Errorf("worker %d: %w", workerID, err))
					return
				}
				h.record(time.Since(t0))
				localOps++
			}
			counts[workerID] = localOps
		}(w)
	}
	wg.Wait()
	elapsed := time.Since(start)

	if v := firstErr.Load(); v != nil {
		log.Fatalf("[%s] FAILED: %v", name, v)
	}

	var merged microHist
	var totalOps int64
	for i := 0; i < concurrency; i++ {
		merged.merge(&hists[i])
		totalOps += counts[i]
	}

	return benchResult{
		name: name,
		ops:  totalOps,
		dur:  elapsed,
		qps:  float64(totalOps) / elapsed.Seconds(),
		p50:  merged.percentile(0.50),
		p95:  merged.percentile(0.95),
		p99:  merged.percentile(0.99),
		p999: merged.percentile(0.999),
	}
}

func fmtDur(d time.Duration) string {
	if d < time.Millisecond {
		return fmt.Sprintf("%.0f us", float64(d.Nanoseconds())/1000.0)
	}
	return fmt.Sprintf("%.2f ms", float64(d.Nanoseconds())/1e6)
}

func runQuickMode(ctx context.Context, db *sql.DB, label, host string, port int) {
	setupStmts := []string{
		`IF OBJECT_ID('dbo.bench_items', 'U') IS NOT NULL DROP TABLE dbo.bench_items`,
		`CREATE TABLE dbo.bench_items (id INT PRIMARY KEY, name NVARCHAR(100) NOT NULL, val INT NOT NULL)`,
	}
	for _, s := range setupStmts {
		if _, err := db.ExecContext(ctx, s); err != nil {
			log.Fatalf("setup %q: %v", s, err)
		}
	}

	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		log.Fatalf("begin seed tx: %v", err)
	}
	for i := 1; i <= 1000; i++ {
		if _, err := tx.ExecContext(ctx, "INSERT INTO dbo.bench_items (id, name, val) VALUES (@p1, @p2, @p3)", i, fmt.Sprintf("item-%04d", i), i*10); err != nil {
			_ = tx.Rollback()
			log.Fatalf("seed row %d: %v", i, err)
		}
	}
	if err := tx.Commit(); err != nil {
		log.Fatalf("commit seed tx: %v", err)
	}

	for i := 1; i <= 200; i++ {
		var id, val int
		var name string
		if err := db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", (i%1000)+1).Scan(&id, &name, &val); err != nil {
			log.Fatalf("warmup: %v", err)
		}
	}
	prewarmPool(ctx, db, 64)

	fmt.Printf("=== Benchmark: %s (%s:%d) ===\n", label, host, port)
	fmt.Printf("%-38s | %10s | %10s | %10s | %10s\n", "Workload", "QPS", "p50", "p95", "p99")
	fmt.Printf("---------------------------------------+------------+------------+------------+-----------\n")

	printRes := func(r benchResult) {
		fmt.Printf("%-38s | %10.0f | %10s | %10s | %10s\n", r.name, r.qps, fmtDur(r.p50), fmtDur(r.p95), fmtDur(r.p99))
	}

	printRes(runBenchOps("1-conn Point SELECT (ad-hoc)", 1, 2000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		q := fmt.Sprintf("SELECT id, name, val FROM dbo.bench_items WHERE id = %d", id)
		return db.QueryRowContext(ctx, q).Scan(&gotID, &name, &val)
	}))

	printRes(runBenchOps("1-conn Point SELECT (sp_executesql)", 1, 2000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		return db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", id).Scan(&gotID, &name, &val)
	}))

	printRes(runBenchOps("1-conn INSERT (autocommit)", 1, 1000, func(_, idx int) error {
		id := 10001 + idx
		_, err := db.ExecContext(ctx, "INSERT INTO dbo.bench_items (id, name, val) VALUES (@p1, @p2, @p3)", id, fmt.Sprintf("ins-%04d", idx), idx)
		return err
	}))

	printRes(runBenchOps("16-conn Concurrent SELECT", 16, 10000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		return db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", id).Scan(&gotID, &name, &val)
	}))

	printRes(runBenchOps("64-conn Concurrent SELECT", 64, 10000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		return db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", id).Scan(&gotID, &name, &val)
	}))

	printRes(runBenchOps("16-conn Concurrent UPDATE", 16, 4000, func(workerID, idx int) error {
		id := (workerID * 10) + (idx % 10) + 1
		_, err := db.ExecContext(ctx, "UPDATE dbo.bench_items SET val = @p1 WHERE id = @p2", idx, id)
		return err
	}))

	printRes(runBenchOps("64-conn Concurrent UPDATE", 64, 4000, func(workerID, idx int) error {
		id := (workerID * 10) + (idx % 10) + 1
		_, err := db.ExecContext(ctx, "UPDATE dbo.bench_items SET val = @p1 WHERE id = @p2", idx, id)
		return err
	}))

	printRes(runBenchOps("1-conn GROUP BY Aggregate (2k rows)", 1, 500, func(_, _ int) error {
		rows, err := db.QueryContext(ctx, "SELECT val % 10 AS bucket, COUNT(*) AS cnt, SUM(val) AS total FROM dbo.bench_items GROUP BY val % 10")
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var b, c, s int
			if err := rows.Scan(&b, &c, &s); err != nil {
				return err
			}
		}
		return rows.Err()
	}))

	_, _ = db.ExecContext(ctx, "DROP TABLE dbo.bench_items")
}

func seedMillionRows(ctx context.Context, db *sql.DB, totalRows int) time.Duration {
	t0 := time.Now()
	setupStmts := []string{
		`IF OBJECT_ID('dbo.bench_accounts', 'U') IS NOT NULL DROP TABLE dbo.bench_accounts`,
		`CREATE TABLE dbo.bench_accounts (
			id INT NOT NULL PRIMARY KEY,
			customer_id INT NOT NULL,
			balance INT NOT NULL,
			status INT NOT NULL,
			payload NVARCHAR(100) NOT NULL
		)`,
	}
	for _, s := range setupStmts {
		if _, err := db.ExecContext(ctx, s); err != nil {
			log.Fatalf("sustained setup %q: %v", s, err)
		}
	}

	// Build multi-row literal INSERT batches of 500 rows (10,000 rows per transaction)
	// Fast and identical on both SQL Server 2022 and PocketTSQL.
	const batchRows = 500
	const txBatches = 20 // 10,000 rows per commit
	payloadPad := strings.Repeat("x", 64)

	var sb strings.Builder
	sb.Grow(batchRows * 96)

	for startID := 1; startID <= totalRows; startID += batchRows * txBatches {
		tx, err := db.BeginTx(ctx, nil)
		if err != nil {
			log.Fatalf("seed begin tx at %d: %v", startID, err)
		}
		for b := 0; b < txBatches; b++ {
			lo := startID + b*batchRows
			if lo > totalRows {
				break
			}
			hi := lo + batchRows - 1
			if hi > totalRows {
				hi = totalRows
			}
			sb.Reset()
			sb.WriteString("INSERT INTO dbo.bench_accounts (id, customer_id, balance, status, payload) VALUES ")
			for id := lo; id <= hi; id++ {
				if id > lo {
					sb.WriteByte(',')
				}
				custID := (id-1)/10 + 1
				fmt.Fprintf(&sb, "(%d,%d,%d,%d,N'acct-%07d-%s')", id, custID, (id*17)%100000, id%4, id, payloadPad)
			}
			if _, err := tx.ExecContext(ctx, sb.String()); err != nil {
				_ = tx.Rollback()
				log.Fatalf("seed insert [%d..%d]: %v", lo, hi, err)
			}
		}
		if err := tx.Commit(); err != nil {
			log.Fatalf("seed commit at %d: %v", startID, err)
		}
	}

	if _, err := db.ExecContext(ctx, `CREATE INDEX ix_bench_accounts_customer ON dbo.bench_accounts (customer_id)`); err != nil {
		log.Fatalf("create secondary index: %v", err)
	}
	return time.Since(t0)
}

func runSustainedMode(ctx context.Context, db *sql.DB, label, host string, port, totalRows, runs int, dur, warmup time.Duration) {
	seedDur := seedMillionRows(ctx, db, totalRows)
	prewarmPool(ctx, db, 64)

	fmt.Printf("=== Sustained Benchmark: %s (%s:%d) ===\n", label, host, port)
	fmt.Printf("Dataset: %d rows + secondary index (seeded in %.2fs) | Warmup: %v | Runs: %d x %v\n",
		totalRows, seedDur.Seconds(), warmup, runs, dur)
	fmt.Printf("%-38s | %10s | %18s | %9s | %9s | %9s | %9s\n",
		"Workload (median of runs)", "Med QPS", "Min..Max QPS", "p50", "p95", "p99", "p99.9")
	fmt.Printf("---------------------------------------+------------+--------------------+-----------+-----------+-----------+----------\n")

	numCustomers := totalRows / 10
	if numCustomers < 1 {
		numCustomers = 1
	}

	runRepeated := func(name string, concurrency int, fn func(workerID int, rng *rand.Rand) error) {
		if warmup > 0 {
			_ = runBenchTimed(name+" [warmup]", concurrency, warmup, fn)
		}
		results := make([]benchResult, runs)
		for r := 0; r < runs; r++ {
			results[r] = runBenchTimed(fmt.Sprintf("%s [run %d]", name, r+1), concurrency, dur, fn)
			fmt.Printf("  [run %d/%d] %-27s | %10.0f QPS | ops=%d | p50=%s p95=%s p99=%s p99.9=%s\n",
				r+1, runs, name, results[r].qps, results[r].ops,
				fmtDur(results[r].p50), fmtDur(results[r].p95), fmtDur(results[r].p99), fmtDur(results[r].p999))
		}
		sort.Slice(results, func(i, j int) bool { return results[i].qps < results[j].qps })
		med := results[len(results)/2]
		minQ := results[0].qps
		maxQ := results[len(results)-1].qps
		fmt.Printf("%-38s | %10.0f | %8.0f..%-8.0f | %9s | %9s | %9s | %9s\n",
			name, med.qps, minQ, maxQ,
			fmtDur(med.p50), fmtDur(med.p95), fmtDur(med.p99), fmtDur(med.p999))
	}

	// 1. 64-conn 80/20 Mixed OLTP (80% point SELECT, 20% point UPDATE across 1M rows)
	// Partition ID ranges per worker for writes to avoid logical row lock deadlock while reading entire 1M table.
	shardSize := totalRows / 64
	if shardSize < 1 {
		shardSize = 1
	}
	runRepeated(fmt.Sprintf("64-conn 80/20 Mixed OLTP (%d rows)", totalRows), 64, func(workerID int, rng *rand.Rand) error {
		if rng.IntN(5) == 0 {
			id := workerID*shardSize + rng.IntN(shardSize) + 1
			_, err := db.ExecContext(ctx, "UPDATE dbo.bench_accounts SET balance = @p1 WHERE id = @p2", rng.IntN(100000), id)
			return err
		}
		id := rng.IntN(totalRows) + 1
		var gotID, bal, st int
		var payload string
		return db.QueryRowContext(ctx, "SELECT id, balance, status, payload FROM dbo.bench_accounts WHERE id = @p1", id).Scan(&gotID, &bal, &st, &payload)
	})

	// 2. 64-conn Uniform Point SELECT across 1M rows
	runRepeated(fmt.Sprintf("64-conn Point SELECT (%d rows)", totalRows), 64, func(_ int, rng *rand.Rand) error {
		id := rng.IntN(totalRows) + 1
		var gotID, bal, st int
		var payload string
		return db.QueryRowContext(ctx, "SELECT id, balance, status, payload FROM dbo.bench_accounts WHERE id = @p1", id).Scan(&gotID, &bal, &st, &payload)
	})

	// 3. 16-conn Secondary-Index Range SELECT (~10 rows per query across 1M rows)
	runRepeated("16-conn Index Range SELECT (10 rows)", 16, func(_ int, rng *rand.Rand) error {
		cid := rng.IntN(numCustomers) + 1
		rows, err := db.QueryContext(ctx, "SELECT id, balance, status FROM dbo.bench_accounts WHERE customer_id = @p1", cid)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var id, bal, st int
			if err := rows.Scan(&id, &bal, &st); err != nil {
				return err
			}
		}
		return rows.Err()
	})

	// 4. 64-conn Concurrent UPDATE across 1M rows (disjoint per worker)
	runRepeated(fmt.Sprintf("64-conn Concurrent UPDATE (%d rows)", totalRows), 64, func(workerID int, rng *rand.Rand) error {
		id := workerID*shardSize + rng.IntN(shardSize) + 1
		_, err := db.ExecContext(ctx, "UPDATE dbo.bench_accounts SET balance = @p1 WHERE id = @p2", rng.IntN(100000), id)
		return err
	})

	// 5. Full-table 1M-row GROUP BY Aggregate (5 repeated executions, median ms)
	aggDurs := make([]time.Duration, 5)
	for i := 0; i < 5; i++ {
		t0 := time.Now()
		rows, err := db.QueryContext(ctx, "SELECT status, COUNT(*) AS cnt, SUM(CAST(balance AS BIGINT)) AS total FROM dbo.bench_accounts GROUP BY status")
		if err != nil {
			log.Fatalf("GROUP BY failed: %v", err)
		}
		for rows.Next() {
			var st int
			var cnt, tot int64
			if err := rows.Scan(&st, &cnt, &tot); err != nil {
				log.Fatalf("GROUP BY scan: %v", err)
			}
		}
		if err := rows.Err(); err != nil {
			log.Fatalf("GROUP BY rows err: %v", err)
		}
		_ = rows.Close()
		aggDurs[i] = time.Since(t0)
	}
	sort.Slice(aggDurs, func(i, j int) bool { return aggDurs[i] < aggDurs[j] })
	fmt.Printf("%d-row Full-Table GROUP BY (5 runs): median=%s (min=%s, max=%s)\n",
		totalRows, fmtDur(aggDurs[2]), fmtDur(aggDurs[0]), fmtDur(aggDurs[4]))

	_, _ = db.ExecContext(ctx, "DROP TABLE dbo.bench_accounts")
}

func main() {
	host := flag.String("host", "127.0.0.1", "TDS server host")
	port := flag.Int("port", 1433, "TDS server port")
	user := flag.String("user", "sa", "TDS login user")
	pass := flag.String("password", "", "TDS login password")
	database := flag.String("database", "master", "Database name")
	label := flag.String("label", "target", "Label for output")
	mode := flag.String("mode", "quick", "Benchmark mode: quick or sustained")
	rows := flag.Int("rows", 1_000_000, "Row count for sustained mode")
	runs := flag.Int("runs", 3, "Repeated runs per workload in sustained mode")
	dur := flag.Duration("duration", 60*time.Second, "Duration per run in sustained mode")
	warmup := flag.Duration("warmup", 10*time.Second, "Warmup duration before each sustained workload")
	waitOnly := flag.Bool("wait-ready", false, "Only wait until SELECT 1 succeeds and print elapsed ms")
	timeoutSec := flag.Int("timeout", 90, "Readiness wait timeout in seconds")
	flag.Parse()

	dsn := makeDSN(*host, *port, *user, *pass, *database)

	if *waitOnly {
		elapsed, err := waitForReady(dsn, time.Duration(*timeoutSec)*time.Second)
		if err != nil {
			log.Fatal(err)
		}
		fmt.Printf("READY_MS=%.1f\n", float64(elapsed.Nanoseconds())/1e6)
		return
	}

	db, err := sql.Open("sqlserver", dsn)
	if err != nil {
		log.Fatalf("sql.Open: %v", err)
	}
	defer db.Close()
	db.SetMaxOpenConns(64)
	db.SetMaxIdleConns(64)
	db.SetConnMaxLifetime(30 * time.Minute)

	ctx := context.Background()
	if err := db.PingContext(ctx); err != nil {
		log.Fatalf("Ping: %v", err)
	}

	switch *mode {
	case "quick":
		runQuickMode(ctx, db, *label, *host, *port)
	case "sustained":
		runSustainedMode(ctx, db, *label, *host, *port, *rows, *runs, *dur, *warmup)
	default:
		log.Fatalf("unknown --mode %q (expected quick or sustained)", *mode)
	}
}
