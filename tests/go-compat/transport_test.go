package compat_test

import (
	"encoding/json"
	"fmt"
	"testing"
)

// Report full wire cost including validation on a reused connection.
// Numeric tokens must survive the driver and parser without a float roundtrip.
func BenchmarkDocumentTransport(b *testing.B) {
	db, cleanup := startTestServer(b)
	defer cleanup()
	db.SetMaxOpenConns(1)
	if _, err := db.Exec(`CREATE TABLE Digits(i INT NOT NULL);
        INSERT Digits VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
        CREATE TABLE Readings(k INT PRIMARY KEY, v DECIMAL(38,9) NOT NULL);
        INSERT Readings SELECT a.i+10*b.i+100*c.i,CAST(12345678901234567890.123456789 AS DECIMAL(38,9))
        FROM Digits a CROSS JOIN Digits b CROSS JOIN Digits c`); err != nil {
		b.Fatal(err)
	}
	const direct = "SELECT k,v FROM Readings ORDER BY k FOR JSON PATH"
	const apply = "SELECT r.k,x.v FROM Readings r CROSS APPLY (SELECT r.v AS v) x ORDER BY r.k FOR JSON PATH"
	for _, test := range []struct{ name, sql string }{
		{"direct", direct}, {"nested", fmt.Sprintf("SELECT (%s) AS j", direct)},
		{"apply", apply}, {"nestedApply", fmt.Sprintf("SELECT (%s) AS j", apply)},
	} {
		b.Run(test.name, func(b *testing.B) {
			read := func() {
				var data []byte
				if err := db.QueryRow(test.sql).Scan(&data); err != nil {
					b.Fatal(err)
				}
				var rows []struct {
					K int
					V json.RawMessage
				}
				if err := json.Unmarshal(data, &rows); err != nil {
					b.Fatal(err)
				}
				if len(rows) != 1000 {
					b.Fatalf("got %d rows", len(rows))
				}
				for i, r := range rows {
					if r.K != i || string(r.V) != "12345678901234567890.123456789" {
						b.Fatalf("row %d got k=%d v=%s", i, r.K, r.V)
					}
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
