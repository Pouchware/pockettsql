CREATE PROCEDURE sys.sp_recompile @objname nvarchar(776) AS
BEGIN
    SET NOCOUNT ON;
    IF OBJECT_ID(@objname) IS NULL
    BEGIN
        RAISERROR(15165, -1, -1, @objname);
        RETURN 1;
    END;
    RAISERROR(15070, -1, -1, @objname);
    RETURN 0;
END
