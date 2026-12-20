package compat_test

import (
	"bytes"
	"context"
	"os"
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
	checkRestart(t, false)
}

func TestInFlightWatermarkCrash(t *testing.T) {
	if os.Getenv("POCKETTSQL_CRASH_PROBE") != "1" {
		t.Skip("opt-in in-flight allocation crash probe, see docs/correctness.md")
	}
	checkRestart(t, true)
}

func checkRestart(t *testing.T, crash bool) {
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
	var restored, next []byte
	if err := db.QueryRow("SELECT rv FROM StampRestart WHERE k=1").Scan(&restored); err != nil {
		t.Fatal(err)
	}
	if err := db.QueryRow("UPDATE StampRestart SET k=3 OUTPUT inserted.rv WHERE k=1").Scan(&next); err != nil {
		t.Fatal(err)
	}
	if len(original) != 8 || len(aborted) != 8 || len(next) != 8 || !bytes.Equal(original, restored) ||
		bytes.Equal(original, aborted) || bytes.Equal(next, aborted) || bytes.Equal(next, original) {
		t.Fatalf("original %x aborted %x restored %x next %x", original, aborted, restored, next)
	}
}
