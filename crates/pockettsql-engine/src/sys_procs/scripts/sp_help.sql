CREATE PROCEDURE sys.sp_help @objname nvarchar(776) = NULL AS
BEGIN
    SET NOCOUNT ON;
    DECLARE @db sysname = DB_NAME(), @id int = OBJECT_ID(@objname), @type char(2), @no varchar(35) = 'no', @yes varchar(35) = 'yes';
    IF PARSENAME(@objname, 3) <> @db
    BEGIN
        RAISERROR(15250, -1, -1);
        RETURN 1;
    END;
    IF @id IS NULL
    BEGIN
        IF TYPE_ID(@objname) IS NULL
        BEGIN
            RAISERROR(15009, -1, -1, @objname, @db);
            RETURN 1;
        END;
        SELECT t.name AS Type_name, CASE WHEN t.is_table_type = 1 THEN N'table type' ELSE TYPE_NAME(t.system_type_id) END AS Storage_type,
               t.max_length AS Length, CAST(TYPEPROPERTY(@objname, 'Precision') AS int) AS Prec, CAST(TYPEPROPERTY(@objname, 'Scale') AS int) AS Scale,
               CASE WHEN t.is_nullable = 1 THEN @yes ELSE @no END AS Nullable,
               CAST(NULLIF(N'none', N'') AS nvarchar(128)) AS Default_name, CAST(NULLIF(N'none', N'') AS nvarchar(128)) AS Rule_name,
               t.collation_name AS Collation
        FROM sys.types t WHERE t.user_type_id = TYPE_ID(@objname);
        RETURN 0;
    END;
    SELECT @type = type FROM sys.objects WHERE object_id = @id;
    SELECT name AS Name, USER_NAME(OBJECTPROPERTY(object_id, 'OwnerId')) AS Owner,
           CAST(CASE type WHEN 'U' THEN N'user table' WHEN 'V' THEN N'view' WHEN 'P' THEN N'stored procedure'
                WHEN 'FN' THEN N'scalar function' WHEN 'IF' THEN N'inline function' WHEN 'TF' THEN N'table function'
                WHEN 'TR' THEN N'trigger' WHEN 'PK' THEN N'primary key cns' WHEN 'UQ' THEN N'unique key cns'
                WHEN 'C' THEN N'check cns' WHEN 'F' THEN N'foreign key cns' WHEN 'D' THEN N'default (maybe cns)'
                WHEN 'SO' THEN N'sequence object' WHEN 'SN' THEN N'synonym' WHEN 'S' THEN N'system table' END AS nvarchar(31)) AS Type,
           create_date AS Created_datetime
    FROM sys.objects WHERE object_id = @id;
    PRINT ' ';
    IF EXISTS (SELECT 1 FROM sys.columns WHERE object_id = @id)
    BEGIN
        PRINT ' ';
        SELECT CAST(NULLIF(c.name, N'') AS nvarchar(128)) AS Column_name, TYPE_NAME(c.user_type_id) AS Type,
               CASE WHEN c.is_computed = 1 THEN @yes ELSE @no END AS Computed,
               CAST(NULLIF(c.max_length, 0) AS int) AS Length,
               CAST(CASE WHEN b.name IN ('real', 'float') THEN CAST(c.precision AS char(5))
                         WHEN b.name IN ('tinyint', 'smallint', 'int', 'bigint', 'money', 'smallmoney', 'date', 'time', 'datetime2',
                                         'datetimeoffset', 'decimal', 'numeric') THEN CAST(c.precision AS char(5))
                         ELSE '     ' END AS varchar(5)) AS Prec,
               CAST(CASE WHEN b.name IN ('real', 'float') THEN NULL
                         WHEN b.name IN ('tinyint', 'smallint', 'int', 'bigint', 'money', 'smallmoney', 'date', 'time', 'datetime2',
                                         'datetimeoffset', 'decimal', 'numeric') THEN CAST(c.scale AS char(5))
                         ELSE '     ' END AS varchar(5)) AS Scale,
               CASE WHEN c.is_nullable = 1 THEN @yes ELSE @no END AS Nullable,
               CASE WHEN b.name NOT IN ('char', 'varchar', 'binary', 'varbinary', 'sql_variant') THEN CAST('(n/a)' AS varchar(35))
                    WHEN c.is_ansi_padded = 1 OR b.name = 'sql_variant' THEN @no ELSE @yes END AS TrimTrailingBlanks,
               CASE WHEN TYPE_NAME(c.user_type_id) IN ('hierarchyid', 'geography', 'geometry') THEN @yes
                    WHEN b.name NOT IN ('char', 'varchar', 'binary', 'varbinary') THEN CAST('(n/a)' AS varchar(35))
                    WHEN c.is_nullable = 1 THEN @yes ELSE @no END AS FixedLenNullInSource,
               c.collation_name AS Collation
        FROM sys.columns c LEFT JOIN sys.types b ON b.user_type_id = CASE WHEN c.system_type_id = 240 THEN c.user_type_id ELSE c.system_type_id END
        WHERE c.object_id = @id ORDER BY c.column_id;
        IF @type <> 'IF'
        BEGIN
            PRINT ' ';
            DECLARE @identity sysname, @seed decimal(38, 0), @step decimal(38, 0), @replicated int, @guid sysname;
            SELECT @identity = name, @seed = CAST(seed_value AS decimal(38, 0)), @step = CAST(increment_value AS decimal(38, 0)),
                   @replicated = is_not_for_replication
            FROM sys.identity_columns WHERE object_id = @id;
            SELECT ISNULL(@identity, N'No identity column defined.') AS [Identity], @seed AS Seed, @step AS Increment,
                   @replicated AS [Not For Replication];
            PRINT ' ';
            SELECT @guid = name FROM sys.columns WHERE object_id = @id AND is_rowguidcol = 1;
            SELECT ISNULL(@guid, N'No rowguidcol column defined.') AS [RowGuidCol];
        END;
    END;
    IF EXISTS (SELECT 1 FROM sys.parameters WHERE object_id = @id)
    BEGIN
        PRINT ' ';
        SELECT name AS Parameter_name, TYPE_NAME(user_type_id) AS Type, max_length AS Length,
               CASE WHEN precision > 0 THEN CAST(precision AS int)
                    WHEN TYPE_NAME(system_type_id) IN ('nchar', 'nvarchar') AND max_length > 0 THEN max_length / 2
                    ELSE CAST(max_length AS int) END AS Prec,
               CASE WHEN precision > 0 AND TYPE_NAME(system_type_id) NOT IN ('real', 'float') THEN CAST(scale AS int) END AS Scale,
               parameter_id AS Param_order,
               CASE WHEN TYPE_NAME(system_type_id) IN ('char', 'varchar', 'nchar', 'nvarchar', 'text', 'ntext')
                    THEN CAST(SERVERPROPERTY('Collation') AS sysname) END AS Collation
        FROM sys.parameters WHERE object_id = @id ORDER BY parameter_id;
    END;
    IF @type IN ('U', 'S')
    BEGIN
        PRINT ' ';
        SELECT ISNULL((SELECT MAX(d.name) FROM sys.indexes i JOIN sys.data_spaces d ON d.data_space_id = i.data_space_id
                       WHERE i.object_id = @id AND i.index_id < 2), N'PRIMARY') AS Data_located_on_filegroup;
        PRINT ' ';
        EXEC sys.sp_helpindex @objname;
        PRINT ' ';
        EXEC sys.sp_helpconstraint @objname, 'nomsg';
        IF EXISTS (SELECT 1 FROM sys.sql_expression_dependencies WHERE referenced_id = @id AND is_schema_bound_reference = 1
                   AND OBJECTPROPERTY(referencing_id, 'IsView') = 1)
            SELECT DISTINCT o.name AS [Table is referenced by views] FROM sys.sql_expression_dependencies d
            JOIN sys.objects o ON o.object_id = d.referencing_id
            WHERE d.referenced_id = @id AND d.is_schema_bound_reference = 1 AND o.type = 'V';
        ELSE
            RAISERROR(15647, -1, -1, @objname);
    END
    ELSE IF @type = 'V'
    BEGIN
        PRINT ' ';
        RAISERROR(15469, -1, -1, @objname);
        PRINT ' ';
        RAISERROR(15470, -1, -1, @objname);
        EXEC sys.sp_helpindex @objname;
    END;
    RETURN 0;
END
