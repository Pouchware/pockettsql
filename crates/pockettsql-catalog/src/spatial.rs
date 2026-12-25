//! The functions behind the methods of `geometry` and `geography`.

use pockettsql_types::spatial::methods::{self, Aggregate, Value as Argument};
use pockettsql_types::spatial::{Spatial, methods::constructor};
use pockettsql_types::SqlError;
use rusqlite::functions::{Aggregate as Accumulator, Context, FunctionFlags};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, Result};

fn raise(error: SqlError) -> rusqlite::Error {
    rusqlite::Error::UserFunctionError(error.storage_function_text().into())
}

/// The value of an argument. Files of older versions hold its text.
fn spatial(value: ValueRef<'_>, geography: bool) -> Result<Option<Spatial>> {
    match value {
        ValueRef::Blob(bytes) => Spatial::from_bytes(geography, bytes).map_err(raise),
        ValueRef::Text(text) => Spatial::parse(geography, &String::from_utf8_lossy(text)).map_err(raise),
        _ => Ok(None),
    }
}

fn stored(value: &Spatial) -> Value {
    Value::Blob(value.to_bytes())
}

fn type_name(geography: bool) -> &'static str {
    if geography { "geography" } else { "geometry" }
}

fn null_argument(geography: bool, method: &str, position: usize) -> rusqlite::Error {
    raise(SqlError::new(6569, 16, 1, format!(
        "'{}::{method}' failed because parameter {position} is not allowed to be null.", type_name(geography))))
}

#[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
fn number(value: ValueRef<'_>) -> Option<f64> {
    match value {
        ValueRef::Integer(n) => Some(n as f64),
        ValueRef::Real(n) => Some(n),
        ValueRef::Text(text) => std::str::from_utf8(text).ok()?.trim().parse().ok(),
        _ => None,
    }
}

fn call(ctx: &Context<'_>) -> Result<Value> {
    let (geography, name): (bool, String) = (ctx.get(0)?, ctx.get(1)?);
    let property = ctx.len() == 3 && methods::find(geography, &name, true).is_some();
    let Some(method) = methods::find(geography, &name, property) else { return Ok(Value::Null) };
    let Some(value) = spatial(ctx.get_raw(2), geography)? else { return Ok(Value::Null) };
    let mut arguments = Vec::with_capacity(method.arguments.len());
    for (i, ty) in method.arguments.iter().enumerate() {
        let raw = ctx.get_raw(i + 3);
        arguments.push(match raw {
            ValueRef::Null if *ty == pockettsql_types::SqlType::Null => return Ok(Value::Null),
            ValueRef::Null => return Err(null_argument(geography, &name, i + 1)),
            _ if *ty == pockettsql_types::SqlType::Null => match spatial(raw, geography)? {
                Some(other) => Argument::Spatial(Box::new(other)),
                None => return Ok(Value::Null),
            },
            ValueRef::Integer(n) => Argument::Int(n),
            ValueRef::Real(n) => Argument::Float(n),
            ValueRef::Text(text) => Argument::Text(String::from_utf8_lossy(text).into_owned()),
            ValueRef::Blob(bytes) => Argument::Bytes(bytes.to_vec()),
        });
    }
    Ok(match methods::call(&value, &name, &arguments).map_err(raise)? {
        Argument::Null => Value::Null,
        Argument::Int(n) => Value::Integer(n),
        Argument::Float(n) => Value::Real(n),
        Argument::Bit(b) => Value::Integer(b.into()),
        Argument::Text(text) => Value::Text(text),
        Argument::Bytes(bytes) => Value::Blob(bytes),
        Argument::Spatial(value) => stored(&value),
    })
}

/// The static methods: the type, the name and the arguments.
fn construct(ctx: &Context<'_>) -> Result<Value> {
    let (geography, name): (bool, String) = (ctx.get(0)?, ctx.get(1)?);
    let arguments: Vec<ValueRef<'_>> = (2..ctx.len()).map(|i| ctx.get_raw(i)).collect();
    // Only the text or the bytes may be NULL.
    for (i, argument) in arguments.iter().enumerate().skip(usize::from(name != "Point")) {
        if *argument == ValueRef::Null {
            return Err(null_argument(geography, &name, i + 1));
        }
    }
    #[allow(clippy::cast_possible_truncation)]
    let srid = arguments.last().and_then(|srid| number(*srid)).unwrap_or_default() as i32;
    let value = match (name.as_str(), arguments[0]) {
        (_, ValueRef::Null) => return Ok(Value::Null),
        ("Point", first) => {
            let (first, second) = (number(first).unwrap_or_default(), number(arguments[1]).unwrap_or_default());
            Spatial::from_coordinates(geography, first, second, srid)
        }
        (_, content) => {
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            match (constructor(&name), content) {
                (Some((kind, true)), ValueRef::Blob(bytes)) => Spatial::from_wkb(geography, kind, bytes, srid),
                (Some((kind, false)), ValueRef::Text(bytes)) => Spatial::from_text(geography, kind, &text(bytes), srid),
                (None, ValueRef::Text(bytes)) => Spatial::from_gml(geography, &text(bytes), srid),
                _ => return Ok(Value::Null),
            }
        }
    };
    value.map(|value| stored(&value)).map_err(raise)
}

struct Collect;

#[derive(Default)]
struct Group {
    geography: bool,
    kind: Option<Aggregate>,
    values: Vec<Spatial>,
}

impl Accumulator<Group, Value> for Collect {
    fn init(&self, _: &mut Context<'_>) -> Result<Group> {
        Ok(Group::default())
    }

    fn step(&self, ctx: &mut Context<'_>, group: &mut Group) -> Result<()> {
        if group.kind.is_none() {
            group.geography = ctx.get(0)?;
            group.kind = Aggregate::from_name(&ctx.get::<String>(1)?);
        }
        group.values.extend(spatial(ctx.get_raw(2), group.geography)?);
        Ok(())
    }

    fn finalize(&self, _: &mut Context<'_>, group: Option<Group>) -> Result<Value> {
        let value = group.and_then(|group| group.kind?.of(&group.values));
        Ok(value.map_or(Value::Null, |value| stored(&value)))
    }
}

pub fn register_spatial_udfs(conn: &Connection) -> Result<()> {
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    conn.create_scalar_function("tsql_spatial", -1, flags, |ctx| call(ctx))?;
    conn.create_scalar_function("tsql_spatial_new", -1, flags, |ctx| construct(ctx))?;
    conn.create_aggregate_function("tsql_spatial_aggregate", 3, flags, Collect)?;
    conn.create_scalar_function("tsql_spatial_set_srid", 4, flags, |ctx| {
        let geography = ctx.get(0)?;
        let Some(value) = spatial(ctx.get_raw(1), geography)? else {
            return Err(raise(SqlError::new(5302, 16, 1, format!(
                "Mutator 'STSrid' on '{}' cannot be called on a null value.", ctx.get::<String>(3)?))));
        };
        value.set_srid(ctx.get(2)?).map(|value| stored(&value)).map_err(raise)
    })?;
    // What JSON_OBJECT and JSON_ARRAY show.
    conn.create_scalar_function("tsql_spatial_element", 2, flags, |ctx| {
        let geography = ctx.get(0)?;
        let class = if geography { "SqlGeography" } else { "SqlGeometry" };
        Ok(spatial(ctx.get_raw(1), geography)?.map(|value| format!(
            "<{class} xmlns:xsd=\"http://www.w3.org/2001/XMLSchema\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\"><STSrid>{}</STSrid></{class}>",
            value.srid)))
    })?;
    for (i, name) in ["tsql_geom_minx", "tsql_geom_maxx", "tsql_geom_miny", "tsql_geom_maxy"].into_iter().enumerate() {
        // The index does not know the type, which only sets the order of the axes.
        conn.create_scalar_function(name, 1, flags, move |ctx| {
            let bounds = spatial(ctx.get_raw(0), false)?.and_then(|value| value.bounds());
            Ok(bounds.map(|(low, high)| [low.0, high.0, low.1, high.1][i]))
        })?;
    }
    Ok(())
}
