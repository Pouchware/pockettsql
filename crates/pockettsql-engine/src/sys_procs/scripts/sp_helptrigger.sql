CREATE PROCEDURE sys.sp_helptrigger @tabname nvarchar(776), @triggertype char(6) = NULL AS
BEGIN
    DECLARE @db sysname = DB_NAME(), @id int = OBJECT_ID(@tabname);
    IF PARSENAME(@tabname, 3) <> @db
    BEGIN
        RAISERROR(15250, -1, -1);
        RETURN 1;
    END;
    IF @id IS NULL
    BEGIN
        RAISERROR(15009, -1, -1, @tabname, @db);
        RETURN 1;
    END;
    IF @triggertype IS NOT NULL AND LOWER(@triggertype) NOT IN ('insert', 'update', 'delete')
    BEGIN
        RAISERROR(15305, -1, -1);
        RETURN 1;
    END;
    SELECT name AS trigger_name, USER_NAME(OBJECTPROPERTY(object_id, 'OwnerId')) AS trigger_owner,
           OBJECTPROPERTY(object_id, 'ExecIsUpdateTrigger') AS isupdate,
           OBJECTPROPERTY(object_id, 'ExecIsDeleteTrigger') AS isdelete,
           OBJECTPROPERTY(object_id, 'ExecIsInsertTrigger') AS isinsert,
           OBJECTPROPERTY(object_id, 'ExecIsAfterTrigger') AS isafter,
           OBJECTPROPERTY(object_id, 'ExecIsInsteadOfTrigger') AS isinsteadof,
           SCHEMA_NAME(schema_id) AS trigger_schema
    FROM sys.objects
    WHERE parent_object_id = @id AND type = 'TR'
      AND (@triggertype IS NULL OR OBJECTPROPERTY(object_id, 'ExecIs' + @triggertype + 'Trigger') = 1);
    RETURN 0;
END
