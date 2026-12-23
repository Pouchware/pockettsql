CREATE PROCEDURE sys.sp_helpconstraint @objname nvarchar(776), @nomsg varchar(5) = 'msg' AS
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
    DECLARE @found TABLE (kind nvarchar(256) NOT NULL, name sysname NOT NULL, on_delete varchar(11) NOT NULL,
        on_update varchar(11) NOT NULL, state varchar(8) NOT NULL, replicated varchar(19) NOT NULL,
        keys nvarchar(2126) NULL, owner sysname NOT NULL, part int NOT NULL);
    INSERT @found
    SELECT CASE WHEN c.parent_column_id = 0 THEN N'CHECK Table Level ' ELSE N'CHECK on column ' + COL_NAME(@id, c.parent_column_id) END,
           c.name, '(n/a)', '(n/a)', CASE WHEN c.is_disabled = 1 THEN 'Disabled' ELSE 'Enabled' END,
           CASE WHEN c.is_not_for_replication = 1 THEN 'Not_For_Replication' ELSE 'Is_For_Replication' END,
           CAST(c.definition AS nvarchar(2126)), c.name, 0
    FROM sys.check_constraints c WHERE c.parent_object_id = @id;
    INSERT @found
    SELECT N'DEFAULT on column ' + COL_NAME(@id, c.parent_column_id), c.name, '(n/a)', '(n/a)', '(n/a)', '(n/a)',
           CAST(c.definition AS nvarchar(2126)), c.name, 0
    FROM sys.default_constraints c WHERE c.parent_object_id = @id;
    INSERT @found
    SELECT CASE WHEN i.is_primary_key = 1 THEN N'PRIMARY KEY' ELSE N'UNIQUE' END
               + CASE WHEN i.type = 1 THEN N' (clustered)' ELSE N' (non-clustered)' END,
           i.name, '(n/a)', '(n/a)', '(n/a)', '(n/a)',
           CAST((SELECT STRING_AGG(CAST(c.name + CASE WHEN k.is_descending_key = 1 THEN N'(-)' ELSE N'' END AS nvarchar(max)), N', ')
                        WITHIN GROUP (ORDER BY k.key_ordinal)
                 FROM sys.index_columns k JOIN sys.columns c ON c.object_id = k.object_id AND c.column_id = k.column_id
                 WHERE k.object_id = i.object_id AND k.index_id = i.index_id AND k.key_ordinal > 0) AS nvarchar(2126)), i.name, 0
    FROM sys.indexes i WHERE i.object_id = @id AND (i.is_primary_key = 1 OR i.is_unique_constraint = 1);
    INSERT @found
    SELECT N'FOREIGN KEY', f.name,
           CASE f.delete_referential_action WHEN 1 THEN 'Cascade' WHEN 2 THEN 'Set Null' WHEN 3 THEN 'Set Default' ELSE 'No Action' END,
           CASE f.update_referential_action WHEN 1 THEN 'Cascade' WHEN 2 THEN 'Set Null' WHEN 3 THEN 'Set Default' ELSE 'No Action' END,
           CASE WHEN f.is_disabled = 1 THEN 'Disabled' ELSE 'Enabled' END,
           CASE WHEN f.is_not_for_replication = 1 THEN 'Not_For_Replication' ELSE 'Is_For_Replication' END,
           CAST((SELECT STRING_AGG(CAST(COL_NAME(k.parent_object_id, k.parent_column_id) AS nvarchar(max)), N', ')
                        WITHIN GROUP (ORDER BY k.constraint_column_id)
                 FROM sys.foreign_key_columns k WHERE k.constraint_object_id = f.object_id) AS nvarchar(2126)), f.name, 0
    FROM sys.foreign_keys f WHERE f.parent_object_id = @id;
    INSERT @found
    SELECT N' ', N' ', ' ', ' ', ' ', ' ',
           CAST(N'REFERENCES ' + @db + N'.' + OBJECT_SCHEMA_NAME(f.referenced_object_id) + N'.' + OBJECT_NAME(f.referenced_object_id) + N' ('
               + (SELECT STRING_AGG(CAST(COL_NAME(k.referenced_object_id, k.referenced_column_id) AS nvarchar(max)), N', ')
                         WITHIN GROUP (ORDER BY k.constraint_column_id)
                  FROM sys.foreign_key_columns k WHERE k.constraint_object_id = f.object_id) + N')' AS nvarchar(2126)), f.name, 1
    FROM sys.foreign_keys f WHERE f.parent_object_id = @id;
    IF @nomsg <> 'nomsg'
    BEGIN
        SELECT @objname AS [Object Name];
        PRINT ' ';
    END;
    IF EXISTS (SELECT 1 FROM @found)
        SELECT kind AS constraint_type, name AS constraint_name, on_delete AS delete_action, on_update AS update_action,
               state AS status_enabled, replicated AS status_for_replication, keys AS constraint_keys
        FROM @found ORDER BY owner, part;
    ELSE
        RAISERROR(15469, -1, -1, @objname);
    PRINT ' ';
    IF EXISTS (SELECT 1 FROM sys.foreign_keys WHERE referenced_object_id = @id)
        SELECT CAST(@db + N'.' + OBJECT_SCHEMA_NAME(parent_object_id) + N'.' + OBJECT_NAME(parent_object_id) + N': ' + name AS nvarchar(516))
               AS [Table is referenced by foreign key]
        FROM sys.foreign_keys WHERE referenced_object_id = @id ORDER BY 1;
    ELSE
        RAISERROR(15470, -1, -1, @objname);
    RETURN 0;
END
