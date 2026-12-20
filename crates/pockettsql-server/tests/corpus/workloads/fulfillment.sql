-- Split incoming XML receipts across JSON order lines in order of priority.
-- Each order has at most one line per SKU. Receipts can repeat the same SKU.
DECLARE @shipment XML=N'<lines><item sku="10" qty="9"/><item sku="10" qty="2"/><item sku="20" qty="3"/></lines>';
DECLARE @orders NVARCHAR(MAX)=N'[{"id":11,"lines":[{"sku":10,"qty":9},{"sku":20,"qty":3}]},{"id":12,"lines":[{"sku":10,"qty":4},{"sku":30,"qty":1}]}]';
WITH Orders AS (
    SELECT o.id AS OrderId, d.sku, d.qty
    FROM OPENJSON(@orders) WITH(id INT, lines NVARCHAR(MAX) AS JSON) o
    CROSS APPLY OPENJSON(o.lines) WITH(sku INT,qty INT) d
),
Shipments AS (
    SELECT n.x.value('(@sku)[1]','INT') AS sku, n.x.value('(@qty)[1]','INT') AS shipped
    FROM @shipment.nodes('/lines/item') AS n(x)
),
Fulfilled AS (
    SELECT sku,SUM(shipped) AS total FROM Shipments GROUP BY sku
),
Queue AS (
    SELECT o.OrderId, o.sku, o.qty, COALESCE(f.total,0) AS supply,
           SUM(o.qty) OVER (PARTITION BY o.sku ORDER BY o.OrderId ROWS UNBOUNDED PRECEDING) AS demand
    FROM Orders o LEFT JOIN Fulfilled f ON f.sku=o.sku
),
Allocation AS (
    SELECT OrderId, sku, qty, CASE WHEN supply>=demand THEN qty
        WHEN supply<=demand-qty THEN 0 ELSE supply-demand+qty END AS received
    FROM Queue
)
SELECT OrderId,sku,qty,received,qty-received AS remaining
FROM Allocation ORDER BY OrderId,sku;
