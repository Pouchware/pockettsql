package compat_test

import (
	"context"
	"database/sql"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"testing"
	"time"

	_ "github.com/microsoft/go-mssqldb"
)

func getFreePort(t testing.TB) int {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("failed to bind free port: %v", err)
	}
	port := ln.Addr().(*net.TCPAddr).Port
	_ = ln.Close()
	return port
}

func startTestServer(t testing.TB) (*sql.DB, func()) {
	return startServerWithStorage(t, "--memory")
}

func startServerWithStorage(t testing.TB, storage ...string) (*sql.DB, func()) {
	db, stop, _ := launchTestServer(t, storage...)
	return db, stop
}

func launchTestServer(t testing.TB, storage ...string) (*sql.DB, func(), *os.Process) {
	t.Helper()
	repoRoot, err := filepath.Abs("../..")
	if err != nil {
		t.Fatalf("abs path: %v", err)
	}
	binName := "pockettsql-server"
	if runtime.GOOS == "windows" {
		binName = "pockettsql-server.exe"
	}
	target := os.Getenv("CARGO_TARGET_DIR")
	if target == "" {
		target = "target"
	}
	if !filepath.IsAbs(target) {
		target = filepath.Join(repoRoot, target)
	}
	binPath := filepath.Join(target, "debug", binName)
	port := getFreePort(t)
	args := []string{"--host", "127.0.0.1", "--port", fmt.Sprintf("%d", port)}
	cmd := exec.Command(binPath, append(args, storage...)...)
	cmd.Dir = repoRoot
	cmd.Env = append(os.Environ(), "MSSQL_SA_PASSWORD=TestPass123!")
	if err := cmd.Start(); err != nil {
		t.Fatalf("start pockettsql-server: %v", err)
	}

	dsn := fmt.Sprintf("sqlserver://sa:TestPass123!@127.0.0.1:%d?database=master&encrypt=disable&connection+timeout=5", port)
	db, err := sql.Open("sqlserver", dsn)
	if err != nil {
		_ = cmd.Process.Kill()
		t.Fatalf("sql.Open: %v", err)
	}

	deadline := time.Now().Add(15 * time.Second)
	var pingErr error
	for time.Now().Before(deadline) {
		ctx, cancel := context.WithTimeout(context.Background(), time.Second)
		pingErr = db.PingContext(ctx)
		cancel()
		if pingErr == nil {
			break
		}
		time.Sleep(100 * time.Millisecond)
	}
	if pingErr != nil {
		_ = db.Close()
		_ = cmd.Process.Kill()
		t.Fatalf("server ping failed: %v", pingErr)
	}

	cleanup := func() {
		_ = db.Close()
		_ = cmd.Process.Kill()
		_ = cmd.Wait()
	}
	return db, cleanup, cmd.Process
}

func TestGoMssqlCompat(t *testing.T) {
	db, cleanup := startTestServer(t)
	defer cleanup()

	ctx := context.Background()

	// 1. Named parameters, NULLs, DECIMAL, UNIQUEIDENTIFIER, DATETIMEOFFSET
	var num int
	var sVal string
	var nullStr sql.NullString
	var tzIso string
	err := db.QueryRowContext(
		ctx,
		`SELECT @a AS Num, @b AS Txt, CAST(NULL AS NVARCHAR(20)) AS NullCol,
		 CONVERT(NVARCHAR(40), CAST('2026-06-15 12:00:00 +00:00' AS DATETIMEOFFSET) AT TIME ZONE 'Turkey Standard Time', 127) AS TzIso`,
		sql.Named("a", 77),
		sql.Named("b", "Merhaba"),
	).Scan(&num, &sVal, &nullStr, &tzIso)
	if err != nil {
		t.Fatalf("named params QueryRowContext: %v", err)
	}
	if num != 77 || sVal != "Merhaba" || nullStr.Valid {
		t.Fatalf("unexpected values: num=%d s=%q nullValid=%v", num, sVal, nullStr.Valid)
	}

	// 2. Prepared statement & Transaction commit/rollback
	if _, err := db.ExecContext(ctx, "CREATE TABLE dbo.GoOrders (Id INT PRIMARY KEY, Note NVARCHAR(50) COLLATE Turkish_CI_AS, Amount DECIMAL(18,2));"); err != nil {
		t.Fatalf("create table: %v", err)
	}

	stmt, err := db.PrepareContext(ctx, "INSERT INTO dbo.GoOrders (Id, Note, Amount) VALUES (@p1, @p2, @p3)")
	if err != nil {
		t.Fatalf("PrepareContext: %v", err)
	}
	if _, err := stmt.ExecContext(ctx, sql.Named("p1", 1), sql.Named("p2", "istanbul"), sql.Named("p3", "123.45")); err != nil {
		t.Fatalf("stmt.ExecContext: %v", err)
	}
	_ = stmt.Close()

	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		t.Fatalf("BeginTx: %v", err)
	}
	if _, err := tx.ExecContext(ctx, "INSERT INTO dbo.GoOrders (Id, Note, Amount) VALUES (2, N'RolledBack', 99.00)"); err != nil {
		t.Fatalf("tx exec: %v", err)
	}
	if err := tx.Rollback(); err != nil {
		t.Fatalf("tx rollback: %v", err)
	}

	var cnt int
	var amt string
	if err := db.QueryRowContext(ctx, "SELECT COUNT(*), MAX(CAST(Amount AS NVARCHAR(30))) FROM dbo.GoOrders WHERE Note = N'İSTANBUL'").Scan(&cnt, &amt); err != nil {
		t.Fatalf("select count: %v", err)
	}
	if cnt != 1 || amt != "123.45" {
		t.Fatalf("unexpected count/amt: cnt=%d amt=%q", cnt, amt)
	}

	// 3. Temporal table + OBJECTPROPERTY
	_, err = db.ExecContext(ctx, `
		CREATE TABLE dbo.GoTemp (
			Id INT PRIMARY KEY,
			Val NVARCHAR(30) NOT NULL,
			SysStart DATETIME2 GENERATED ALWAYS AS ROW START NOT NULL,
			SysEnd DATETIME2 GENERATED ALWAYS AS ROW END NOT NULL,
			PERIOD FOR SYSTEM_TIME (SysStart, SysEnd)
		) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.GoTempHistory));
		INSERT INTO dbo.GoTemp (Id, Val) VALUES (1, N'v1');
		UPDATE dbo.GoTemp SET Val = N'v2' WHERE Id = 1;
	`)
	if err != nil {
		t.Fatalf("temporal setup: %v", err)
	}

	var histCnt, isTbl int
	if err := db.QueryRowContext(ctx, "SELECT (SELECT COUNT(*) FROM dbo.GoTemp FOR SYSTEM_TIME ALL), OBJECTPROPERTY(OBJECT_ID(N'dbo.GoTemp'), 'IsUserTable')").Scan(&histCnt, &isTbl); err != nil {
		t.Fatalf("temporal query: %v", err)
	}
	if histCnt < 2 || isTbl != 1 {
		t.Fatalf("unexpected temporal/prop: hist=%d isTbl=%d", histCnt, isTbl)
	}
}
