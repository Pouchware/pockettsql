use super::Scenario;

pub fn scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "proc_variables_compound_and_select_assign",
            setup: "CREATE TABLE PNums (Id INT, V INT); INSERT INTO PNums VALUES (1, 10), (2, 25);",
            query: "DECLARE @x INT = 5, @last INT; SET @x += 3; SET @x *= 2; SELECT @last = V FROM PNums ORDER BY Id; SELECT @x AS XVal, @last AS LastVal;",
            expected_rows: vec![vec!["16", "25"]],
        },
        Scenario {
            name: "proc_while_break_continue_if_else",
            setup: "",
            query: "DECLARE @i INT = 0, @sum INT = 0; WHILE @i < 10 BEGIN SET @i += 1; IF @i % 2 = 0 CONTINUE; IF @i > 7 BREAK; SET @sum += @i; END; SELECT @sum AS SumOdd, @i AS StopAt;",
            expected_rows: vec![vec!["16", "9"]],
        },
        Scenario {
            name: "proc_temp_local_global_and_table_var",
            setup: "",
            query: "CREATE TABLE #Loc (Id INT); INSERT INTO #Loc VALUES (1), (2); DECLARE @tv TABLE (Id INT); INSERT INTO @tv VALUES (10); SELECT (SELECT COUNT(*) FROM #Loc) AS LocCnt, (SELECT COUNT(*) FROM @tv) AS TvCnt;",
            expected_rows: vec![vec!["2", "1"]],
        },
        Scenario {
            name: "proc_cursor_eof_fetch_status",
            setup: "CREATE TABLE CItems (V INT); INSERT INTO CItems VALUES (5), (15);",
            query: "DECLARE @v INT, @tot INT = 0; DECLARE cur CURSOR FOR SELECT V FROM CItems ORDER BY V; OPEN cur; FETCH NEXT FROM cur INTO @v; WHILE @@FETCH_STATUS = 0 BEGIN SET @tot += @v; FETCH NEXT FROM cur INTO @v; END; DECLARE @eof INT = @@FETCH_STATUS; CLOSE cur; DEALLOCATE cur; SELECT @tot AS Tot, @eof AS EofStatus;",
            expected_rows: vec![vec!["20", "-1"]],
        },
        Scenario {
            name: "proc_defaults_output_and_return_code",
            setup: "CREATE PROCEDURE dbo.CalcDouble @InVal INT = 7, @OutVal INT OUTPUT AS BEGIN SET @OutVal = @InVal * 2; RETURN 42; END;",
            query: "DECLARE @res INT, @rc INT; EXEC @rc = dbo.CalcDouble @OutVal = @res OUTPUT; SELECT @rc AS Rc, @res AS OutV;",
            expected_rows: vec![vec!["42", "14"]],
        },
        Scenario {
            name: "proc_try_catch_throw_and_rethrow",
            setup: "",
            query: "BEGIN TRY BEGIN TRY THROW 51000, N'boom', 3; END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS InnerErr, ERROR_STATE() AS InnerSt; THROW; END CATCH; END TRY BEGIN CATCH SELECT ERROR_NUMBER() AS OuterErr, ERROR_MESSAGE() AS OuterMsg; END CATCH;",
            expected_rows: vec![vec!["51000", "3"], vec!["51000", "boom"]],
        },
        Scenario {
            name: "proc_transactions_savepoint_and_trancount",
            setup: "CREATE TABLE TxT (Id INT PRIMARY KEY);",
            query: "BEGIN TRAN; INSERT INTO TxT VALUES (1); SAVE TRAN sp1; INSERT INTO TxT VALUES (2); ROLLBACK TRAN sp1; DECLARE @tc INT = @@TRANCOUNT; COMMIT; SELECT @tc AS TcMid, @@TRANCOUNT AS TcEnd, COUNT(*) AS Cnt FROM TxT;",
            expected_rows: vec![vec!["1", "0", "1"]],
        },
        Scenario {
            name: "proc_xact_abort_and_xact_state",
            setup: "CREATE TABLE XTbl (Id INT PRIMARY KEY);",
            query: "SET XACT_ABORT ON; DECLARE @s0 INT = XACT_STATE(); BEGIN TRAN; INSERT INTO XTbl VALUES (1); DECLARE @s1 INT = XACT_STATE(); COMMIT; SELECT @s0 AS BeforeTx, @s1 AS InTx, XACT_STATE() AS AfterTx;",
            expected_rows: vec![vec!["0", "1", "0"]],
        },
    ]
}
