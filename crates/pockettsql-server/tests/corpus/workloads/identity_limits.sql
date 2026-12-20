CREATE TABLE TicketSequence (
    TicketId INT IDENTITY(20,-3) NOT NULL,
    BatchId INT NOT NULL
);
INSERT TOP (1) INTO TicketSequence(BatchId) VALUES (10),(10),(10);
SELECT CAST(SCOPE_IDENTITY() AS INT) AS FirstTicket,
       CAST(IDENT_CURRENT('dbo.TicketSequence') AS INT) AS FirstCounter;
INSERT TOP (0) INTO TicketSequence(BatchId) VALUES (20),(20);
SELECT CAST(SCOPE_IDENTITY() AS INT) AS AfterEmpty,
       CAST(IDENT_CURRENT('dbo.TicketSequence') AS INT) AS EmptyCounter;
BEGIN TRANSACTION;
INSERT INTO TicketSequence(BatchId) VALUES (30),(30);
ROLLBACK TRANSACTION;
DELETE FROM TicketSequence;
INSERT TOP (50) PERCENT INTO TicketSequence(BatchId) VALUES (40),(40),(40);
SELECT TicketId, BatchId, CAST(IDENT_CURRENT('dbo.TicketSequence') AS INT) AS CounterAfterGap
FROM TicketSequence ORDER BY TicketId DESC;
