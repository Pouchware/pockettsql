package compat_test

import "testing"

// Compare equally selective predicates. Cast the constant once in the
// control query. The other paths exercise common-type selection per row.
func BenchmarkTemporalKeys(b *testing.B) {
	db, cleanup := startTestServer(b)
	defer cleanup()
	db.SetMaxOpenConns(1)
	if _, err := db.Exec(`CREATE TABLE Digits(i INT NOT NULL);
        INSERT Digits VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
        CREATE TABLE Dates(k INT PRIMARY KEY,d DATE,stamp DATETIME2(7));
        INSERT Dates SELECT a.i+10*b.i+100*c.i,
          CAST('20251212' AS DATE),
          CASE WHEN b.i<5 THEN CAST('20251212' AS DATETIME2(7))
               ELSE CAST('2025-12-12T00:00:00.0000001' AS DATETIME2(7)) END
        FROM Digits a CROSS JOIN Digits b CROSS JOIN Digits c`); err != nil {
		b.Fatal(err)
	}
	for _, test := range []struct{ name, condition string }{
		{"same_type", "stamp=CAST('20251212' AS DATETIME2(7))"},
		{"explicit", "stamp=CAST(d AS DATETIME2(7))"},
		{"implicit", "stamp=d"},
	} {
		b.Run(test.name, func(b *testing.B) {
			sql := "SELECT COUNT(*) FROM Dates WHERE " + test.condition
			query := func() {
				var n int
				if err := db.QueryRow(sql).Scan(&n); err != nil {
					b.Fatal(err)
				}
				if n != 500 {
					b.Fatalf("expected 500 midnight matches, got %d", n)
				}
			}
			query()
			b.ResetTimer()
			for i := 0; i < b.N; i++ {
				query()
			}
		})
	}
}
