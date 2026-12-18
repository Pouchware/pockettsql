package main

import (
	"context"
	"database/sql"
	"flag"
	"fmt"
	"log"
	"net/url"
	"sort"
	"sync"
	"sync/atomic"
	"time"

	_ "github.com/microsoft/go-mssqldb"
)

type benchResult struct {
	name string
	ops  int
	dur  time.Duration
	qps  float64
	p50  time.Duration
	p95  time.Duration
	p99  time.Duration
}

func makeDSN(host string, port int, user, pass, database string) string {
	u := &url.URL{
		Scheme: "sqlserver",
		User:   url.UserPassword(user, pass),
		Host:   fmt.Sprintf("%s:%d", host, port),
	}
	q := u.Query()
	q.Set("encrypt", "disable")
	q.Set("connection timeout", "10")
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

func runBench(name string, concurrency, totalOps int, fn func(workerID, opIdx int) error) benchResult {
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
		ops:  totalOps,
		dur:  dur,
		qps:  float64(totalOps) / dur.Seconds(),
		p50:  pct(0.50),
		p95:  pct(0.95),
		p99:  pct(0.99),
	}
}

func fmtDur(d time.Duration) string {
	if d < time.Millisecond {
		return fmt.Sprintf("%.0f us", float64(d.Nanoseconds())/1000.0)
	}
	return fmt.Sprintf("%.2f ms", float64(d.Nanoseconds())/1e6)
}

func main() {
	host := flag.String("host", "127.0.0.1", "TDS server host")
	port := flag.Int("port", 1433, "TDS server port")
	user := flag.String("user", "sa", "TDS login user")
	pass := flag.String("password", "", "TDS login password")
	database := flag.String("database", "master", "Database name")
	label := flag.String("label", "target", "Label for output")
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
	db.SetConnMaxLifetime(5 * time.Minute)

	ctx := context.Background()
	if err := db.PingContext(ctx); err != nil {
		log.Fatalf("Ping: %v", err)
	}

	// Setup schema
	setupStmts := []string{
		`IF OBJECT_ID('dbo.bench_items', 'U') IS NOT NULL DROP TABLE dbo.bench_items`,
		`CREATE TABLE dbo.bench_items (id INT PRIMARY KEY, name NVARCHAR(100) NOT NULL, val INT NOT NULL)`,
	}
	for _, s := range setupStmts {
		if _, err := db.ExecContext(ctx, s); err != nil {
			log.Fatalf("setup %q: %v", s, err)
		}
	}

	// Seed 1,000 rows in a single transaction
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

	// Warmup (200 point selects + pre-open all 64 pooled connections for steady-state measurements)
	for i := 1; i <= 200; i++ {
		var id, val int
		var name string
		if err := db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", (i%1000)+1).Scan(&id, &name, &val); err != nil {
			log.Fatalf("warmup: %v", err)
		}
	}
	{
		var wg sync.WaitGroup
		conns := make([]*sql.Conn, 64)
		for i := 0; i < 64; i++ {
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

	fmt.Printf("=== Benchmark: %s (%s:%d) ===\n", *label, *host, *port)
	fmt.Printf("%-38s | %10s | %10s | %10s | %10s\n", "Workload", "QPS", "p50", "p95", "p99")
	fmt.Printf("---------------------------------------+------------+------------+------------+-----------\n")

	printRes := func(r benchResult) {
		fmt.Printf("%-38s | %10.0f | %10s | %10s | %10s\n", r.name, r.qps, fmtDur(r.p50), fmtDur(r.p95), fmtDur(r.p99))
	}

	// 1. 1-conn Point SELECT (ad-hoc)
	printRes(runBench("1-conn Point SELECT (ad-hoc)", 1, 2000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		q := fmt.Sprintf("SELECT id, name, val FROM dbo.bench_items WHERE id = %d", id)
		return db.QueryRowContext(ctx, q).Scan(&gotID, &name, &val)
	}))

	// 2. 1-conn Point SELECT (sp_executesql)
	printRes(runBench("1-conn Point SELECT (sp_executesql)", 1, 2000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		return db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", id).Scan(&gotID, &name, &val)
	}))

	// 3. 1-conn INSERT (1,000 rows)
	printRes(runBench("1-conn INSERT (autocommit)", 1, 1000, func(_, idx int) error {
		id := 10001 + idx
		_, err := db.ExecContext(ctx, "INSERT INTO dbo.bench_items (id, name, val) VALUES (@p1, @p2, @p3)", id, fmt.Sprintf("ins-%04d", idx), idx)
		return err
	}))

	// 4. 16-conn Concurrent SELECT
	printRes(runBench("16-conn Concurrent SELECT", 16, 10000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		return db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", id).Scan(&gotID, &name, &val)
	}))

	// 5. 64-conn Concurrent SELECT
	printRes(runBench("64-conn Concurrent SELECT", 64, 10000, func(_, idx int) error {
		id := (idx % 1000) + 1
		var gotID, val int
		var name string
		return db.QueryRowContext(ctx, "SELECT id, name, val FROM dbo.bench_items WHERE id = @p1", id).Scan(&gotID, &name, &val)
	}))

	// 6. 16-conn Concurrent UPDATE (disjoint rows per worker)
	printRes(runBench("16-conn Concurrent UPDATE", 16, 4000, func(workerID, idx int) error {
		id := (workerID * 10) + (idx % 10) + 1
		_, err := db.ExecContext(ctx, "UPDATE dbo.bench_items SET val = @p1 WHERE id = @p2", idx, id)
		return err
	}))

	// 7. 64-conn Concurrent UPDATE (disjoint rows per worker)
	printRes(runBench("64-conn Concurrent UPDATE", 64, 4000, func(workerID, idx int) error {
		id := (workerID * 10) + (idx % 10) + 1
		_, err := db.ExecContext(ctx, "UPDATE dbo.bench_items SET val = @p1 WHERE id = @p2", idx, id)
		return err
	}))

	// 8. 1-conn GROUP BY Aggregate (2,000 rows)
	printRes(runBench("1-conn GROUP BY Aggregate (2k rows)", 1, 500, func(_, _ int) error {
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

	// Cleanup table
	_, _ = db.ExecContext(ctx, "DROP TABLE dbo.bench_items")
}
