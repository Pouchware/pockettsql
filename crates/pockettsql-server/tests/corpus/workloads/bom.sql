CREATE TABLE Components(ParentId INT, PartId INT, Units INT NOT NULL, PRIMARY KEY(ParentId,PartId));
CREATE TABLE StockMoves(PartId INT, MoveId INT, Delta INT NOT NULL, PRIMARY KEY(PartId,MoveId));
CREATE TABLE Prices(PartId INT PRIMARY KEY, UnitCost DECIMAL(19,4) NULL);
INSERT Components VALUES (1,2,2),(1,3,3),(2,4,5),(3,4,2),(3,5,1),(3,6,1),(2,7,1),(7,8,9);
INSERT StockMoves VALUES (4,1,50),(4,2,-9),(4,3,1000),(5,1,12),(8,1,10),(8,2,-2);
INSERT Prices VALUES (4,1.1250),(5,2.0000),(6,NULL),(8,0.0125);

-- Build three assemblies. Part 4 is needed by both branches. Exclude
-- movements after the cutoff and preserve unknown costs on shortages.
WITH Tree AS (
    SELECT PartId, Units * 3 AS RequiredQty FROM Components WHERE ParentId=1
    UNION ALL
    SELECT c.PartId, t.RequiredQty * c.Units
    FROM Tree t JOIN Components c ON c.ParentId=t.PartId
),
Demand AS (
    SELECT t.PartId, SUM(t.RequiredQty) AS Needed
    FROM Tree t
    WHERE NOT EXISTS (SELECT 1 FROM Components c WHERE c.ParentId=t.PartId)
    GROUP BY t.PartId
),
Stock AS (
    SELECT PartId, SUM(Delta) AS Available FROM StockMoves WHERE MoveId<=2 GROUP BY PartId
),
Shortages AS (
    SELECT d.PartId, d.Needed, COALESCE(s.Available,0) AS OnHand,
           CASE WHEN d.Needed>COALESCE(s.Available,0) THEN d.Needed-COALESCE(s.Available,0) ELSE 0 END AS Missing
    FROM Demand d LEFT JOIN Stock s ON s.PartId=d.PartId
)
SELECT s.PartId, s.Needed, s.OnHand, s.Missing,
       CAST(s.Missing*p.UnitCost AS DECIMAL(19,4)) AS PurchaseCost
FROM Shortages s LEFT JOIN Prices p ON p.PartId=s.PartId
ORDER BY s.PartId;
