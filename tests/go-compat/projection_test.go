package compat_test

import "testing"

// Each shape must return precisely the same middle 500 keys. The filter
// references an input column that is absent from the output schema.
func BenchmarkDerivedProjection(b *testing.B) {
	db, cleanup := startTestServer(b)
	defer cleanup()
	db.SetMaxOpenConns(1)
	if _, err := db.Exec(`CREATE TABLE SourceKeys(k INT PRIMARY KEY, tag INT NOT NULL);
        CREATE TABLE Digits(i INT);
        INSERT Digits VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
        INSERT SourceKeys SELECT i+10*j+100*l,i+10*j+100*l
        FROM Digits CROSS JOIN (SELECT i AS j FROM Digits) b
        CROSS JOIN (SELECT i AS l FROM Digits) c`); err != nil {
		b.Fatal(err)
	}
	for _, test := range []struct{ name, sql string }{
		{"direct", "SELECT k AS x FROM SourceKeys WHERE tag>=250 AND k<750 ORDER BY k"},
		{"named", "SELECT d.x FROM (SELECT k AS x FROM SourceKeys WHERE tag>=250) d WHERE d.x<750 ORDER BY d.x"},
		{"wildcard", "SELECT d.* FROM (SELECT k AS x FROM SourceKeys WHERE tag>=250) d WHERE d.x<750 ORDER BY d.x"},
		{"nested", "SELECT d.x FROM (SELECT q.k AS x FROM (SELECT k FROM SourceKeys WHERE tag>=250) q) d WHERE d.x<750 ORDER BY d.x"},
	} {
		b.Run(test.name, func(b *testing.B) {
			read := func() {
				rows, err := db.Query(test.sql)
				if err != nil {
					b.Fatal(err)
				}
				defer rows.Close()
				cols, err := rows.Columns()
				if err != nil || len(cols) != 1 || cols[0] != "x" {
					b.Fatalf("columns %v error %v", cols, err)
				}
				next := 250
				for rows.Next() {
					var k int
					if err := rows.Scan(&k); err != nil {
						b.Fatal(err)
					}
					if k != next {
						b.Fatalf("expected %d got %d", next, k)
					}
					next++
				}
				if err := rows.Err(); err != nil {
					b.Fatal(err)
				}
				if next != 750 {
					b.Fatalf("expected 500 rows got %d", next-250)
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
