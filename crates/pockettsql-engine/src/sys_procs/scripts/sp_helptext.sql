CREATE PROCEDURE sys.sp_helptext @objname nvarchar(776), @columnname sysname = NULL AS
BEGIN
    SET NOCOUNT ON;
    DECLARE @db sysname = DB_NAME(), @id int = OBJECT_ID(@objname), @text nvarchar(max), @computed bit;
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
    IF @columnname IS NOT NULL
    BEGIN
        SELECT @computed = is_computed FROM sys.columns WHERE object_id = @id AND name = @columnname;
        IF @computed IS NULL
        BEGIN
            RAISERROR(15645, -1, -1, @columnname);
            RETURN 1;
        END;
        IF @computed = 0
        BEGIN
            RAISERROR(15646, -1, -1, @columnname);
            RETURN 1;
        END;
        SELECT @text = definition FROM sys.computed_columns WHERE object_id = @id AND name = @columnname;
    END
    ELSE
    BEGIN
        SELECT @text = definition FROM sys.sql_modules WHERE object_id = @id;
        IF @text IS NULL SELECT @text = definition FROM sys.default_constraints WHERE object_id = @id;
        IF @text IS NULL SELECT @text = definition FROM sys.check_constraints WHERE object_id = @id;
    END;
    IF @text IS NULL
    BEGIN
        RAISERROR(15197, -1, -1, @objname);
        RETURN 1;
    END;
    DECLARE @lines TABLE (id int IDENTITY PRIMARY KEY, line nvarchar(255) NULL);
    DECLARE @from int = 1, @to int, @end int = DATALENGTH(@text) / 2;
    WHILE @from <= @end
    BEGIN
        SET @to = CHARINDEX(NCHAR(13) + NCHAR(10), @text, @from) + 1;
        IF @to = 1 SET @to = @end;
        IF @to - @from >= 255 SET @to = @from + 254;
        INSERT @lines (line) VALUES (SUBSTRING(@text, @from, @to - @from + 1));
        SET @from = @to + 1;
    END;
    SELECT line AS [Text] FROM @lines ORDER BY id;
    RETURN 0;
END
