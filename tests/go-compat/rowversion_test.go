package compat_test

import (
	"bytes"
	"context"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestRollbackWatermark(t *testing.T) {
	t.Run("memory", func(t *testing.T) { checkRollbackWatermark(t, "--memory") })
	t.Run("directory", func(t *testing.T) { checkRollbackWatermark(t, "--data-dir", t.TempDir()) })
}

func checkRollbackWatermark(t *testing.T, storage ...string) {
	db, stop := startServerWithStorage(t, storage...)
	defer stop()
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()
	a, err := db.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer a.Close()
	b, err := db.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer b.Close()
	if _, err := a.ExecContext(ctx, "CREATE TABLE StampRace(k INT PRIMARY KEY, rv ROWVERSION); INSERT StampRace(k) VALUES(1),(2)"); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 50; i++ {
		if _, err := a.ExecContext(ctx, "BEGIN TRAN"); err != nil {
			t.Fatal(err)
		}
		var aborted, committed []byte
		if err := a.QueryRowContext(ctx, "UPDATE StampRace SET k=k OUTPUT inserted.rv WHERE k=1").Scan(&aborted); err != nil {
			t.Fatal(err)
		}
		done := make(chan error, 1)
		started := make(chan struct{})
		go func() {
			close(started)
			done <- b.QueryRowContext(ctx, "UPDATE StampRace SET k=k OUTPUT inserted.rv WHERE k=2").Scan(&committed)
		}()
		<-started
		_, err = a.ExecContext(ctx, "ROLLBACK TRAN")
		writeErr := <-done
		if err != nil || writeErr != nil {
			t.Fatalf("round %d rollback %v writer %v", i, err, writeErr)
		}
		if len(aborted) != 8 || len(committed) != 8 || bytes.Equal(aborted, committed) {
			t.Fatalf("round %d aborted %x committed %x", i, aborted, committed)
		}
	}
}

// Restart only after confirmed rollback. Killing a server with an uncommitted
// allocation is a separate schedule and has different durability requirements.
func TestRollbackWatermarkRestart(t *testing.T) {
	checkRestart(t, false, false)
}

func TestInFlightWatermarkCrash(t *testing.T) {
	t.Run("single", func(t *testing.T) { checkRestart(t, true, false) })
	t.Run("multipleRanges", func(t *testing.T) { checkRestart(t, true, true) })
}

func checkRestart(t *testing.T, crash, multiple bool) {
	dir := t.TempDir()
	var original, aborted []byte
	func() {
		db, stop, process := launchTestServer(t, "--data-dir", dir)
		defer stop()
		ctx := context.Background()
		conn, err := db.Conn(ctx)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Close()
		if _, err := conn.ExecContext(ctx, "CREATE TABLE StampRestart(k INT PRIMARY KEY, rv ROWVERSION)"); err != nil {
			t.Fatal(err)
		}
		if err := conn.QueryRowContext(ctx, "INSERT StampRestart(k) OUTPUT inserted.rv VALUES(1)").Scan(&original); err != nil {
			t.Fatal(err)
		}
		if _, err := conn.ExecContext(ctx, "BEGIN TRAN"); err != nil {
			t.Fatal(err)
		}
		if err := conn.QueryRowContext(ctx, "UPDATE StampRestart SET k=2 OUTPUT inserted.rv").Scan(&aborted); err != nil {
			t.Fatal(err)
		}
		if multiple {
			// Expose tokens from a second reservation inside the same
			// uncommitted transaction, then lose the entire transaction.
			if _, err := conn.ExecContext(ctx, `CREATE TABLE D(d INT);
                INSERT D VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
                INSERT StampRestart(k) SELECT TOP (5000) 10+a.d+10*b.d+100*c.d+1000*d.d
                FROM D a CROSS JOIN D b CROSS JOIN D c CROSS JOIN D d`); err != nil {
				t.Fatal(err)
			}
			var rows int
			if err := conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM StampRestart").Scan(&rows); err != nil || rows != 5001 {
				t.Fatalf("inside transaction rows %d error %v", rows, err)
			}
			if err := conn.QueryRowContext(ctx, "SELECT @@DBTS").Scan(&aborted); err != nil {
				t.Fatal(err)
			}
		}
		if crash {
			if err := process.Kill(); err != nil {
				t.Fatal(err)
			}
			return
		}
		if _, err := conn.ExecContext(ctx, "ROLLBACK TRAN"); err != nil {
			t.Fatal(err)
		}
	}()
	db, stop := startServerWithStorage(t, "--data-dir", dir)
	defer stop()
	var count int
	if err := db.QueryRow("SELECT COUNT(*) FROM StampRestart").Scan(&count); err != nil || count != 1 {
		t.Fatalf("after restart rows %d error %v", count, err)
	}
	var restored, next []byte
	if err := db.QueryRow("SELECT rv FROM StampRestart WHERE k=1").Scan(&restored); err != nil {
		t.Fatal(err)
	}
	if err := db.QueryRow("UPDATE StampRestart SET k=3 OUTPUT inserted.rv WHERE k=1").Scan(&next); err != nil {
		t.Fatal(err)
	}
	if len(original) != 8 || len(aborted) != 8 || len(next) != 8 || !bytes.Equal(original, restored) ||
		bytes.Equal(original, aborted) || bytes.Compare(next, aborted) <= 0 || bytes.Equal(next, original) {
		t.Fatalf("original %x aborted %x restored %x next %x", original, aborted, restored, next)
	}
}

func TestUnavailableWatermarkStorage(t *testing.T) {
	dir := t.TempDir()
	db, stop := startServerWithStorage(t, "--data-dir", dir)
	defer stop()
	if _, err := db.Exec("CREATE TABLE StampFailure(k INT,rv ROWVERSION)"); err != nil {
		t.Fatal(err)
	}
	blocked := filepath.Join(dir, ".pockettsql-rowversions.sqlite")
	if err := os.Mkdir(blocked, 0700); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("INSERT StampFailure(k) VALUES(1)"); err == nil {
		t.Fatal("write succeeded without durable reservation")
	}
	var count int
	if err := db.QueryRow("SELECT COUNT(*) FROM StampFailure").Scan(&count); err != nil || count != 0 {
		t.Fatalf("count %d error %v", count, err)
	}
	if err := os.Remove(blocked); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("INSERT StampFailure(k) VALUES(2)"); err != nil {
		t.Fatal(err)
	}
}

// Compare identical writes on directory storage, including periodic range
// refills. The warmup allocates the first range outside the timed section.
func BenchmarkStampUpdates(b *testing.B) {
	for _, variant := range []struct{ name, extra string }{
		{"plain", ""}, {"rowversion", ", rv ROWVERSION"},
	} {
		b.Run(variant.name, func(b *testing.B) {
			db, stop := startServerWithStorage(b, "--data-dir", b.TempDir())
			defer stop()
			db.SetMaxOpenConns(1)
			if _, err := db.Exec("CREATE TABLE StampBench(k INT PRIMARY KEY,v INT" + variant.extra + `);
                CREATE TABLE D(d INT);
                INSERT D VALUES(0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
                INSERT StampBench(k,v) SELECT TOP (5000) a.d+10*b.d+100*c.d+1000*d.d,0
                FROM D a CROSS JOIN D b CROSS JOIN D c CROSS JOIN D d`); err != nil {
				b.Fatal(err)
			}
			b.ResetTimer()
			for i := 0; i < b.N; i++ {
				if _, err := db.Exec("UPDATE StampBench SET v=v+1"); err != nil {
					b.Fatal(err)
				}
			}
			b.StopTimer()
			var count int
			if err := db.QueryRow("SELECT COUNT(*) FROM StampBench WHERE v=@p1", b.N).Scan(&count); err != nil || count != 5000 {
				b.Fatalf("updated rows %d error %v", count, err)
			}
			if variant.name == "rowversion" {
				if err := db.QueryRow("SELECT COUNT(DISTINCT rv) FROM StampBench").Scan(&count); err != nil || count != 5000 {
					b.Fatalf("distinct tokens %d error %v", count, err)
				}
			}
		})
	}
}

func TestWatermarkBackupAndRename(t *testing.T) {
	dir := t.TempDir()
	db, stop := startServerWithStorage(t, "--data-dir", dir, "--backup-dir", dir)
	defer stop()
	ctx := context.Background()
	conn, err := db.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	exec := func(q string) {
		t.Helper()
		if _, err := conn.ExecContext(ctx, q); err != nil {
			t.Fatalf("%s: %v", q, err)
		}
	}
	token := func(q string) []byte {
		t.Helper()
		var b []byte
		if err := conn.QueryRowContext(ctx, q).Scan(&b); err != nil || len(b) != 8 {
			t.Fatalf("%s: %x %v", q, b, err)
		}
		return b
	}
	exec("CREATE DATABASE StampOriginal")
	exec("USE StampOriginal")
	exec("CREATE TABLE Changes(k INT,rv ROWVERSION)")
	first := token("INSERT Changes(k) OUTPUT inserted.rv VALUES(1)")
	exec("USE master")
	exec("BACKUP DATABASE StampOriginal TO DISK = 'stamp.bak'")
	exec("USE StampOriginal")
	second := token("UPDATE Changes SET k=2 OUTPUT inserted.rv")
	exec("USE master")
	exec("EXEC sp_renamedb 'StampOriginal','StampRenamed'")
	exec("USE StampRenamed")
	if !bytes.Equal(second, token("SELECT rv FROM Changes WHERE k=2")) {
		t.Fatal("rename changed stored stamp")
	}
	third := token("UPDATE Changes SET k=3 OUTPUT inserted.rv")
	exec("USE master")
	exec("RESTORE DATABASE StampRenamed FROM DISK = 'stamp.bak' WITH REPLACE")
	exec("USE StampRenamed")
	if !bytes.Equal(first, token("SELECT rv FROM Changes WHERE k=1")) {
		t.Fatal("restore changed stored stamp")
	}
	next := token("UPDATE Changes SET k=4 OUTPUT inserted.rv")
	if bytes.Compare(first, second) >= 0 || bytes.Compare(second, third) >= 0 || bytes.Compare(third, next) >= 0 {
		t.Fatalf("first %x second %x third %x next %x", first, second, third, next)
	}
}

func TestWatermarkSeparateProcesses(t *testing.T) {
	dir := t.TempDir()
	a, stopA := startServerWithStorage(t, "--data-dir", dir)
	defer stopA()
	if _, err := a.Exec("CREATE TABLE StampShared(k INT,rv ROWVERSION); INSERT StampShared(k) VALUES(1)"); err != nil {
		t.Fatal(err)
	}
	b, stopB := startServerWithStorage(t, "--data-dir", dir)
	defer stopB()
	var prev []byte
	for i := 0; i < 12; i++ {
		writer := a
		if i%2 == 1 {
			writer = b
		}
		var next []byte
		if err := writer.QueryRow("UPDATE StampShared SET k=k+1 OUTPUT inserted.rv").Scan(&next); err != nil {
			t.Fatal(err)
		}
		if len(next) != 8 || bytes.Compare(next, prev) <= 0 {
			t.Fatalf("round %d previous %x next %x", i, prev, next)
		}
		prev = next
	}
}
