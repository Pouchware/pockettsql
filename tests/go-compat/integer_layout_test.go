package compat_test

import "testing"

// Compare identical non-NULL values through both TDS integer layouts.
// Include network and driver decoding, excluding setup and the first read.
func BenchmarkIntegerLayout(b *testing.B) {
	for _, decl := range []string{"NOT NULL", "NULL"} {
		b.Run(decl, func(b *testing.B) {
			db, cleanup := startTestServer(b)
			defer cleanup()
			db.SetMaxOpenConns(1)
			_, err := db.Exec("CREATE TABLE LayoutRows(k INT " + decl + ", n BIGINT " + decl + ");" + `
                CREATE TABLE Digits(i INT);
                INSERT Digits VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
                INSERT LayoutRows SELECT a.i+10*b.i+100*c.i+1000*d.i, CAST(-9007199254740993 AS BIGINT)
                FROM Digits a CROSS JOIN Digits b CROSS JOIN Digits c CROSS JOIN Digits d`)
			if err != nil {
				b.Fatal(err)
			}
			read := func() {
				rows, err := db.Query("SELECT k,n FROM LayoutRows")
				if err != nil {
					b.Fatal(err)
				}
				defer rows.Close()
				var seen [10000]bool
				count := 0
				for rows.Next() {
					var k int
					var n int64
					if err := rows.Scan(&k, &n); err != nil {
						b.Fatal(err)
					}
					if k < 0 || k >= len(seen) || seen[k] || n != -9007199254740993 {
						b.Fatalf("invalid or repeated row (%d, %d)", k, n)
					}
					seen[k] = true
					count++
				}
				if err := rows.Err(); err != nil {
					b.Fatal(err)
				}
				if count != len(seen) {
					b.Fatalf("got %d rows", count)
				}
			}
			read()
			b.ResetTimer()
			for i := 0; i < b.N; i++ {
				read()
			}
		})
	}
}
