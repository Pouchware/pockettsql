CREATE PROCEDURE sys.sp_helpstats @objname nvarchar(776), @results nvarchar(5) = 'STATS' AS
BEGIN
    SET NOCOUNT ON;
    DECLARE @db sysname = DB_NAME(), @id int = OBJECT_ID(@objname);
    IF PARSENAME(@objname, 3) <> @db
    BEGIN
        RAISERROR(15250, -1, -1);
        RETURN 1;
    END;
    IF @id IS NULL
    BEGIN
        RAISERROR(15009, -1, -1, @objname, @db);
        RETURN 1;
    END;
    IF UPPER(@results) NOT IN ('STATS', 'ALL')
    BEGIN
        RAISERROR('Invalid option: %s', 1, 1, @results);
        RETURN 1;
    END;
    DECLARE @found TABLE (name sysname NOT NULL, keys nvarchar(2078) NOT NULL);
    INSERT @found
    SELECT s.name, ISNULL(CAST((SELECT STRING_AGG(CAST(c.name AS nvarchar(max)), N', ') WITHIN GROUP (ORDER BY k.stats_column_id)
                                FROM sys.stats_columns k JOIN sys.columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
                                WHERE k.object_id = s.object_id AND k.stats_id = s.stats_id) AS nvarchar(2078)), N'')
    FROM sys.stats s
    WHERE s.object_id = @id AND s.name IS NOT NULL
      AND (UPPER(@results) = 'ALL' OR s.auto_created = 1 OR s.user_created = 1);
    IF EXISTS (SELECT 1 FROM @found)
        SELECT name AS statistics_name, keys AS statistics_keys FROM @found ORDER BY name;
    ELSE IF UPPER(@results) = 'ALL'
        RAISERROR(15575, -1, -1);
    ELSE
        RAISERROR(15574, -1, -1);
    RETURN 0;
END
