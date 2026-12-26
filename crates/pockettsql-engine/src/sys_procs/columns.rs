//! `sp_columns` and `sp_columns_100`. ODBC and JDBC drivers read the columns
//! of a table from them, by position and in the types of ODBC.
use pockettsql_types::collation::Name;
use super::{col, s_opt, sql_like_match};
use crate::rpc::RpcParam;
use crate::session::{Session, find_param};
use pockettsql_types::{ExecOutput, ResultSet, SqlError, SqlType, SqlValue};

/// A column of the catalog.
pub(super) struct Source {
    pub(super) type_id: i64,
    pub(super) type_name: String,
    pub(super) max_length: i64,
    pub(super) precision: i64,
    pub(super) scale: i64,
    pub(super) nullable: bool,
}

/// How ODBC sees the type of a column.
pub(super) struct Shape {
    pub(super) data_type: i16,
    pub(super) type_name: String,
    pub(super) precision: i64,
    pub(super) length: i64,
    pub(super) scale: Option<i64>,
    pub(super) radix: Option<i16>,
    pub(super) sql_data_type: i16,
    pub(super) datetime_sub: Option<i16>,
    /// The length is also the length in bytes.
    pub(super) octets: bool,
    /// The type number of the TDS protocol.
    pub(super) ss_data_type: u8,
}

impl Source {
    /// `modern` is `sp_columns_100`. The older procedure describes the types
    /// of SQL Server 2005 and later by an older type.
    pub(super) fn shape(&self, modern: bool, odbc3: bool) -> Shape {
        let Self { max_length, precision, scale, nullable, .. } = *self;
        let either = |null: u8, not_null: u8| if nullable { null } else { not_null };
        let plain = |data_type: i16, precision: i64, length: i64, ss: u8| Shape {
            data_type, type_name: self.type_name.clone(), precision, length, scale: None, radix: None,
            sql_data_type: data_type, datetime_sub: None, octets: false, ss_data_type: ss,
        };
        let number = |data_type: i16, length: i64, ss: u8| Shape { scale: Some(scale), radix: Some(10), ..plain(data_type, precision, length, ss) };
        let float = |data_type: i16, digits: (i64, i64), length: i64, ss: u8| if odbc3 {
            Shape { radix: Some(2), ..plain(data_type, digits.0, length, ss) }
        } else {
            Shape { radix: Some(10), ..plain(data_type, digits.1, length, ss) }
        };
        // Length zero is MAX.
        let bytes = |data_type: i16, large: (i16, &str, i64), unit: i64, ss: u8| {
            let shape = if max_length >= 0 {
                plain(data_type, max_length / unit, max_length, ss)
            } else if modern {
                plain(data_type, 0, 0, ss)
            } else {
                Shape { type_name: large.1.into(), ..plain(large.0, large.2 / unit, large.2, ss) }
            };
            Shape { octets: true, ..shape }
        };
        let datetime = |ss: u8| Shape {
            scale: Some(scale), sql_data_type: 9, datetime_sub: Some(3), ..plain(if odbc3 { 93 } else { 11 }, precision, 16, ss)
        };
        let newer = |shape: Shape| if modern { shape } else { plain(-9, precision, precision * 2, 0) };
        let own = |data_type: i16, length: i64| Shape { scale: Some(scale), datetime_sub: Some(0), ..plain(data_type, precision, length, 0) };
        const TEXT: (i16, &str, i64) = (-1, "text", 2_147_483_647);
        const NTEXT: (i16, &str, i64) = (-10, "ntext", 2_147_483_646);
        const IMAGE: (i16, &str, i64) = (-4, "image", 2_147_483_647);
        let large = |(data_type, _, length): (i16, &str, i64), unit: i64, ss: u8| Shape { octets: true, ..plain(data_type, length / unit, length, ss) };
        match self.type_id {
            56 => number(4, 4, either(38, 56)),
            127 => number(-5, 8, either(108, 63)),
            52 => number(5, 2, either(38, 52)),
            48 => number(-6, 1, either(38, 48)),
            104 => plain(-7, 1, 1, 50),
            106 => number(3, precision + 2, either(106, 55)),
            108 => number(2, precision + 2, either(108, 63)),
            60 => number(3, precision + 2, either(110, 60)),
            122 => number(3, precision + 2, either(110, 122)),
            62 => float(6, (53, 15), 8, either(109, 62)),
            59 => float(7, (24, 7), 4, either(109, 59)),
            61 => datetime(either(111, 61)),
            58 => datetime(either(111, 58)),
            40 => newer(Shape {
                scale: Some(0), sql_data_type: 9, datetime_sub: Some(1), ..plain(if odbc3 { 91 } else { 9 }, precision, 6, 0)
            }),
            41 => newer(own(-154, 12)),
            42 => newer(datetime(0)),
            43 => newer(own(-155, 20)),
            175 => bytes(1, TEXT, 1, either(39, 47)),
            167 => bytes(12, TEXT, 1, 39),
            239 => bytes(-8, NTEXT, 2, either(39, 47)),
            231 => bytes(-9, NTEXT, 2, 39),
            173 => bytes(-2, IMAGE, 1, either(37, 45)),
            165 => bytes(-3, IMAGE, 1, 37),
            189 => bytes(-2, IMAGE, 1, either(37, 45)),
            36 => plain(-11, 36, 16, 37),
            241 if modern => Shape { octets: true, ..plain(-152, 0, 0, 0) },
            241 => large(NTEXT, 2, 0),
            35 => large(TEXT, 1, 35),
            99 => large(NTEXT, 2, 35),
            34 => large(IMAGE, 1, 34),
            240 if !modern => large((-4, "image", if max_length < 0 { 2_147_483_647 } else { max_length }), 1, 23),
            98 => Shape { radix: Some(10), octets: true, ..plain(-150, 0, 8000, 39) },
            _ => bytes(-9, NTEXT, 2, 39),
        }
    }
}

impl Session {
    pub(crate) fn run_sp_columns(
        &mut self, params: &[RpcParam], modern: bool, outputs: &mut Vec<ExecOutput>,
    ) -> Result<(), SqlError> {
        let text = |name, at| s_opt(find_param(params, name, at));
        if find_param(params, "table_name", 0).is_none() {
            let procedure = if modern { "sp_columns_100" } else { "sp_columns" };
            return Err(SqlError::new(201, 16, 4, format!(
                "Procedure or function '{procedure}' expects parameter '@table_name', which was not supplied.")));
        }
        let database = self.current_db();
        if text("table_qualifier", 2).is_some_and(|q| !q.same_name(&database)) {
            return Err(SqlError::new(15250, 16, 1,
                "The database name component of the object qualifier must be the name of the current database."));
        }
        let patterns = !modern || text("fUsePattern", 6).is_none_or(|v| v != "0" && !v.eq_ignore_ascii_case("false"));
        let accepts = |pattern: &Option<String>, name: &str| pattern.as_ref().is_none_or(|p| if patterns {
            sql_like_match(p, name)
        } else {
            p.same_name(name)
        });
        let (table, owner, column) = (text("table_name", 0), text("table_owner", 1), text("column_name", 3));
        let odbc3 = text("ODBCVer", if modern { 5 } else { 4 }).is_some_and(|v| v == "3");

        let failed = |e| self.map_sqlite_err(e);
        let mut stmt = self.conn.prepare(
            "SELECT s.name, t.name, c.name, c.system_type_id, COALESCE(d.name, tp.name, 'nvarchar'), c.max_length,
                    c.precision, c.scale, c.is_nullable,
                    CASE WHEN tsql_can_see_def(c.object_id) = 1 THEN c.default_definition ELSE NULL END,
                    ROW_NUMBER() OVER (PARTITION BY c.object_id ORDER BY c.column_id), c.is_computed, c.is_identity
             FROM __sys_columns c
             JOIN (SELECT object_id, name, schema_id FROM __sys_tables WHERE is_user_table = 1
                   UNION ALL SELECT object_id, name, schema_id FROM __sys_modules WHERE object_type = 'V') t ON t.object_id = c.object_id
             JOIN __sys_schemas s ON s.schema_id = t.schema_id
             LEFT JOIN __sys_types tp ON (tp.system_type_id = c.system_type_id OR c.system_type_id = 240)
                  AND tp.user_type_id = CASE WHEN c.user_type_id < 257 THEN c.user_type_id ELSE c.system_type_id END
             LEFT JOIN __sys_alias_types d ON d.user_type_id = c.user_type_id
             WHERE tsql_can_see_object(t.object_id) = 1
             ORDER BY s.name, t.name, c.column_id").map_err(failed)?;
        let mut found = stmt.query([]).map_err(failed)?;
        let mut sources = Vec::new();
        while let Some(r) = found.next().map_err(failed)? {
            let string = |at: usize| r.get::<_, String>(at).map_err(failed);
            let int = |at: usize| r.get::<_, i64>(at).map_err(failed);
            let names = (string(0)?, string(1)?, string(2)?);
            if !accepts(&owner, &names.0) || !accepts(&table, &names.1) || !accepts(&column, &names.2) {
                continue;
            }
            let source = Source {
                type_id: int(3)?, type_name: string(4)?, max_length: int(5)?, precision: int(6)?, scale: int(7)?, nullable: int(8)? != 0,
            };
            sources.push((names, source, r.get::<_, Option<String>>(9).map_err(failed)?, int(10)?, int(11)? != 0, int(12)? != 0));
        }
        if database.same_name("tempdb")
            && let Some(temporary) = table.as_ref().and_then(|name| self.cold().temp_tables.get(&name.name_key()))
        {
            let name = pockettsql_catalog::schema::temp_internal_name(&temporary.table_name, temporary.object_id);
            for (at, c) in temporary.columns.iter().enumerate().filter(|(_, c)| accepts(&column, &c.name)) {
                let (precision, scale) = c.sql_type.catalog_precision_scale();
                let source = Source {
                    type_id: c.sql_type.system_type_id().into(), type_name: c.sql_type.sql_server_name().to_lowercase(),
                    max_length: c.sql_type.max_length_bytes().into(), precision: precision.into(), scale: scale.into(), nullable: c.nullable,
                };
                sources.push((("dbo".into(), name.clone(), c.name.clone()), source, None, at as i64 + 1, c.is_computed, c.is_identity));
            }
        }
        let mut rows = Vec::new();
        for (names, source, default, ordinal, computed, identity) in sources {
            let shape = source.shape(modern, odbc3);
            let to_int = |v: i64| i32::try_from(v).map(SqlValue::Int).map_err(|_| SqlError::internal("Invalid column length."));
            let small = |v: Option<i16>| v.map_or(SqlValue::Null, SqlValue::SmallInt);
            let scale = shape.scale.map(i16::try_from).transpose().map_err(|_| SqlError::internal("Invalid column scale."))?;
            let mut row = vec![
                SqlValue::String(database.clone()),
                SqlValue::String(names.0),
                SqlValue::String(names.1),
                SqlValue::String(names.2),
                SqlValue::SmallInt(shape.data_type),
                SqlValue::String(if identity { format!("{} identity", shape.type_name) } else { shape.type_name }),
                to_int(shape.precision)?,
                to_int(shape.length)?,
                small(scale),
                small(shape.radix),
                SqlValue::SmallInt(source.nullable.into()),
                SqlValue::Null,
                default.map_or(SqlValue::Null, SqlValue::String),
                SqlValue::SmallInt(shape.sql_data_type),
                small(shape.datetime_sub),
                if shape.octets { to_int(shape.length)? } else { SqlValue::Null },
                to_int(ordinal)?,
                SqlValue::String(if source.nullable { "YES" } else { "NO" }.into()),
            ];
            if modern {
                row.extend([0, 0, computed.into(), identity.into()].map(SqlValue::SmallInt));
                row.extend(std::iter::repeat_n(SqlValue::Null, 6));
            }
            row.push(SqlValue::TinyInt(shape.ss_data_type));
            rows.push(row);
        }
        drop(found);

        let name = |n: &str| col(n, SqlType::NVarChar(Some(128)), true);
        let int = |n: &str| col(n, SqlType::Int, true);
        let small = |n: &str| col(n, SqlType::SmallInt, true);
        let mut columns = vec![
            name("TABLE_QUALIFIER"), name("TABLE_OWNER"), name("TABLE_NAME"), name("COLUMN_NAME"),
            col("DATA_TYPE", SqlType::SmallInt, !modern), name("TYPE_NAME"), int("PRECISION"), int("LENGTH"),
            small("SCALE"), small("RADIX"), small("NULLABLE"), col("REMARKS", SqlType::VarChar(Some(254)), true),
            col("COLUMN_DEF", SqlType::NVarChar(Some(4000)), true), col("SQL_DATA_TYPE", SqlType::SmallInt, !modern),
            small("SQL_DATETIME_SUB"), int("CHAR_OCTET_LENGTH"), int("ORDINAL_POSITION"),
            col("IS_NULLABLE", SqlType::VarChar(Some(254)), true),
        ];
        if modern {
            columns.extend(["SS_IS_SPARSE", "SS_IS_COLUMN_SET", "SS_IS_COMPUTED", "SS_IS_IDENTITY"].map(small));
            columns.extend([
                name("SS_UDT_CATALOG_NAME"), name("SS_UDT_SCHEMA_NAME"),
                col("SS_UDT_ASSEMBLY_TYPE_NAME", SqlType::NVarChar(Some(4000)), true),
                name("SS_XML_SCHEMACOLLECTION_CATALOG_NAME"), name("SS_XML_SCHEMACOLLECTION_SCHEMA_NAME"),
                name("SS_XML_SCHEMACOLLECTION_NAME"),
            ]);
        }
        columns.push(col("SS_DATA_TYPE", SqlType::TinyInt, true));
        let count = rows.len() as u64;
        outputs.push(ExecOutput::ResultSet(ResultSet { columns, rows }));
        if !self.nocount {
            outputs.push(ExecOutput::RowCount { count, is_select: true });
        }
        Ok(())
    }
}
