package compat_test

import (
	"fmt"
	"testing"
)

// BenchmarkUpdateOutput times the write over a warm TDS connection. Fixture
// creation, validation and cleanup are outside the timed section. Bound the
// capture table to one statement even when Go calibrates the iteration count.
func BenchmarkUpdateOutput(b *testing.B) {
	for _, size := range []int{10000, 50000} {
		for _, mode := range []string{"plain-one", "capture-one", "plain-all", "capture-all"} {
			b.Run(fmt.Sprintf("%d/%s", size, mode), func(b *testing.B) {
				db, cleanup := startTestServer(b)
				defer cleanup()
				db.SetMaxOpenConns(1)
				exec := func(q string) {
					b.Helper()
					if _, err := db.Exec(q); err != nil {
						b.Fatal(err)
					}
				}
				exec(fmt.Sprintf(`CREATE TABLE Src(k INT PRIMARY KEY,v INT);
                    CREATE TABLE Sink(seq INT IDENTITY(10,3),delta INT);
                    CREATE TABLE Digits(i INT);
                    INSERT Digits VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
                    INSERT Src SELECT TOP (%d) a.i+10*b.i+100*c.i+1000*d.i+10000*e.i,10
                    FROM Digits a CROSS JOIN Digits b CROSS JOIN Digits c CROSS JOIN Digits d CROSS JOIN Digits e;`, size))
				var first, count int
				if err := db.QueryRow("SELECT MIN(k), COUNT(*) FROM Src").Scan(&first, &count); err != nil {
					b.Fatal(err)
				}
				if count != size {
					b.Fatalf("fixture has %d rows", count)
				}
				q := "UPDATE Src SET v=v+1"
				capture := mode == "capture-one" || mode == "capture-all"
				if capture {
					q += " OUTPUT inserted.v-deleted.v INTO Sink(delta)"
				}
				affected := size
				if mode == "plain-one" || mode == "capture-one" {
					affected = 1
					q += fmt.Sprintf(" WHERE k=%d", first)
				}
				b.ResetTimer()
				b.StopTimer()
				for i := 0; i <= b.N; i++ {
					if i > 0 {
						b.StartTimer()
					}
					exec(q)
					if i > 0 {
						b.StopTimer()
					}
					if capture {
						var n, sum, distinctIDs int
						if err := db.QueryRow("SELECT COUNT(*), SUM(delta), COUNT(DISTINCT seq) FROM Sink").Scan(&n, &sum, &distinctIDs); err != nil {
							b.Fatal(err)
						}
						if n != affected || sum != affected || distinctIDs != affected {
							b.Fatalf("capture rows=%d delta=%d keys=%d", n, sum, distinctIDs)
						}
						exec("DELETE FROM Sink")
					}
				}
				var sum int64
				if err := db.QueryRow("SELECT SUM(CAST(v AS BIGINT)) FROM Src").Scan(&sum); err != nil {
					b.Fatal(err)
				}
				if want := int64(size)*10 + int64(b.N+1)*int64(affected); sum != want {
					b.Fatalf("source sum=%d want=%d", sum, want)
				}
				b.ReportMetric(float64(affected)*float64(b.N)/b.Elapsed().Seconds(), "rows/s")
			})
		}
	}
}
