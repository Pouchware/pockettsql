CREATE TABLE Movement (Sku INT NOT NULL PRIMARY KEY, Qty INT NOT NULL);
INSERT Movement VALUES(1,10);
UPDATE Movement SET Qty=13
OUTPUT inserted.Qty-deleted.Qty AS Delta,
       CASE WHEN inserted.Qty>deleted.Qty THEN 'up' ELSE 'down' END AS Direction;
MERGE Movement AS t USING (VALUES(1,16,5)) AS s(k,n,w) ON t.Sku=s.k
WHEN MATCHED THEN UPDATE SET Qty=s.n
OUTPUT s.*, (inserted.Qty-deleted.Qty)*s.w AS Weighted,
       CASE WHEN $action='UPDATE' THEN UPPER($action) ELSE 'other' END AS Kind;
SELECT Sku,Qty FROM Movement ORDER BY Sku;
