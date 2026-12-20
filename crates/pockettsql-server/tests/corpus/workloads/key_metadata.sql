CREATE TABLE KeyParent (
    id INT NOT NULL,
    code INT NOT NULL,
    region INT NOT NULL,
    note INT NULL,
    CONSTRAINT PK_KeyParent PRIMARY KEY (id)
);
CREATE UNIQUE INDEX IX_KeyParent ON KeyParent(region, code) INCLUDE(note);
CREATE TABLE KeyChild (
    id INT NOT NULL PRIMARY KEY,
    code INT NULL,
    region INT NULL
);
ALTER TABLE KeyChild ADD CONSTRAINT FK_KeyChild FOREIGN KEY(region, code)
    REFERENCES KeyParent(region, code) ON DELETE CASCADE;
INSERT INTO KeyParent VALUES (1, 20, 30, NULL);
INSERT INTO KeyChild VALUES (11, 20, 30), (12, NULL, 30);
SELECT f.name AS ForeignKeyName, i.name AS TargetKeyName, k.constraint_column_id AS OrdinalInKey,
       k.parent_column_id AS ChildColumn, k.referenced_column_id AS ParentColumn
FROM sys.foreign_keys f
JOIN sys.indexes i ON i.object_id = f.referenced_object_id AND i.index_id = f.key_index_id
JOIN sys.foreign_key_columns k ON k.constraint_object_id = f.object_id
WHERE f.name = N'FK_KeyChild'
ORDER BY k.constraint_column_id;
DELETE FROM KeyParent WHERE id = 1;
SELECT id AS SurvivingChild, code, region FROM KeyChild ORDER BY id;
