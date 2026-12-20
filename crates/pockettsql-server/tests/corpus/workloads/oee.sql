WITH Clipped AS (
    SELECT s.ShiftId, e.EventId,
           CASE WHEN e.StartAt < s.StartAt THEN s.StartAt ELSE e.StartAt END AS A,
           CASE WHEN e.EndAt IS NULL OR e.EndAt > s.EndAt THEN s.EndAt ELSE e.EndAt END AS B
    FROM ShiftPlan s JOIN Stops e ON s.MachineId = e.MachineId
        AND e.StartAt < s.EndAt AND (e.EndAt IS NULL OR e.EndAt > s.StartAt)
), Covered AS (
    SELECT ShiftId, A, B,
        MAX(B) OVER (PARTITION BY ShiftId ORDER BY A, EventId
                     ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING) AS PrevEnd
    FROM Clipped
), Downtime AS (
    SELECT ShiftId, SUM(CASE
        WHEN PrevEnd >= B THEN 0
        WHEN PrevEnd > A THEN DATEDIFF(SECOND, PrevEnd, B)
        ELSE DATEDIFF(SECOND, A, B) END) AS StopSeconds
    FROM Covered GROUP BY ShiftId
), Metrics AS (
    SELECT s.ShiftId, s.CycleSeconds, s.TotalUnits, s.GoodUnits,
           DATEDIFF(SECOND, s.StartAt, s.EndAt) AS Planned,
           COALESCE(d.StopSeconds, 0) AS Stopped
    FROM ShiftPlan s LEFT JOIN Downtime d ON s.ShiftId = d.ShiftId
)
SELECT ShiftId, Planned, Stopped, Planned - Stopped AS RunSeconds,
    CAST(CAST(Planned - Stopped AS DECIMAL(18,6)) / NULLIF(Planned,0) AS DECIMAL(12,6)) AS Availability,
    CAST(CAST(CycleSeconds * TotalUnits AS DECIMAL(18,6)) / NULLIF(Planned - Stopped,0) AS DECIMAL(12,6)) AS Performance,
    CAST(CAST(GoodUnits AS DECIMAL(18,6)) / NULLIF(TotalUnits,0) AS DECIMAL(12,6)) AS Quality,
    CAST(CAST(CycleSeconds * GoodUnits AS DECIMAL(18,6)) / NULLIF(Planned,0) AS DECIMAL(12,6)) AS OEE
FROM Metrics ORDER BY ShiftId;
