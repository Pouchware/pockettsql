MERGE EventStock AS t
USING (VALUES (1,11),(3,33),(4,44)) AS s(k,v) ON t.k=s.k
WHEN MATCHED THEN UPDATE SET v=s.v
WHEN NOT MATCHED THEN INSERT(k,v) VALUES(s.k,s.v)
WHEN NOT MATCHED BY SOURCE THEN DELETE;
SELECT @@ROWCOUNT AS TotalChanges;
SELECT op,total,old_n,new_n,old_sum,new_sum FROM EventAudit ORDER BY op;
SELECT k,v FROM EventStock ORDER BY k;
