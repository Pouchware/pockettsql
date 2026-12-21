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

CREATE TABLE PrecisionLedger(id INT PRIMARY KEY, balance DECIMAL(38,0), threshold DECIMAL(38,20));
INSERT PrecisionLedger VALUES
    (1,99999999999999999999999999999999999999,0.00000000000000000001),
    (2,-99999999999999999999999999999999999999,-0.00000000000000000001),
    (3,1,1.00000000000000000000);
DELETE FROM PrecisionLedger WHERE balance = threshold;
SELECT id AS survivor, balance, threshold FROM PrecisionLedger ORDER BY id;

CREATE TABLE Pulse(id INT PRIMARY KEY, stamp DATETIMEOFFSET(7));
INSERT Pulse VALUES
    (1,'1969-12-31T23:59:59.9999999+00:00'),
    (2,'1970-01-01T00:59:59.9999999+01:00'),
    (3,'1969-12-31T23:59:59.9999998+00:00'),
    (4,'1969-12-31T23:30:00.0000000-00:30');
SELECT a.id AS pulse_id,b.id AS match_id,a.stamp,b.stamp
FROM Pulse a JOIN Pulse b ON a.stamp=b.stamp ORDER BY a.id,b.id;
SELECT id AS time_order,stamp FROM Pulse ORDER BY stamp,id;
