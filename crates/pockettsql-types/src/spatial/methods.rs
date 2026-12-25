//! The methods and the properties of the two types.
use super::topology::{self, bounds, straight, Operation, Relation, Space};
use super::{measure, Fault, Figure, Kind, Path, Point, Shape, Spatial, KINDS, RANGE};
use crate::error::SqlError;
use crate::types::SqlType;

/// A method, or a property, which has no parentheses.
#[derive(Debug)]
pub struct Method {
    pub name: &'static str,
    pub property: bool,
    /// `None` belongs to both types.
    only: Option<bool>,
    /// The types of the arguments. `Null` is the type of the value itself.
    pub arguments: &'static [SqlType],
    /// `Null` is the type of the value itself.
    pub result: SqlType,
}

const SELF: SqlType = SqlType::Null;
const TEXT: SqlType = SqlType::NVarChar(None);
const NAME: SqlType = SqlType::NVarChar(Some(4000));
const BYTES: SqlType = SqlType::VarBinary(None);

const fn method(name: &'static str, arguments: &'static [SqlType], result: SqlType) -> Method {
    Method { name, property: false, only: None, arguments, result }
}

const fn property(name: &'static str, result: SqlType) -> Method {
    Method { name, property: true, only: None, arguments: &[], result }
}

const fn only(geography: bool, name: &'static str, arguments: &'static [SqlType], result: SqlType) -> Method {
    Method { name, property: false, only: Some(geography), arguments, result }
}

const fn only_property(geography: bool, name: &'static str, result: SqlType) -> Method {
    Method { name, property: true, only: Some(geography), arguments: &[], result }
}

const METHODS: &[Method] = &[
    method("ToString", &[], TEXT),
    method("AsTextZM", &[], TEXT),
    method("STAsText", &[], TEXT),
    method("STAsBinary", &[], BYTES),
    method("AsBinaryZM", &[], BYTES),
    method("AsGml", &[], SqlType::Xml),
    method("STGeometryType", &[], NAME),
    method("STNumPoints", &[], SqlType::Int),
    method("STNumGeometries", &[], SqlType::Int),
    method("STIsEmpty", &[], SqlType::Bit),
    method("STIsClosed", &[], SqlType::Bit),
    method("STStartPoint", &[], SELF),
    method("STEndPoint", &[], SELF),
    method("STPointN", &[SqlType::Int], SELF),
    method("STGeometryN", &[SqlType::Int], SELF),
    method("STLength", &[], SqlType::Float),
    method("STArea", &[], SqlType::Float),
    method("STDimension", &[], SqlType::Int),
    method("STIsValid", &[], SqlType::Bit),
    method("IsValidDetailed", &[], NAME),
    method("MinDbCompatibilityLevel", &[], SqlType::Int),
    method("STNumCurves", &[], SqlType::Int),
    method("STCurveN", &[SqlType::Int], SELF),
    method("InstanceOf", &[NAME], SqlType::Bit),
    method("STCurveToLine", &[], SELF),
    method("CurveToLineWithTolerance", &[SqlType::Float, SqlType::Bit], SELF),
    method("MakeValid", &[], SELF),
    method("STConvexHull", &[], SELF),
    method("STBuffer", &[SqlType::Float], SELF),
    method("BufferWithTolerance", &[SqlType::Float, SqlType::Float, SqlType::Bit], SELF),
    method("BufferWithCurves", &[SqlType::Float], SELF),
    method("Reduce", &[SqlType::Float], SELF),
    method("ShortestLineTo", &[SELF], SELF),
    method("Filter", &[SELF], SqlType::Bit),
    method("STIntersects", &[SELF], SqlType::Bit),
    method("STDisjoint", &[SELF], SqlType::Bit),
    method("STContains", &[SELF], SqlType::Bit),
    method("STWithin", &[SELF], SqlType::Bit),
    method("STEquals", &[SELF], SqlType::Bit),
    method("STOverlaps", &[SELF], SqlType::Bit),
    method("STDistance", &[SELF], SqlType::Float),
    method("STIntersection", &[SELF], SELF),
    method("STUnion", &[SELF], SELF),
    method("STDifference", &[SELF], SELF),
    method("STSymDifference", &[SELF], SELF),
    property("STSrid", SqlType::Int),
    property("HasZ", SqlType::Bit),
    property("HasM", SqlType::Bit),
    property("Z", SqlType::Float),
    property("M", SqlType::Float),
    property("IsNull", SqlType::Bit),
    only_property(false, "STX", SqlType::Float),
    only_property(false, "STY", SqlType::Float),
    only(false, "STTouches", &[SELF], SqlType::Bit),
    only(false, "STCrosses", &[SELF], SqlType::Bit),
    only(false, "STRelate", &[SELF, NAME], SqlType::Bit),
    only(false, "STBoundary", &[], SELF),
    only(false, "STCentroid", &[], SELF),
    only(false, "STPointOnSurface", &[], SELF),
    only(false, "STEnvelope", &[], SELF),
    only(false, "STIsSimple", &[], SqlType::Bit),
    only(false, "STIsRing", &[], SqlType::Bit),
    only(false, "STExteriorRing", &[], SELF),
    only(false, "STNumInteriorRing", &[], SqlType::Int),
    only(false, "STInteriorRingN", &[SqlType::Int], SELF),
    only_property(true, "Lat", SqlType::Float),
    only_property(true, "Long", SqlType::Float),
    only(true, "NumRings", &[], SqlType::Int),
    only(true, "RingN", &[SqlType::Int], SELF),
    only(true, "EnvelopeAngle", &[], SqlType::Float),
    only(true, "EnvelopeCenter", &[], SELF),
    only(true, "ReorientObject", &[], SELF),
];

/// A method or a property with its exact name.
pub fn find(geography: bool, name: &str, property: bool) -> Option<&'static Method> {
    METHODS.iter().find(|m| m.name == name && m.property == property && m.only.is_none_or(|only| only == geography))
}

/// The type of the text of `STGeomFromText` and the functions like it, and of
/// the binary value of `STGeomFromWKB`.
pub fn constructor(name: &str) -> Option<(Option<Kind>, bool)> {
    let (name, binary) = match name.strip_suffix("FromText") {
        Some(name) => (name, false),
        None => (name.strip_suffix("FromWKB")?, true),
    };
    Some((match name {
        "STGeom" => None,
        "STPoint" => Some(Kind::Point),
        "STLine" => Some(Kind::LineString),
        "STPoly" => Some(Kind::Polygon),
        "STMPoint" => Some(Kind::MultiPoint),
        "STMLine" => Some(Kind::MultiLineString),
        "STMPoly" => Some(Kind::MultiPolygon),
        "STGeomColl" => Some(Kind::GeometryCollection),
        _ => return None,
    }, binary))
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Float(f64),
    Bit(bool),
    Text(String),
    Bytes(Vec<u8>),
    Spatial(Box<Spatial>),
}

fn spatial(value: Spatial) -> Value {
    Value::Spatial(Box::new(value))
}

fn or_null<T>(value: Option<T>, make: impl FnOnce(T) -> Value) -> Value {
    value.map_or(Value::Null, make)
}

/// The methods that `ThrowIfInvalid` belongs to, with their parameters.
fn checked_in(geography: bool, name: &str) -> Vec<String> {
    let numbers = |method: &str| format!("{method}(Int32 n)");
    match name {
        "ToString" | "STAsText" | "AsTextZM" | "STAsBinary" | "AsBinaryZM" | "AsGml" | "STIsEmpty" | "STIsValid"
        | "IsValidDetailed" | "STLength" | "MinDbCompatibilityLevel" | "MakeValid" | "STIsRing"
        | "STSrid" | "HasZ" | "HasM" | "Z" | "M" | "STX" | "STY" | "Lat" | "Long" | "IsNull" => Vec::new(),
        "STStartPoint" if geography => vec![numbers("STPointN")],
        "STPointN" | "STBoundary" | "STEnvelope" => vec![String::new()],
        "STGeometryN" if !geography => vec!["STNumGeometries()".into(), numbers(name)],
        "STGeometryN" | "RingN" => vec![numbers(name)],
        "STCurveN" => vec!["STNumCurves()".into(), numbers(name)],
        "STInteriorRingN" => vec!["STNumInteriorRing()".into(), numbers(name)],
        "InstanceOf" => vec!["InstanceOf(String geometryType)".into()],
        "STCurveToLine" | "CurveToLineWithTolerance" => vec!["CurveToLineWithTolerance(Double tolerance, Boolean relative)".into()],
        "STBuffer" | "BufferWithCurves" => vec![format!("{name}(Double distance)")],
        "BufferWithTolerance" => vec!["BufferWithTolerance(Double distance, Double tolerance, Boolean relative)".into()],
        "Reduce" => vec!["Reduce(Double tolerance)".into()],
        _ if find(geography, name, false).is_some_and(|m| m.arguments.first() == Some(&SELF)) => {
            vec![format!("{name}({} other)", super::class(geography))]
        }
        _ => vec![format!("{name}()")],
    }
}

fn check(value: &Spatial, geography: bool, name: &str) -> Result<(), Fault> {
    let frames = checked_in(geography, name);
    if value.valid || frames.is_empty() {
        return Ok(());
    }
    let class = super::class(geography);
    let mut fault = Fault::argument("24144: This operation cannot be completed because the instance is not valid. Use MakeValid to convert the instance to a valid instance. Note that MakeValid may cause the points of a geometry instance to shift slightly.", &[]);
    if frames[0].is_empty() {
        return Err(fault);
    }
    fault = fault.through(&format!("{class}.ThrowIfInvalid()"));
    Err(frames.iter().fold(fault, |fault, frame| fault.through(&format!("{class}.{frame}"))))
}

/// The value of a method or a property. The arguments are not NULL.
pub fn call(value: &Spatial, name: &str, arguments: &[Value]) -> Result<Value, SqlError> {
    run(value, name, arguments).map_err(|fault| fault.into_error(value.geography))
}

fn index(name: &str, what: &str, n: i64) -> Fault {
    let (code, text) = match what {
        "point" => ("24102", "This number must be greater than or equal to 1 and less than or equal to the number of points returned by STNumPoints."),
        "geometry" => ("24103", "The number must be greater than or equal to 1 and should be less than or equal to the number of instances returned by STNumGeometries."),
        "curve" => ("24302", "The number must be greater than or equal to 1 and should be less than or equal to the number of curves returned by STNumCurves."),
        "ring" => ("24207", "The number must be greater than or equal to 1 and should be less than or equal to the number of rings returned by NumRings."),
        _ => ("24104", "The number must be greater than or equal to 1 and should be less than or equal to the number of rings returned by STNumInteriorRing."),
    };
    Fault { exception: RANGE, ..Fault::new(format!("{code}: The {what} index n ({n}) passed to {name} is less than 1. {text}\r\nParameter name: n"), &[]) }
}

fn run(value: &Spatial, name: &str, arguments: &[Value]) -> Result<Value, Fault> {
    let shape = &value.shape;
    let geography = value.geography;
    let of = |shape: Shape| spatial(value.with_shape(shape));
    let int = |n: usize| Value::Int(n as i64);
    let number = |i: usize| match arguments.get(i) {
        Some(Value::Int(n)) => *n as f64,
        Some(Value::Float(n)) => *n,
        _ => 0.0,
    };
    let nth = |what: &str| match arguments.first() {
        Some(Value::Int(n)) if *n >= 1 => Ok(*n as usize - 1),
        Some(Value::Int(n)) => {
            let fault = index(name, what, *n);
            Err(if name == "STPointN" { fault } else { fault.through(&format!("{}.{name}(Int32 n)", super::class(geography))) })
        }
        _ => Ok(usize::MAX),
    };
    let curve = shape.kind.is_curve();
    let points = || shape.points();
    let single = || (shape.kind == Kind::Point).then(|| points().first().copied()).flatten();
    let point = |p: &Point| of(Shape::point(*p));
    let ring = |n: usize| shape.kind.is_surface().then(|| shape.figures.get(n)).flatten().map(|figure| of(figure_shape(figure)));
    if name != "InstanceOf" || instance(shape.kind, arguments).is_some() {
        check(value, geography, name)?;
    }
    if let Some(Value::Spatial(other)) = arguments.first() {
        return with_other(value, other, name, arguments);
    }
    Ok(match name {
        "ToString" | "AsTextZM" => Value::Text(value.to_text(true)),
        "STAsText" => Value::Text(value.to_text(false)),
        "STAsBinary" => Value::Bytes(value.to_wkb(false)),
        "AsBinaryZM" => Value::Bytes(value.to_wkb(true)),
        "AsGml" => Value::Text(value.to_gml()),
        "STGeometryType" => Value::Text(shape.kind.name().into()),
        "STNumPoints" => int(points().len()),
        "STNumGeometries" => int(if shape.kind.is_collection() { shape.parts.len() } else { usize::from(!shape.is_empty()) }),
        "STIsEmpty" => Value::Bit(shape.is_empty()),
        "STIsClosed" => Value::Bit(is_closed(shape)),
        "STStartPoint" => or_null(points().first(), point),
        "STEndPoint" => or_null(points().last(), point),
        "STPointN" => or_null(points().get(nth("point")?), point),
        "STGeometryN" => {
            let n = nth("geometry")?;
            if shape.kind.is_collection() {
                or_null(shape.parts.get(n), |part| of(part.clone()))
            } else {
                or_null((n == 0 && !shape.is_empty()).then_some(shape), |shape| of(shape.clone()))
            }
        }
        "STLength" => Value::Float(measure::length(value)),
        "STArea" => Value::Float(measure::area(value)),
        "STDimension" => Value::Int(shape.dimension()),
        "STIsValid" => Value::Bit(value.valid),
        "IsValidDetailed" => {
            let problem = if value.valid { None } else { topology::problem(value) };
            Value::Text(problem.map_or("24400: Valid".into(), |(code, text)| format!("{code}: Not valid because {text}")))
        }
        "MinDbCompatibilityLevel" => {
            let new = shape.has_curves() || geography && (!value.valid || value.large);
            Value::Int(if new { 110 } else { 100 })
        }
        "STNumCurves" => or_null(curve.then(|| shape.figures.iter().map(|f| f.edges().len()).sum::<usize>()), int),
        "STCurveN" => {
            let n = nth("curve")?;
            or_null(shape.figures.first().filter(|_| curve).and_then(|f| f.edges().get(n).copied()), |(a, middle, b)| {
                let points: Vec<Point> = [Some(a), middle, Some(b)].into_iter().flatten().collect();
                of(figure_shape(&Figure { path: if middle.is_some() { Path::Arcs } else { Path::Lines }, points }))
            })
        }
        "InstanceOf" => match instance(shape.kind, arguments) {
            Some(is) => Value::Bit(is),
            None => {
                let text = if let Some(Value::Text(text)) = arguments.first() { text.as_str() } else { "" };
                return Err(Fault::argument(format!("24105: The geometryType argument in InstanceOf ('{text}') is not valid. This argument must contain one of the following types: Geometry, Point, LineString, Curve, Polygon, Surface, MultiPoint, MultiLineString, MultiPolygon, MultiCurve, MultiSurface, GeometryCollection, CircularString, CompoundCurve, CurvePolygon or FullGlobe (geography Data Type only)."),
                    &[&format!("{}.InstanceOf(String geometryType)", super::class(geography))]));
            }
        },
        "STCurveToLine" => of(without_curves(shape, value, None)),
        "CurveToLineWithTolerance" => of(without_curves(shape, value, Some(number(0)))),
        "MakeValid" => {
            if value.valid { spatial(value.clone()) } else { of(topology::overlay(value, value, Operation::Union)) }
        }
        "STConvexHull" => of(hull(value)),
        "STBuffer" | "BufferWithCurves" | "BufferWithTolerance" => of(topology::buffer(value, number(0))),
        "Reduce" => of(reduce(shape, number(0))),
        "STSrid" => Value::Int(i64::from(value.srid)),
        "HasZ" => Value::Bit(points().iter().any(|p| p.z.is_some())),
        "HasM" => Value::Bit(points().iter().any(|p| p.m.is_some())),
        "Z" => or_null(single().and_then(|p| p.z), Value::Float),
        "M" => or_null(single().and_then(|p| p.m), Value::Float),
        "IsNull" => Value::Bit(false),
        "STX" | "Long" => or_null(single(), |p| Value::Float(p.x)),
        "STY" | "Lat" => or_null(single(), |p| Value::Float(p.y)),
        "STBoundary" => of(topology::boundary(value)),
        "STCentroid" => or_null(measure::centroid(value), |p| point(&p)),
        "STPointOnSurface" => or_null(topology::point_on_surface(value), |p| point(&p)),
        "STEnvelope" => of(envelope(value)),
        "STIsSimple" => Value::Bit(topology::is_simple(value)),
        "STIsRing" => {
            or_null(curve.then(|| is_closed(shape) && topology::is_simple(value)), Value::Bit)
        }
        "STExteriorRing" => or_null(ring(0), |ring| ring),
        "STNumInteriorRing" => or_null(shape.kind.is_surface().then(|| shape.figures.len().saturating_sub(1)), int),
        "STInteriorRingN" => or_null(ring(nth("ring")?.saturating_add(1)), |ring| ring),
        "NumRings" => or_null(shape.kind.is_surface().then_some(shape.figures.len()), int),
        "RingN" => or_null(ring(nth("ring")?), |ring| ring),
        "EnvelopeAngle" => or_null(cap(value), |(_, angle)| Value::Float(angle)),
        "EnvelopeCenter" => or_null(cap(value), |(center, _)| point(&center)),
        "ReorientObject" => of(topology::reorient(shape)),
        _ => Value::Null,
    })
}

/// A method with another value. Values with different reference systems have
/// no relation.
fn with_other(value: &Spatial, other: &Spatial, name: &str, arguments: &[Value]) -> Result<Value, Fault> {
    check(other, value.geography, name)?;
    if value.srid != other.srid {
        return Ok(Value::Null);
    }
    let operation = match name {
        "STIntersection" => Some(Operation::Intersection),
        "STUnion" => Some(Operation::Union),
        "STDifference" => Some(Operation::Difference),
        "STSymDifference" => Some(Operation::SymmetricDifference),
        _ => None,
    };
    if let Some(operation) = operation {
        return Ok(spatial(value.with_shape(topology::overlay(value, other, operation))));
    }
    if name == "STDistance" {
        return Ok(or_null(measure::nearest(value, other), |(distance, ..)| Value::Float(distance)));
    }
    if name == "ShortestLineTo" {
        let shape = match measure::nearest(value, other) {
            Some((distance, a, b)) if distance > 0.0 => {
                Shape::simple(Kind::LineString, vec![Figure::lines(vec![Point::new(a.x, a.y), Point::new(b.x, b.y)])])
            }
            _ => Shape::empty(Kind::LineString),
        };
        return Ok(spatial(value.with_shape(shape)));
    }
    let relation = Relation::new(value, other);
    let (a, b) = (value.shape.dimension(), other.shape.dimension());
    Ok(Value::Bit(match name {
        "STIntersects" | "Filter" => relation.intersects(),
        "STDisjoint" => !relation.intersects(),
        "STContains" => relation.contains(),
        "STWithin" => relation.within(),
        "STEquals" => relation.equals(),
        "STOverlaps" => relation.overlaps(a, b),
        "STTouches" => relation.touches(),
        "STCrosses" => relation.crosses(a, b),
        "STRelate" => {
            let pattern = if let Some(Value::Text(pattern)) = arguments.get(1) { pattern.as_str() } else { "" };
            return relation.matches(pattern).map(Value::Bit).ok_or_else(|| Fault::argument(
                format!("24106: The intersectionPatternMatrix argument passed to STRelate (\"{pattern}\") is not valid. This argument must contain exactly nine characters, and the characters must be one of the following: 0, 1, 2, T, F, or *."),
                &["SqlGeometry.STRelate(SqlGeometry other, String intersectionPatternMatrix)"]));
        }
        _ => return Ok(Value::Null),
    }))
}

/// Whether a type is, or belongs to, the type of the argument.
fn instance(kind: Kind, arguments: &[Value]) -> Option<bool> {
    let Some(Value::Text(name)) = arguments.first() else { return None };
    let is = |list: &[Kind]| Some(list.contains(&kind));
    match name.to_ascii_lowercase().as_str() {
        "geometry" => Some(true),
        "curve" => Some(kind.is_curve()),
        "surface" | "curvepolygon" => Some(kind.is_surface()),
        "multicurve" => is(&[Kind::MultiLineString]),
        "multisurface" => is(&[Kind::MultiPolygon]),
        "geometrycollection" => Some(kind.is_collection()),
        name => KINDS.iter().find(|(_, known)| known.eq_ignore_ascii_case(name)).map(|(known, _)| *known == kind),
    }
}

fn is_closed(shape: &Shape) -> bool {
    let leaves = shape.leaves();
    !shape.is_empty() && leaves.iter().all(|leaf| match leaf.kind {
        Kind::Point => false,
        kind if kind.is_surface() => true,
        _ => leaf.figures.iter().all(|f| f.points.first().map(Point::at) == f.points.last().map(Point::at)),
    })
}

/// A ring as a line.
fn figure_shape(figure: &Figure) -> Shape {
    Shape::simple(match figure.path {
        Path::Lines => Kind::LineString,
        Path::Arcs => Kind::CircularString,
        Path::Compound(_) => Kind::CompoundCurve,
    }, vec![figure.clone()])
}

fn without_curves(shape: &Shape, value: &Spatial, tolerance: Option<f64>) -> Shape {
    let kind = match shape.kind {
        Kind::CircularString | Kind::CompoundCurve => Kind::LineString,
        Kind::CurvePolygon => Kind::Polygon,
        kind => kind,
    };
    let arcs = if value.geography && shape.kind.is_surface() { 4.0 } else { 32.0 };
    let steps = |figure: &Figure| match (tolerance, figure.edges().iter().find_map(|(a, m, b)| topology::circle(a, m.as_ref()?, b))) {
        (Some(tolerance), Some((_, radius, angle))) if tolerance > 0.0 && tolerance < radius => {
            (angle.abs() / (2.0 * (1.0 - tolerance / radius).acos())).ceil().max(2.0) as usize
        }
        (_, Some((_, _, angle))) => ((angle.abs() / std::f64::consts::PI * arcs).round() as usize).max(2),
        _ => 2,
    };
    let space = Space::of(&[value]);
    Shape {
        kind,
        figures: shape.figures.iter().map(|figure| Figure::lines(straight(figure, steps(figure), &space))).collect(),
        parts: shape.parts.iter().map(|part| without_curves(part, value, tolerance)).collect(),
    }
}

/// The smallest rectangle around a `geometry`.
fn envelope(value: &Spatial) -> Shape {
    let space = Space::of(&[value]);
    let curved = value.shape.has_curves();
    let points: Vec<Point> = value.shape.figures().iter().flat_map(|f| straight(f, 256, &space)).collect();
    let Some((mut low, mut high)) = bounds(&points) else { return Shape::empty(Kind::GeometryCollection) };
    if curved {
        let more = (high.0 - low.0).max(high.1 - low.1) * 1e-6;
        low = (low.0 - more, low.1 - more);
        high = (high.0 + more, high.1 + more);
    }
    // A rectangle has an area.
    let widen = |low: &mut f64, high: &mut f64| {
        if *low == *high {
            let more = if *low == 0.0 { 2e-8 } else { low.abs() * 2e-8 };
            *low -= more;
            *high += more;
        }
    };
    widen(&mut low.0, &mut high.0);
    widen(&mut low.1, &mut high.1);
    let corners = [low, (high.0, low.1), high, (low.0, high.1), low];
    Shape::simple(Kind::Polygon, vec![Figure::lines(corners.iter().map(|(x, y)| Point::new(*x, *y)).collect())])
}

/// The center of a circle around a `geography`, and its angle in degrees.
fn cap(value: &Spatial) -> Option<(Point, f64)> {
    if value.large {
        return Some((Point::new(0.0, 90.0), 180.0));
    }
    let space = Space::of(&[value]);
    let vector = |p: &Point| {
        let (lon, lat) = (p.x.to_radians(), p.y.to_radians());
        [lat.cos() * lon.cos(), lat.cos() * lon.sin(), lat.sin()]
    };
    let mut vectors = Vec::new();
    for leaf in value.shape.leaves() {
        for figure in &leaf.figures {
            let mut points = straight(figure, 8, &space);
            if points.len() > 1 && points.first().map(Point::at) == points.last().map(Point::at) {
                points.pop();
            }
            vectors.extend(points.iter().map(vector));
        }
    }
    let sum = vectors.iter().fold([0.0; 3], |sum: [f64; 3], v| [sum[0] + v[0], sum[1] + v[1], sum[2] + v[2]]);
    let length = sum.iter().map(|c| c * c).sum::<f64>().sqrt();
    if vectors.is_empty() || length == 0.0 {
        return None;
    }
    let center = sum.map(|c| c / length);
    let angle = vectors.iter().map(|v| {
        let gap = (0..3).map(|i| (v[i] - center[i]).powi(2)).sum::<f64>().sqrt();
        2.0 * (gap / 2.0).min(1.0).asin()
    }).fold(0.0, f64::max);
    let point = Point::new(center[1].atan2(center[0]).to_degrees(), center[2].atan2(center[0].hypot(center[1])).to_degrees());
    Some((point, angle.to_degrees() + if value.shape.has_curves() { 0.05 } else { 0.0 }))
}

/// The convex hull. It starts at the point on the right.
fn hull(value: &Spatial) -> Shape {
    /// The steps in a quarter of a circle.
    const STEPS: f64 = 512.0;
    let shape = &value.shape;
    if shape.kind == Kind::FullGlobe || value.large {
        return Shape::empty(Kind::FullGlobe);
    }
    let space = Space::of(&[value]);
    // The points, and the arcs and the steps of an arc that they belong to.
    let mut points: Vec<(Point, Option<(usize, usize)>)> = Vec::new();
    let mut arc = 0;
    for figure in shape.figures() {
        for (a, middle, b) in figure.edges() {
            let path = if middle.is_some() { Path::Arcs } else { Path::Lines };
            let steps = middle.and_then(|m| topology::circle(&a, &m, &b)).map_or(1, |(_, _, angle)| (angle.abs() / std::f64::consts::FRAC_PI_2 * STEPS).round().max(2.0) as usize);
            let edge = Figure { path, points: [Some(a), middle, Some(b)].into_iter().flatten().collect() };
            arc += 1;
            points.extend(straight(&edge, steps, &space).iter().enumerate().map(|(i, p)| (Point::new(p.x, p.y), middle.map(|_| (arc, i)))));
        }
        if let [p] = figure.points[..] {
            points.push((Point::new(p.x, p.y), None));
        }
    }
    let tags = points.clone();
    let mut points: Vec<Point> = points.into_iter().map(|(p, _)| p).collect();
    points.sort_by(|a, b| a.x.total_cmp(&b.x).then(a.y.total_cmp(&b.y)));
    points.dedup();
    match points[..] {
        [] => return if value.geography { Shape::empty(shape.kind) } else { Shape::empty(Kind::GeometryCollection) },
        [point] => return Shape::point(point),
        _ => {}
    }
    let turn = |o: &Point, a: &Point, b: &Point| topology::turn(&space, o, a, b);
    let half = |points: &mut dyn Iterator<Item = Point>| {
        let mut line: Vec<Point> = Vec::new();
        for p in points {
            // Points on an edge stay.
            while line.len() > 1 && turn(&line[line.len() - 2], &line[line.len() - 1], &p) < 0.0 {
                line.pop();
            }
            line.push(p);
        }
        line
    };
    let (first, last) = (points[0], points[points.len() - 1]);
    if points.iter().all(|p| turn(&first, &last, p) == 0.0) {
        let ends = if value.geography { vec![first, last] } else { vec![last, first] };
        return Shape::simple(Kind::LineString, vec![Figure::lines(ends)]);
    }
    let lower = half(&mut points.iter().copied());
    let upper = half(&mut points.iter().rev().copied());
    let curved = tags.iter().any(|(_, tag)| tag.is_some());
    let mut ring = lower;
    ring.pop();
    // A `geography` whose center is more to the north than to the east starts
    // at its lowest point.
    let north = value.geography && cap(value).is_some_and(|(center, _)| {
        let (lon, lat) = (center.x.to_radians(), center.y.to_radians());
        lat.sin().abs() > (lat.cos() * lon.sin()).abs()
    });
    let lowest = if north {
        let low = ring.iter().chain([&last]).map(|p| p.y).fold(f64::INFINITY, f64::min);
        ring.iter().position(|p| p.y == low)
    } else {
        ring.iter().position(|p| p.x == last.x)
    }.unwrap_or(ring.len());
    ring.extend(upper);
    ring.pop();
    let length = ring.len();
    ring.rotate_left(lowest % length);
    ring.push(ring[0]);
    if !curved {
        return Shape::simple(Kind::Polygon, vec![Figure::lines(ring)]);
    }
    let own = |p: &Point| tags.iter().filter(|(q, _)| q == p).filter_map(|(_, tag)| *tag).collect::<Vec<_>>();
    let places: Vec<Vec<(usize, usize)>> = ring.iter().map(own).collect();
    // The arc and the direction of a step from a point to the next one.
    let step = |i: usize| places[i].iter().find_map(|(arc, n)| {
        places[i + 1].iter().find(|(other, m)| arc == other && n.abs_diff(*m) == 1).map(|(_, m)| (*arc, m > n))
    });
    let (mut segments, mut out) = (Vec::new(), vec![ring[0]]);
    let mut at = 0;
    while at + 1 < ring.len() {
        let kind = step(at);
        let mut end = at + 1;
        while kind.is_some() && end + 1 < ring.len() && step(end) == kind {
            end += 1;
        }
        let arc = end - at > 1;
        if arc {
            out.push(ring[at + (end - at) / 2]);
        }
        out.push(ring[end]);
        segments.push(arc);
        at = end;
    }
    let path = if segments.iter().all(|arc| *arc) {
        Path::Arcs
    } else {
        Path::Compound(segments.iter().enumerate().flat_map(|(i, arc)| {
            super::Segment::run(*arc, if i > 0 && segments[i - 1] == *arc { 2 } else { 1 }).last()
        }).collect())
    };
    if segments.iter().any(|arc| *arc) {
        Shape::simple(Kind::CurvePolygon, vec![Figure { path, points: out }])
    } else {
        Shape::simple(Kind::Polygon, vec![Figure::lines(ring)])
    }
}

/// Fewer points, with the method of Douglas and Peucker.
fn reduce(shape: &Shape, tolerance: f64) -> Shape {
    fn keep(points: &[Point], tolerance: f64, out: &mut Vec<Point>) {
        let (Some(first), Some(last)) = (points.first(), points.last()) else { return };
        let far = |p: &Point| {
            let (dx, dy) = (last.x - first.x, last.y - first.y);
            let length = dx.hypot(dy);
            if length == 0.0 { (p.x - first.x).hypot(p.y - first.y) } else { ((p.x - first.x) * dy - (p.y - first.y) * dx).abs() / length }
        };
        let most = points.iter().enumerate().skip(1).take(points.len().saturating_sub(2))
            .map(|(i, p)| (i, far(p))).max_by(|a, b| a.1.total_cmp(&b.1));
        match most {
            Some((i, distance)) if distance > tolerance => {
                keep(&points[..=i], tolerance, out);
                keep(&points[i..], tolerance, out);
            }
            _ => out.push(*first),
        }
    }
    let figures = shape.figures.iter().map(|figure| {
        if figure.path != Path::Lines || figure.points.len() < 3 {
            return figure.clone();
        }
        let mut points = Vec::new();
        keep(&figure.points, tolerance, &mut points);
        points.extend(figure.points.last());
        let least = if shape.kind.is_surface() { 4 } else { 2 };
        if points.len() < least { figure.clone() } else { Figure::lines(points) }
    }).collect();
    Shape { kind: shape.kind, figures, parts: shape.parts.iter().map(|part| reduce(part, tolerance)).collect() }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Aggregate {
    Union,
    Collection,
    Envelope,
    ConvexHull,
}

impl Aggregate {
    pub fn from_name(name: &str) -> Option<Self> {
        Some(match name {
            "UnionAggregate" => Self::Union,
            "CollectionAggregate" => Self::Collection,
            "EnvelopeAggregate" => Self::Envelope,
            "ConvexHullAggregate" => Self::ConvexHull,
            _ => return None,
        })
    }

    /// The value of a group. Values of different reference systems give NULL.
    pub fn of(self, values: &[Spatial]) -> Option<Spatial> {
        let first = values.first()?;
        if values.iter().any(|v| v.srid != first.srid) {
            return None;
        }
        let all = || first.with_shape(Shape::collection(Kind::GeometryCollection, values.iter().map(|v| v.shape.clone()).collect()));
        Some(match self {
            Self::Collection => all(),
            Self::Union => values.iter().skip(1).fold(first.with_shape(topology::overlay(first, first, Operation::Union)), |sum, value| {
                sum.with_shape(topology::overlay(&sum, value, Operation::Union))
            }),
            Self::ConvexHull => first.with_shape(hull(&all())),
            Self::Envelope if first.geography => {
                let all = all();
                match cap(&all) {
                    Some((center, angle)) => first.with_shape(topology::circle_around(&center, angle.max(topology::SMALLEST))),
                    None => all,
                }
            }
            Self::Envelope => first.with_shape(envelope(&all())),
        })
    }
}
