CREATE TABLE NumericProjection (
    id INT PRIMARY KEY,
    amount DECIMAL(24,2),
    counter BIGINT
);
INSERT NumericProjection VALUES
    (1,CAST('-9007199254740993.75' AS DECIMAL(24,2)),CAST('-9223372036854775808' AS BIGINT)),
    (2,0.25,8),
    (3,NULL,NULL);

SELECT a.id, ROUND(a.amount,0,1) AS truncated_amount,
       ROUND(a.amount,0) AS rounded_amount, ABS(a.amount) AS magnitude,
       FLOOR(a.amount) AS low_bound, CEILING(a.amount) AS high_bound,
       SIGN(a.amount) AS direction, SIGN(b.counter) AS counter_sign
FROM NumericProjection a JOIN NumericProjection b ON a.id=b.id
ORDER BY a.id;

BEGIN TRY
    SELECT ABS(counter) AS magnitude FROM NumericProjection WHERE id=1;
END TRY
BEGIN CATCH
    SELECT ERROR_NUMBER() AS abs_error, ERROR_STATE() AS abs_state;
END CATCH;
DROP TABLE NumericProjection;
