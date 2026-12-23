CREATE PROCEDURE sys.sp_helpindex @objname nvarchar(776) AS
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
    IF NOT EXISTS (SELECT 1 FROM sys.indexes WHERE object_id = @id AND type IN (1, 2, 5, 6, 7))
    BEGIN
        RAISERROR(15472, -1, -1, @objname);
        RETURN 0;
    END;
    SELECT ISNULL(i.name, N'') AS index_name,
           CAST(NULLIF(LOWER(REPLACE(i.type_desc, ' COLUMNSTORE', ', COLUMNSTORE'))
               + CASE WHEN i.ignore_dup_key = 1 THEN ', ignore duplicate keys' ELSE '' END
               + CASE WHEN i.is_unique = 1 THEN ', unique' ELSE '' END
               + CASE WHEN i.is_primary_key = 1 THEN ', primary key' ELSE '' END
               + CASE WHEN i.is_unique_constraint = 1 THEN ', unique key' ELSE '' END
               + ' located on ' + ISNULL(d.name, 'PRIMARY'), '') AS varchar(210)) AS index_description,
           CAST((SELECT STRING_AGG(CAST(c.name + CASE WHEN k.is_descending_key = 1 THEN N'(-)' ELSE N'' END AS nvarchar(max)), N', ')
                        WITHIN GROUP (ORDER BY k.key_ordinal)
                 FROM sys.index_columns k JOIN sys.columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
                 WHERE k.object_id = i.object_id AND k.index_id = i.index_id AND k.key_ordinal > 0) AS nvarchar(2126)) AS index_keys
    FROM sys.indexes i LEFT JOIN sys.data_spaces d ON d.data_space_id = i.data_space_id
    WHERE i.object_id = @id AND i.type IN (1, 2, 5, 6, 7)
    ORDER BY i.name;
    RETURN 0;
END
