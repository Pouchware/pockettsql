package compat_test

import (
	"context"
	"database/sql"
	"fmt"
	"testing"
	"time"
)

// Force matching catalog-local object IDs by creating the source and
// the global copy first in their respective databases.
func TestIdentityCopyAcrossCatalogs(t *testing.T) {
	db, stop := startServerWithStorage(t, "--data-dir", t.TempDir())
	defer stop()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	session := func() *sql.Conn {
		t.Helper()
		c, err := db.Conn(ctx)
		if err != nil {
			t.Fatal(err)
		}
		return c
	}
	a := session()
	defer a.Close()
	b := session()
	defer b.Close()
	exec := func(q string) {
		t.Helper()
		if _, err := a.ExecContext(ctx, q); err != nil {
			t.Fatalf("%s: %v", q, err)
		}
	}
	insert := func(c *sql.Conn, table string, want int) {
		t.Helper()
		var id int
		if err := c.QueryRowContext(ctx, "INSERT "+table+"(v) OUTPUT inserted.id VALUES(1)").Scan(&id); err != nil || id != want {
			t.Fatalf("%s expected %d got %d error %v", table, want, id, err)
		}
	}
	exec("CREATE TABLE Original(id INT IDENTITY(3,7),v INT); INSERT Original(v) VALUES(1),(2)")
	exec("SELECT * INTO ##Shared FROM Original")
	exec("SELECT * INTO #Private FROM Original")
	insert(a, "##Shared", 17)
	insert(b, "##Shared", 24)
	exec("BEGIN TRAN")
	insert(a, "##Shared", 31)
	insert(a, "#Private", 17)
	exec("ROLLBACK TRAN")
	insert(b, "##Shared", 38)
	insert(a, "#Private", 24)
	insert(a, "Original", 17)
	var count int
	if err := b.QueryRowContext(ctx, "SELECT COUNT(*) FROM ##Shared").Scan(&count); err != nil || count != 5 {
		t.Fatalf("committed count %d error %v", count, err)
	}
}

// Setup and verification are intentionally outside the backfill timing.
func BenchmarkIdentityBackfill(b *testing.B) {
	db, stop := startServerWithStorage(b, "--data-dir", b.TempDir())
	defer stop()
	db.SetMaxOpenConns(1)
	for _, n := range []int{10000, 50000} {
		b.Run(fmt.Sprint(n), func(b *testing.B) {
			b.StopTimer()
			for i := 0; i < b.N; i++ {
				if _, err := db.Exec(fmt.Sprintf(`CREATE TABLE IdBatch(v INT);
                    CREATE TABLE Digit(d INT);
                    INSERT Digit VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
                    INSERT IdBatch(v) SELECT TOP (%d) 1 FROM Digit a CROSS JOIN Digit b
                    CROSS JOIN Digit c CROSS JOIN Digit d CROSS JOIN Digit e`, n)); err != nil {
					b.Fatal(err)
				}
				b.StartTimer()
				_, err := db.Exec("ALTER TABLE IdBatch ADD k BIGINT IDENTITY(10,3)")
				b.StopTimer()
				if err != nil {
					b.Fatal(err)
				}
				var count, first, last int
				if err := db.QueryRow("SELECT COUNT(DISTINCT k),MIN(k),MAX(k) FROM IdBatch").Scan(&count, &first, &last); err != nil || count != n || first != 10 || last != 10+3*(n-1) {
					b.Fatalf("count %d first %d last %d error %v", count, first, last, err)
				}
				if _, err := db.Exec("DROP TABLE IdBatch; DROP TABLE Digit"); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}
