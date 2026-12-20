CREATE TABLE Entries (
    EntryId INT PRIMARY KEY, AccountId INT NOT NULL, Amount DECIMAL(19,4) NOT NULL
);
BEGIN TRAN;
INSERT Entries VALUES (10,7,125.1250),(11,8,-125.1250);
BEGIN TRAN;
SAVE TRAN sp_1;
INSERT Entries VALUES (12,7,-999.0000),(13,8,999.0000);
COMMIT;
ROLLBACK TRAN sp_1;
SELECT @@TRANCOUNT AS Depth, XACT_STATE() AS TxState, COUNT(*) AS Retained FROM Entries;
INSERT Entries VALUES (14,7,-25.1250),(15,8,25.1250);
COMMIT;
WITH Running AS (
    SELECT EntryId, AccountId, Amount,
           SUM(Amount) OVER (PARTITION BY AccountId ORDER BY EntryId
               ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS Balance
    FROM Entries
)
SELECT AccountId, EntryId, Amount, Balance FROM Running ORDER BY AccountId, EntryId;
SELECT @@TRANCOUNT AS Depth, XACT_STATE() AS TxState, COUNT(*) AS Posted,
       SUM(Amount) AS Net FROM Entries;
