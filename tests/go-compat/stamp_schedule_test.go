package compat_test

import (
	"context"
	"database/sql"
	"encoding/binary"
	"fmt"
	"math/rand"
	"testing"
	"time"
)

// Model the visible rows separately from the set of all exposed tokens.
// Every step verifies the complete ordered table, so a failure reports
// the first failing prefix. Re-run a single seed with go test -run
// TestStampSchedules/<seed> -count=1.
func TestStampSchedules(t *testing.T) {
	for _, seed := range []int64{1907, 4513, 8821} {
		t.Run(fmt.Sprint(seed), func(t *testing.T) {
			db, stop := startServerWithStorage(t, "--data-dir", t.TempDir())
			defer stop()
			if seed == 4513 {
				db.SetMaxIdleConns(0)
			} // Force disconnect instead of a pooled reset.
			ctx, cancel := context.WithTimeout(context.Background(), 45*time.Second)
			defer cancel()
			var conn *sql.Conn
			connect := func() {
				t.Helper()
				var err error
				conn, err = db.Conn(ctx)
				if err != nil {
					t.Fatal(err)
				}
			}
			connect()
			defer func() {
				if conn != nil {
					conn.Close()
				}
			}()
			rng := rand.New(rand.NewSource(seed))
			step := 0
			exec := func(q string) {
				t.Helper()
				if _, err := conn.ExecContext(ctx, q); err != nil {
					t.Fatalf("step %d %s: %v", step, q, err)
				}
			}
			exec("CREATE TABLE StampModel(k INT PRIMARY KEY,v INT,rv ROWVERSION)")
			type row struct {
				v     int
				stamp uint64
			}
			type state [4]row
			var live, base state
			var marks []state
			var high uint64
			readStamp := func(b []byte) uint64 {
				t.Helper()
				if len(b) != 8 {
					t.Fatalf("step %d invalid stamp %x", step, b)
				}
				return binary.BigEndian.Uint64(b)
			}
			write := func(k, v int, init bool) {
				t.Helper()
				q := fmt.Sprintf("UPDATE StampModel SET v=%d OUTPUT inserted.rv WHERE k=%d", v, k)
				if init {
					q = fmt.Sprintf("INSERT StampModel(k,v) OUTPUT inserted.rv VALUES(%d,%d)", k, v)
				}
				var buf []byte
				if err := conn.QueryRowContext(ctx, q).Scan(&buf); err != nil {
					t.Fatalf("step %d %s: %v", step, q, err)
				}
				stamp := readStamp(buf)
				if stamp <= high {
					t.Fatalf("step %d issued %d after %d", step, stamp, high)
				}
				high = stamp
				live[k] = row{v, stamp}
			}
			for k := range live {
				write(k, 0, true)
			}
			verify := func() {
				t.Helper()
				rows, err := conn.QueryContext(ctx, "SELECT k,v,rv FROM StampModel ORDER BY k")
				if err != nil {
					t.Fatalf("step %d: %v", step, err)
				}
				defer rows.Close()
				i := 0
				for rows.Next() {
					var k, v int
					var buf []byte
					if err := rows.Scan(&k, &v, &buf); err != nil {
						t.Fatal(err)
					}
					got := row{v, readStamp(buf)}
					if i >= len(live) || k != i || got != live[i] {
						t.Fatalf("step %d key %d got %v expected table %v", step, k, got, live)
					}
					i++
				}
				if rows.Err() != nil || i != len(live) {
					t.Fatalf("step %d count %d error %v", step, i, rows.Err())
				}
			}
			active := false
			for step = 1; step <= 120; step++ {
				switch action := rng.Intn(10); {
				case !active && action < 4:
					exec("BEGIN TRAN")
					base = live
					active = true
				case active && action == 0:
					exec("ROLLBACK TRAN")
					live = base
					active = false
					marks = marks[:0]
				case active && action == 1:
					exec("COMMIT TRAN")
					active = false
					marks = marks[:0]
				case active && action == 2:
					exec("SAVE TRAN part")
					marks = append(marks, live)
				case len(marks) > 0 && action == 3:
					exec("ROLLBACK TRAN part")
					live = marks[len(marks)-1]
					marks = marks[:len(marks)-1]
				case action == 4:
					if err := conn.Close(); err != nil {
						t.Fatal(err)
					}
					connect()
					if active {
						live = base
						active = false
						marks = marks[:0]
					}
				default:
					write(rng.Intn(len(live)), rng.Intn(5), false)
				}
				verify()
			}
			if active {
				exec("ROLLBACK TRAN")
				live = base
				verify()
			}
		})
	}
}
