//! The objects that SQL Server itself has in every database, and the rows of
//! `master.dbo.spt_values`, as read-only virtual tables. The lists were read
//! from SQL Server 2022.
use std::borrow::Cow;
use std::cmp::Ordering;
use std::ffi::{CStr, c_int};
use std::sync::LazyLock;

use rusqlite::types::{Null, ValueRef};
use rusqlite::vtab::{
    Context, Filters, IndexConstraintOp, IndexInfo, Module, VTab, VTabConfig, VTabConnection, VTabCursor,
};
use rusqlite::{Connection, Error, Result, ffi};

use super::{reg_det, value_ref_to_string};

struct SystemObject {
    id: i64,
    parent: i64,
    col_start: u32,
    col_len: u16,
    schema_id: u8,
    /// `sys.objects` shows it, and not `sys.system_objects`.
    in_database: bool,
    kind: &'static str,
    name: &'static str,
}

struct SystemObjects {
    /// system_type_id, user_type_id, max_length, precision, scale, collation,
    /// nullable, ANSI padded, identity, computed.
    types: Box<[[&'static str; 10]]>,
    /// In the order of the ids.
    objects: Box<[SystemObject]>,
    /// Flattened `(type_idx, column_name)` for all system objects.
    columns: Box<[(u16, &'static str)]>,
    /// Indices into `objects` sorted by `(schema_id, ascii_lowercase(name))`.
    names: Box<[u16]>,
}

fn number(text: &str) -> i64 {
    text.parse().unwrap_or_default()
}

fn cmp_ascii_ci(a: &str, b: &str) -> Ordering {
    for (ba, bb) in a.bytes().zip(b.bytes()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn split_fixed<const N: usize>(line: &'static str, delim: char) -> Option<[&'static str; N]> {
    let mut out = [""; N];
    let mut parts = line.splitn(N, delim);
    for slot in &mut out {
        *slot = parts.next()?;
    }
    Some(out)
}

static SYSTEM: LazyLock<SystemObjects> = LazyLock::new(|| {
    let mut lines = include_str!("../schema/system_objects.txt").lines();
    let count = lines.next().map_or(0, number) as usize;
    let mut types = Vec::with_capacity(count);
    for line in lines.by_ref().take(count) {
        if let Some(arr) = split_fixed::<10>(line, '|') {
            types.push(arr);
        }
    }
    let mut objects = Vec::with_capacity(2_650);
    let mut columns: Vec<(u16, &'static str)> = Vec::with_capacity(10_200);
    for line in lines {
        let mut fields = line.split('\t');
        let Some(head_str) = fields.next() else { continue };
        let Some([id, schema, kind, parent, place, name]) = split_fixed::<6>(head_str, '|') else {
            continue;
        };
        let col_start = columns.len() as u32;
        for field in fields {
            if let Some((ty, col_name)) = field.split_once(':') {
                columns.push((number(ty) as u16, col_name));
            }
        }
        let col_len = (columns.len() as u32 - col_start) as u16;
        let raw_id = number(id);
        let in_database = place == "d";
        let final_id = if in_database { raw_id.abs() } else { raw_id };
        objects.push(SystemObject {
            id: final_id,
            parent: number(parent),
            col_start,
            col_len,
            schema_id: number(schema) as u8,
            in_database,
            kind,
            name,
        });
    }
    objects.sort_by_key(|o| o.id);
    let mut names: Vec<u16> = (0..objects.len() as u16).collect();
    names.sort_by(|&a, &b| {
        let oa = &objects[a as usize];
        let ob = &objects[b as usize];
        oa.schema_id
            .cmp(&ob.schema_id)
            .then_with(|| cmp_ascii_ci(oa.name, ob.name))
    });
    SystemObjects {
        types: types.into_boxed_slice(),
        objects: objects.into_boxed_slice(),
        columns: columns.into_boxed_slice(),
        names: names.into_boxed_slice(),
    }
});

/// Number of synthetic `"P"` rows generated lazily in `master.dbo.spt_values`.
const SPT_P_COUNT: usize = 2048;

/// type, number, low, high, status and name.
type SptValue = (&'static str, i64, Option<i64>, Option<i64>, Option<i64>, Option<&'static str>);

static SPT_STATIC: LazyLock<Box<[SptValue]>> = LazyLock::new(|| {
    let optional = |text: &str| (text != "?").then(|| number(text));
    include_str!("../schema/spt_values.txt")
        .lines()
        .filter_map(|line| {
            let mut fields = line.rsplitn(6, '|');
            let (status, high, low) = (fields.next()?, fields.next()?, fields.next()?);
            let (kind, value, name) = (fields.next()?, fields.next()?, fields.next()?);
            Some((
                kind,
                number(value),
                optional(low),
                optional(high),
                optional(status),
                (name != "?NULL").then_some(name),
            ))
        })
        .collect::<Vec<_>>()
        .into_boxed_slice()
});

/// id, authority, id of the authority, unit, meters in a unit, and text.
static REFERENCE_SYSTEMS: LazyLock<Box<[[&'static str; 6]]>> = LazyLock::new(|| {
    include_str!("../schema/spatial_reference_systems.txt")
        .lines()
        .filter_map(|line| split_fixed::<6>(line, '|'))
        .collect::<Vec<_>>()
        .into_boxed_slice()
});

const DBO: u8 = 1;
const INFORMATION_SCHEMA: u8 = 3;
const SYS: u8 = 4;

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

/// The object with this name. Without a schema and in `dbo`, only some system
/// objects are found.
fn find(schema: Option<&str>, name: &str) -> Option<&'static SystemObject> {
    let schema_id = match schema {
        Some(s) if s.eq_ignore_ascii_case("sys") => SYS,
        Some(s) if s.eq_ignore_ascii_case("information_schema") => INFORMATION_SCHEMA,
        Some(s)
            if s.eq_ignore_ascii_case("dbo")
                && (starts_with_ignore_ascii_case(name, "sp_")
                    || starts_with_ignore_ascii_case(name, "sys")) =>
        {
            DBO
        }
        None if ["sp_", "sys", "xp_", "fn_"]
            .iter()
            .any(|start| starts_with_ignore_ascii_case(name, start)) =>
        {
            DBO
        }
        _ => return None,
    };
    let in_dbo = schema_id == DBO;
    let target_schema = if in_dbo { SYS } else { schema_id };
    let sys = &*SYSTEM;
    let pos = sys
        .names
        .binary_search_by(|&idx| {
            let obj = &sys.objects[idx as usize];
            obj.schema_id
                .cmp(&target_schema)
                .then_with(|| cmp_ascii_ci(obj.name, name))
        })
        .ok()?;
    let object = &sys.objects[sys.names[pos] as usize];
    // Only the views of old versions, not `sys.system_objects`.
    let hidden = object.in_database
        || object.name.starts_with("system_")
        || object.name == "syscscontainers";
    (!in_dbo || !hidden).then_some(object)
}

fn by_id(id: i64) -> Option<&'static SystemObject> {
    SYSTEM
        .objects
        .binary_search_by_key(&id, |object| object.id)
        .ok()
        .map(|at| &SYSTEM.objects[at])
}

pub(super) fn register(conn: &Connection) -> Result<()> {
    const MODULE: Module<Listing> = Module::eponymous_only_module();
    conn.create_module(c"tsql_system_objects", &MODULE, Some(Kind::Objects))?;
    conn.create_module(c"tsql_system_columns", &MODULE, Some(Kind::Columns))?;
    conn.create_module(c"tsql_spt_values", &MODULE, Some(Kind::SptValues))?;
    conn.create_module(c"tsql_spatial_reference_systems", &MODULE, Some(Kind::ReferenceSystems))?;
    // (schema, name, type or NULL)
    reg_det(conn, "tsql_system_object_id", 3, |ctx| {
        let text = |i| match ctx.get_raw(i) {
            ValueRef::Null => None,
            value => Some(value_ref_to_string(value)),
        };
        let Some(name) = text(1) else { return Ok(None) };
        Ok(find(text(0).as_deref(), &name)
            .filter(|object| text(2).is_none_or(|kind| object.kind.eq_ignore_ascii_case(kind.trim_end())))
            .map(|object| object.id))
    })?;
    reg_det(conn, "tsql_system_object_name", 1, |ctx| {
        let ValueRef::Integer(id) = ctx.get_raw(0) else { return Ok(None) };
        Ok(by_id(id).map(|object| object.name))
    })?;
    reg_det(conn, "tsql_system_object_schema", 1, |ctx| {
        let ValueRef::Integer(id) = ctx.get_raw(0) else { return Ok(None) };
        Ok(by_id(id).map(|object| match object.schema_id {
            DBO => "dbo",
            INFORMATION_SCHEMA => "INFORMATION_SCHEMA",
            _ => "sys",
        }))
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Objects,
    Columns,
    SptValues,
    ReferenceSystems,
}

#[repr(C)]
struct Listing {
    /// SQLite requires it to be first.
    base: ffi::sqlite3_vtab,
    kind: Kind,
}
// SAFETY: the base holds no state of its own, and SQLite serialises its use.
unsafe impl Send for Listing {}

// SAFETY: `base` is the first field of a `repr(C)` struct.
unsafe impl VTab for Listing {
    type Aux = Kind;
    type Cursor<'a> = ListingCursor;

    fn connect(
        db: &mut VTabConnection, aux: Option<&Kind>, module: &str, _database: &str, _table: &str, _args: &[&str],
    ) -> Result<(Cow<'static, CStr>, Self)> {
        db.config(VTabConfig::Innocuous)?;
        let kind = *aux.ok_or_else(|| Error::ModuleError(format!("{module} has no kind")))?;
        let shape = match kind {
            Kind::Objects => c"CREATE TABLE x(object_id INTEGER, schema_id INTEGER, type TEXT, name TEXT, parent_object_id INTEGER,
                in_database INTEGER)",
            Kind::Columns => c"CREATE TABLE x(object_id INTEGER, column_id INTEGER, name TEXT, in_database INTEGER,
                system_type_id INTEGER, user_type_id INTEGER, max_length INTEGER, precision INTEGER, scale INTEGER,
                collation_name TEXT, is_nullable INTEGER, is_ansi_padded INTEGER, is_identity INTEGER, is_computed INTEGER)",
            Kind::SptValues => c"CREATE TABLE x(type TEXT, number INTEGER, low INTEGER, high INTEGER, status INTEGER, name TEXT)",
            Kind::ReferenceSystems => c"CREATE TABLE x(spatial_reference_id INTEGER, authority_name TEXT,
                authorized_spatial_reference_id INTEGER, unit_of_measure TEXT, unit_conversion_factor REAL, well_known_text TEXT)",
        };
        Ok((Cow::Borrowed(shape), Self { base: ffi::sqlite3_vtab::default(), kind }))
    }

    /// Only the lookup of one object by its id is faster than a scan.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let by_id = matches!(self.kind, Kind::Objects | Kind::Columns);
        let found = info.constraints().position(|constraint| by_id && constraint.is_usable() && constraint.column() == 0
            && constraint.operator() == IndexConstraintOp::SQLITE_INDEX_CONSTRAINT_EQ);
        if let Some(at) = found {
            info.constraint_usage(at).set_argv_index(1);
            info.set_idx_num(1);
        }
        let rows = match (found, self.kind) {
            (Some(_), Kind::Columns) => 8,
            (Some(_), _) => 1,
            (None, Kind::Columns) => 12_000,
            (None, Kind::ReferenceSystems) => 400,
            (None, _) => 2_600,
        };
        info.set_estimated_cost(rows as f64);
        info.set_estimated_rows(rows);
        Ok(true)
    }

    fn open(&self) -> Result<ListingCursor> {
        Ok(ListingCursor { base: ffi::sqlite3_vtab_cursor::default(), kind: self.kind, at: 0, end: 0, column: 0, row: 0 })
    }
}

#[repr(C)]
struct ListingCursor {
    /// SQLite requires it to be first.
    base: ffi::sqlite3_vtab_cursor,
    kind: Kind,
    at: usize,
    end: usize,
    /// The place in the columns of the object.
    column: usize,
    row: i64,
}

impl ListingCursor {
    fn skip_objects_without_columns(&mut self) {
        while self.kind == Kind::Columns
            && self.at < self.end
            && self.column >= SYSTEM.objects[self.at].col_len as usize
        {
            self.at += 1;
            self.column = 0;
        }
    }
}

// SAFETY: `base` is the first field of a `repr(C)` struct.
unsafe impl VTabCursor for ListingCursor {
    fn filter(&mut self, idx_num: c_int, _idx_str: Option<&CStr>, args: &Filters<'_>) -> Result<()> {
        (self.at, self.column, self.row) = (0, 0, 1);
        self.end = match self.kind {
            Kind::SptValues => SPT_STATIC.len() + SPT_P_COUNT,
            Kind::ReferenceSystems => REFERENCE_SYSTEMS.len(),
            Kind::Objects | Kind::Columns => SYSTEM.objects.len(),
        };
        if idx_num == 1 {
            // SQLite checks the condition again, so any other type can scan.
            match args.iter().next() {
                Some(ValueRef::Integer(id)) => match SYSTEM.objects.binary_search_by_key(&id, |object| object.id) {
                    Ok(at) => (self.at, self.end) = (at, at + 1),
                    Err(_) => self.end = 0,
                },
                Some(ValueRef::Null) => self.end = 0,
                _ => {}
            }
        }
        self.skip_objects_without_columns();
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        self.row += 1;
        if self.kind == Kind::Columns {
            self.column += 1;
            self.skip_objects_without_columns();
        } else {
            self.at += 1;
        }
        Ok(())
    }

    fn eof(&self) -> bool {
        self.at >= self.end
    }

    fn column(&self, ctx: &mut Context, column: c_int) -> Result<()> {
        if self.kind == Kind::ReferenceSystems {
            let text = REFERENCE_SYSTEMS[self.at][column as usize];
            return match column {
                0 | 2 => ctx.set_result(number(text)),
                4 => ctx.set_result(text.parse::<f64>().unwrap_or(1.0)),
                _ => ctx.set_result(text),
            };
        }
        if self.kind == Kind::SptValues {
            let static_len = SPT_STATIC.len();
            if self.at < static_len {
                let (kind, number, low, high, status, name) = &SPT_STATIC[self.at];
                return match column {
                    0 => ctx.set_result(kind),
                    1 => ctx.set_result(number),
                    2 => ctx.set_result(low),
                    3 => ctx.set_result(high),
                    4 => ctx.set_result(status),
                    _ => ctx.set_result(name),
                };
            }
            let n = (self.at - static_len) as i64;
            return match column {
                0 => ctx.set_result("P"),
                1 => ctx.set_result(n),
                2 => ctx.set_result(n / 8 + 1),
                3 => ctx.set_result(1i64 << (n % 8)),
                4 => ctx.set_result(0i64),
                _ => ctx.set_result(Null),
            };
        }
        let sys = &*SYSTEM;
        let object = &sys.objects[self.at];
        if self.kind == Kind::Objects {
            return match column {
                0 => ctx.set_result(object.id),
                1 => ctx.set_result(i64::from(object.schema_id)),
                2 => ctx.set_result(object.kind),
                3 => ctx.set_result(object.name),
                4 => ctx.set_result(object.parent),
                _ => ctx.set_result(object.in_database),
            };
        }
        let (ty, name) = sys.columns[object.col_start as usize + self.column];
        match column {
            0 => ctx.set_result(object.id),
            1 => ctx.set_result(self.column as i64 + 1),
            2 => ctx.set_result(name),
            3 => ctx.set_result(object.in_database),
            9 => match sys.types[ty as usize][5] {
                "-" => ctx.set_result(Null),
                collation => ctx.set_result(collation),
            },
            _ => ctx.set_result(number(sys.types[ty as usize][column as usize - 4])),
        }
    }

    fn rowid(&self) -> Result<i64> {
        Ok(self.row)
    }
}
