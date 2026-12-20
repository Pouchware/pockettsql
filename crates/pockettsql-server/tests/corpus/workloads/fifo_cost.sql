-- Stock never goes negative. Match a dispatch to every earlier lot whose
-- cumulative quantity interval overlaps the dispatch interval.
WITH Flow AS (
    SELECT sku, movement, qty, unit_cost,
        SUM(CASE WHEN qty>0 THEN qty ELSE 0 END) OVER
            (PARTITION BY sku ORDER BY movement ROWS UNBOUNDED PRECEDING) AS inbound,
        SUM(CASE WHEN qty<0 THEN -qty ELSE 0 END) OVER
            (PARTITION BY sku ORDER BY movement ROWS UNBOUNDED PRECEDING) AS outbound
    FROM dbo.WarehouseFlow
), Slices AS (
    SELECT d.sku, d.movement AS dispatch_id, r.movement AS lot_id, r.unit_cost,
        (CASE WHEN r.inbound<d.outbound THEN r.inbound ELSE d.outbound END)
        - (CASE WHEN r.inbound-r.qty>d.outbound+d.qty
            THEN r.inbound-r.qty ELSE d.outbound+d.qty END) AS units
    FROM Flow d JOIN Flow r ON d.sku=r.sku AND r.movement<d.movement
        AND r.inbound>d.outbound+d.qty AND r.inbound-r.qty<d.outbound
    WHERE d.qty<0 AND r.qty>0
), Costed AS (
    SELECT sku, dispatch_id, lot_id, units,
           CAST(units*unit_cost AS DECIMAL(24,4)) AS extended_cost
    FROM Slices
)
SELECT sku,dispatch_id,lot_id,units,extended_cost,
       SUM(extended_cost) OVER (PARTITION BY sku ORDER BY dispatch_id,lot_id
           ROWS UNBOUNDED PRECEDING) AS cumulative_cost
FROM Costed ORDER BY sku,dispatch_id,lot_id;
