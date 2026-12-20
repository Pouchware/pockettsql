CREATE TABLE CandidateJobs (JobId INT NOT NULL PRIMARY KEY);
INSERT CandidateJobs VALUES (1),(2),(3),(4),(5),(6);
CREATE TABLE AdmittedJobs (BatchId INT NOT NULL, Marker INT DEFAULT 42);
SET ROWCOUNT 2;
WITH SourceJobs AS (SELECT JobId FROM CandidateJobs)
SELECT COUNT(*) AS SourceCount, SUM(JobId) AS SourceSum FROM SourceJobs;
INSERT TOP (50) PERCENT INTO AdmittedJobs(BatchId) SELECT 10 FROM CandidateJobs;
INSERT INTO AdmittedJobs(BatchId) VALUES (20),(20),(20);
INSERT TOP (1) INTO AdmittedJobs(BatchId) VALUES (30),(30),(30);
SET ROWCOUNT 0;
SELECT BatchId, COUNT(*) AS Admitted, SUM(Marker) AS MarkerSum
FROM AdmittedJobs GROUP BY BatchId ORDER BY BatchId;
