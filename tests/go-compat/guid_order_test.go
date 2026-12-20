package compat_test

import (
	"fmt"
	"strings"
	"testing"
)

// The first and last fields impose opposite orderings. Compare the
// GUID expression with an equivalent integer ORDER BY over the same rows.
func BenchmarkGuidOrder(b *testing.B) {
	db, cleanup := startTestServer(b)
	defer cleanup()
	db.SetMaxOpenConns(1)
	const size = 1000
	rows := make([]string, size)
	for i := range rows {
		rows[(i*317)%size] = fmt.Sprintf("(%d,'%08x-0000-0000-0000-%012x')", i, size-i, i)
	}
	if _, err := db.Exec("CREATE TABLE KeysToSort(id INT NOT NULL, g UNIQUEIDENTIFIER NOT NULL); INSERT KeysToSort VALUES " + strings.Join(rows, ",")); err != nil {
		b.Fatal(err)
	}
	for _, key := range []string{"id", "g"} {
		b.Run(key, func(b *testing.B) {
			sql := "SELECT id FROM KeysToSort ORDER BY " + key
			read := func() {
				rs, err := db.Query(sql)
				if err != nil {
					b.Fatal(err)
				}
				defer rs.Close()
				count := 0
				for rs.Next() {
					var id int
					if err := rs.Scan(&id); err != nil {
						b.Fatal(err)
					}
					if id != count {
						b.Fatalf("position %d got %d", count, id)
					}
					count++
				}
				if err := rs.Err(); err != nil {
					b.Fatal(err)
				}
				if count != size {
					b.Fatalf("returned %d keys", count)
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
