-- A shift gets one review per independent reason. A shift with no output
-- still needs review even when it has no recorded stop.
WITH Stopped AS (
    SELECT DISTINCT p.ShiftId
    FROM ShiftPlan p JOIN Stops s ON s.MachineId=p.MachineId
        AND s.StartAt < p.EndAt AND (s.EndAt IS NULL OR s.EndAt > p.StartAt)
)
SELECT ShiftId INTO #ReviewReasons FROM ShiftPlan WHERE TotalUnits=0
UNION ALL
SELECT ShiftId FROM ShiftPlan WHERE GoodUnits<TotalUnits
UNION ALL
SELECT ShiftId FROM ShiftPlan WHERE TotalUnits>0
INTERSECT
SELECT ShiftId FROM Stopped;

SELECT ShiftId, COUNT(*) AS ReviewCount,
    SUM(COUNT(*)) OVER (ORDER BY ShiftId ROWS UNBOUNDED PRECEDING) AS RunningReviews
FROM #ReviewReasons
GROUP BY ShiftId ORDER BY ShiftId;

SELECT ShiftId AS Unflagged FROM ShiftPlan
EXCEPT SELECT ShiftId FROM #ReviewReasons
ORDER BY Unflagged;

DROP TABLE #ReviewReasons;
