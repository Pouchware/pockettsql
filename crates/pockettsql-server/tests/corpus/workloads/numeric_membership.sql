CREATE TABLE KeyMeasurements(id INT PRIMARY KEY, exact_value DECIMAL(24,4), sample FLOAT, reading REAL);
INSERT KeyMeasurements VALUES
    (1,9007199254740993,9007199254740992,16777216),
    (2,9007199254740995,9007199254740996,16777218),
    (3,NULL,NULL,NULL);

SELECT id,exact_value,sample,reading,
    CASE WHEN exact_value=sample THEN 1 WHEN exact_value<>sample THEN 0 ELSE NULL END AS equal_float,
    CASE WHEN 16777217=reading THEN 1 WHEN 16777217<>reading THEN 0 ELSE NULL END AS equal_real
FROM KeyMeasurements ORDER BY id;

SELECT id AS in_set FROM KeyMeasurements
WHERE sample IN (SELECT exact_value FROM KeyMeasurements) ORDER BY id;
SELECT id AS any_set FROM KeyMeasurements
WHERE sample = ANY (SELECT exact_value FROM KeyMeasurements) ORDER BY id;
SELECT id AS anti_set FROM KeyMeasurements
WHERE sample NOT IN (SELECT exact_value FROM KeyMeasurements) ORDER BY id;
SELECT id AS empty_all FROM KeyMeasurements
WHERE sample > ALL (SELECT exact_value FROM KeyMeasurements WHERE id<0) ORDER BY id;
SELECT a.id AS left_id,b.id AS right_id
FROM KeyMeasurements a JOIN KeyMeasurements b ON a.sample=b.exact_value
ORDER BY a.id,b.id;
