package compat_test

import (
	"fmt"
	"testing"
)

// Time only ALTER over TDS. Build new source rows and verify each rewrite
// outside the timed section so an accidental metadata-only change cannot win.
func BenchmarkIntegerRewrite(b *testing.B) {
	db, cleanup := startTestServer(b)
	defer cleanup()
	db.SetMaxOpenConns(1)
	if _, err := db.Exec("CREATE TABLE Digits(i INT NOT NULL); INSERT Digits VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9)"); err != nil {
		b.Fatal(err)
	}
	for _, size := range []int{1000, 10000} {
		b.Run(fmt.Sprint(size), func(b *testing.B) {
			b.StopTimer()
			for i := 0; i < b.N; i++ {
				setup := fmt.Sprintf(`CREATE TABLE MetricText(k INT PRIMARY KEY, v NVARCHAR(40) NULL);
                    INSERT MetricText SELECT TOP (%d) a.i+10*b.i+100*c.i+1000*d.i,
                    CASE WHEN a.i=0 THEN N'010' ELSE N'2' END
                    FROM Digits a CROSS JOIN Digits b CROSS JOIN Digits c CROSS JOIN Digits d ORDER BY 1`, size)
				if _, err := db.Exec(setup); err != nil {
					b.Fatal(err)
				}
				b.StartTimer()
				_, err := db.Exec("ALTER TABLE MetricText ALTER COLUMN v BIGINT NULL")
				b.StopTimer()
				if err != nil {
					b.Fatal(err)
				}
				var count, minV, maxV int64
				if err := db.QueryRow("SELECT COUNT(*), MIN(v), MAX(v) FROM MetricText").Scan(&count, &minV, &maxV); err != nil {
					b.Fatal(err)
				}
				if count != int64(size) || minV != 2 || maxV != 10 {
					b.Fatalf("unexpected count/min/max %d/%d/%d", count, minV, maxV)
				}
				if _, err := db.Exec("DROP TABLE MetricText"); err != nil {
					b.Fatal(err)
				}
			}
		})
	}
}
