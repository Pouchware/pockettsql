//! `geometry` and `geography` values.
//!
//! A value is stored and sent as the bytes of SQL Server. Edges of a
//! `geography` are parts of the planes through the center of the earth.
mod binary;
mod gml;
mod measure;
pub mod methods;
mod text;
mod topology;
mod validity;
mod wkb;
mod wkt;

use crate::error::SqlError;
use crate::types::SqlType;
use crate::hierarchy::clr_error_with;

pub use text::number;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    /// The longitude of a `geography`.
    pub x: f64,
    /// The latitude of a `geography`.
    pub y: f64,
    pub z: Option<f64>,
    pub m: Option<f64>,
}

impl Point {
    pub fn new(x: f64, y: f64) -> Self {
        Self { x, y, z: None, m: None }
    }

    fn at(&self) -> (f64, f64) {
        (self.x, self.y)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Point = 1,
    LineString,
    Polygon,
    MultiPoint,
    MultiLineString,
    MultiPolygon,
    GeometryCollection,
    CircularString,
    CompoundCurve,
    CurvePolygon,
    FullGlobe,
}

const KINDS: [(Kind, &str); 11] = [
    (Kind::Point, "Point"),
    (Kind::LineString, "LineString"),
    (Kind::Polygon, "Polygon"),
    (Kind::MultiPoint, "MultiPoint"),
    (Kind::MultiLineString, "MultiLineString"),
    (Kind::MultiPolygon, "MultiPolygon"),
    (Kind::GeometryCollection, "GeometryCollection"),
    (Kind::CircularString, "CircularString"),
    (Kind::CompoundCurve, "CompoundCurve"),
    (Kind::CurvePolygon, "CurvePolygon"),
    (Kind::FullGlobe, "FullGlobe"),
];

impl Kind {
    pub fn name(self) -> &'static str {
        KINDS[self as usize - 1].1
    }

    fn from_code(code: u8) -> Option<Self> {
        KINDS.get(usize::from(code).checked_sub(1)?).map(|(kind, _)| *kind)
    }

    /// The type of the parts of a collection of one type.
    fn element(self) -> Option<Self> {
        match self {
            Kind::MultiPoint => Some(Kind::Point),
            Kind::MultiLineString => Some(Kind::LineString),
            Kind::MultiPolygon => Some(Kind::Polygon),
            _ => None,
        }
    }

    pub fn is_collection(self) -> bool {
        matches!(self, Kind::MultiPoint | Kind::MultiLineString | Kind::MultiPolygon | Kind::GeometryCollection)
    }

    fn is_curve(self) -> bool {
        matches!(self, Kind::LineString | Kind::CircularString | Kind::CompoundCurve)
    }

    fn is_surface(self) -> bool {
        matches!(self, Kind::Polygon | Kind::CurvePolygon)
    }
}

/// An edge of a compound curve. The first edge of each part has its own code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Segment {
    Line,
    Arc,
    FirstLine,
    FirstArc,
}

impl Segment {
    /// The edges of one part of a compound curve.
    fn run(arc: bool, edges: usize) -> impl Iterator<Item = Self> {
        (0..edges).map(move |i| match (arc, i) {
            (true, 0) => Segment::FirstArc,
            (true, _) => Segment::Arc,
            (false, 0) => Segment::FirstLine,
            (false, _) => Segment::Line,
        })
    }

    fn is_arc(self) -> bool {
        matches!(self, Segment::Arc | Segment::FirstArc)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Path {
    Lines,
    Arcs,
    Compound(Vec<Segment>),
}

/// A point, a curve, or a ring of a polygon.
#[derive(Clone, Debug, PartialEq)]
pub struct Figure {
    pub path: Path,
    pub points: Vec<Point>,
}

impl Figure {
    pub fn lines(points: Vec<Point>) -> Self {
        Self { path: Path::Lines, points }
    }

    /// The edges: the first point, the point on an arc, and the last point.
    fn edges(&self) -> Vec<(Point, Option<Point>, Point)> {
        let p = &self.points;
        let mut edges = Vec::new();
        let mut at = 0;
        let mut push = |arc: bool| {
            let step = if arc { 2 } else { 1 };
            if at + step < p.len() {
                edges.push((p[at], arc.then(|| p[at + 1]), p[at + step]));
            }
            at += step;
            at + 1 < p.len()
        };
        match &self.path {
            Path::Lines => while push(false) {},
            Path::Arcs => while push(true) {},
            Path::Compound(segments) => segments.iter().for_each(|s| { push(s.is_arc()); }),
        }
        edges
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Shape {
    pub kind: Kind,
    /// The figures of a shape that is not a collection.
    pub figures: Vec<Figure>,
    pub parts: Vec<Shape>,
}

impl Shape {
    pub fn empty(kind: Kind) -> Self {
        Self { kind, figures: Vec::new(), parts: Vec::new() }
    }

    pub fn point(point: Point) -> Self {
        Self::simple(Kind::Point, vec![Figure::lines(vec![point])])
    }

    pub fn simple(kind: Kind, figures: Vec<Figure>) -> Self {
        Self { kind, figures, parts: Vec::new() }
    }

    pub fn collection(kind: Kind, parts: Vec<Shape>) -> Self {
        Self { kind, figures: Vec::new(), parts }
    }

    pub fn is_empty(&self) -> bool {
        self.kind != Kind::FullGlobe && self.figures.is_empty() && self.parts.iter().all(Shape::is_empty)
    }

    /// The shape itself and all its parts, each before its own parts.
    fn walk<'a>(&'a self, visit: &mut dyn FnMut(&'a Shape)) {
        visit(self);
        self.parts.iter().for_each(|part| part.walk(visit));
    }

    /// The shapes that are not collections.
    pub fn leaves(&self) -> Vec<&Shape> {
        let mut leaves = Vec::new();
        self.walk(&mut |shape| if !shape.kind.is_collection() { leaves.push(shape) });
        leaves
    }

    pub fn figures(&self) -> Vec<&Figure> {
        self.leaves().into_iter().flat_map(|leaf| &leaf.figures).collect()
    }

    pub fn points(&self) -> Vec<Point> {
        self.figures().into_iter().flat_map(|figure| figure.points.iter().copied()).collect()
    }

    fn any(&self, test: impl Fn(&Shape) -> bool) -> bool {
        let mut found = false;
        self.walk(&mut |shape| found |= test(shape));
        found
    }

    pub fn has_curves(&self) -> bool {
        self.any(|s| matches!(s.kind, Kind::CircularString | Kind::CompoundCurve | Kind::CurvePolygon))
    }

    pub fn dimension(&self) -> i64 {
        self.leaves().iter().filter(|leaf| !leaf.is_empty()).map(|leaf| match leaf.kind {
            Kind::Point => 0,
            kind if kind.is_curve() => 1,
            _ => 2,
        }).max().unwrap_or(-1)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spatial {
    pub geography: bool,
    pub srid: i32,
    pub shape: Shape,
    pub valid: bool,
    /// Larger than one half of the earth.
    pub large: bool,
}

const FORMAT: &str = "System.FormatException";
const ARGUMENT: &str = "System.ArgumentException";
const RANGE: &str = "System.ArgumentOutOfRangeException";

/// A message, and the methods that it passed, the innermost first.
#[derive(Debug)]
struct Fault {
    exception: &'static str,
    message: String,
    trace: Vec<String>,
}

impl Fault {
    fn new(message: impl Into<String>, trace: &[&str]) -> Self {
        Self { exception: FORMAT, message: message.into(), trace: trace.iter().map(|t| (*t).to_string()).collect() }
    }

    fn argument(message: impl Into<String>, trace: &[&str]) -> Self {
        Self { exception: ARGUMENT, ..Self::new(message, trace) }
    }

    fn through(mut self, method: &str) -> Self {
        self.trace.push(method.into());
        self
    }

    fn into_error(self, geography: bool) -> SqlError {
        // Only the names of other libraries have a full name here.
        let trace: String = self.trace.iter().map(|method| {
            let class = if method.starts_with("System.") { "" } else { "Microsoft.SqlServer.Types." };
            format!("   at {class}{method}\r\n")
        }).collect();
        let mut error = clr_error_with(type_name(geography), self.exception, &self.message, &trace);
        error.state = 1;
        error
    }
}

fn type_name(geography: bool) -> &'static str {
    if geography { "geography" } else { "geometry" }
}

fn class(geography: bool) -> &'static str {
    if geography { "SqlGeography" } else { "SqlGeometry" }
}

/// The ellipsoid of a reference system.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Ellipsoid {
    axis: f64,
    inverse_flattening: f64,
    /// Meters in the unit of lengths.
    unit: f64,
}

impl Ellipsoid {
    fn flattening(&self) -> f64 {
        if self.inverse_flattening == 0.0 { 0.0 } else { 1.0 / self.inverse_flattening }
    }
}

const REFERENCE_SYSTEMS: &[(i32, i32, f64, f64, f64)] = include!("reference_systems.rs");

/// An identifier of `sys.spatial_reference_systems`.
fn reference_system(srid: i32) -> Option<Ellipsoid> {
    REFERENCE_SYSTEMS.iter().find(|(first, last, ..)| (*first..=*last).contains(&srid))
        .map(|(_, _, axis, inverse_flattening, unit)| Ellipsoid { axis: *axis, inverse_flattening: *inverse_flattening, unit: *unit })
}

fn check_geography_srid(srid: i32) -> Result<(), Fault> {
    if reference_system(srid).is_some() {
        return Ok(());
    }
    Err(Fault::argument("24204: The spatial reference identifier (SRID) is not valid. The specified SRID must match one of the supported SRIDs displayed in the sys.spatial_reference_systems catalog view.",
        &["SqlGeography.set_Srid(Int32 value)"]))
}

fn check_geometry_srid(srid: i32) -> Result<(), Fault> {
    if (0..=999_999).contains(&srid) {
        return Ok(());
    }
    Err(Fault::new("24100: The spatial reference identifier (SRID) is not valid. SRIDs must be between 0 and 999999.",
        &["GeometryValidator.ValidateSrid(Int32 srid)", "Validator.SetSrid(Int32 srid)", "ForwardingGeoDataSink.SetSrid(Int32 srid)"]))
}

impl Spatial {
    /// A value that keeps the shape, with its flags.
    fn build(geography: bool, srid: i32, shape: Shape) -> Result<Self, Fault> {
        let mut value = Self { geography, srid, shape, valid: true, large: false };
        validity::set_flags(&mut value)?;
        Ok(value)
    }

    /// What the constructor of `SqlGeography` checks.
    fn construct(geography: bool, srid: i32, shape: Shape) -> Result<Self, Fault> {
        const CONSTRUCTOR: &str = "SqlGeography..ctor(GeoData g, Int32 srid)";
        if geography {
            check_geography_srid(srid).map_err(|f| f.through(CONSTRUCTOR))?;
        }
        Self::build(geography, srid, shape).map_err(|f| f.through(CONSTRUCTOR))
    }

    /// The same type and reference system with another shape.
    pub fn with_shape(&self, shape: Shape) -> Self {
        Self::build(self.geography, self.srid, shape.clone())
            .unwrap_or(Self { geography: self.geography, srid: self.srid, shape, valid: false, large: false })
    }

    /// `STGeomFromText` and the functions for one type. `None` is NULL.
    pub fn from_text(geography: bool, kind: Option<Kind>, text: &str, srid: i32) -> Result<Self, SqlError> {
        Self::read_text(geography, kind, text, srid).map_err(|fault| fault.into_error(geography))
    }

    fn read_text(geography: bool, kind: Option<Kind>, text: &str, srid: i32) -> Result<Self, Fault> {
        if !geography {
            const FROM_TEXT: &str = "SqlGeometry.GeometryFromText(OpenGisType type, SqlChars text, Int32 srid)";
            if !text.is_empty() {
                check_geometry_srid(srid).map_err(|f| f.through(wkt::READ).through(FROM_TEXT))?;
            }
            return wkt::read(false, kind, text).and_then(|shape| Self::build(false, srid, shape)).map_err(|f| f.through(FROM_TEXT));
        }
        const FROM_TEXT: &str = "SqlGeography.GeographyFromText(OpenGisType type, SqlChars taggedText, Int32 srid)";
        wkt::read(true, kind, text)
            .map_err(|f| f.through("SqlGeography.ParseText(OpenGisType type, SqlChars taggedText, Int32 srid)"))
            .and_then(|shape| Self::construct(true, srid, shape)).map_err(|f| f.through(FROM_TEXT))
    }

    /// A conversion of a text. `None` is NULL.
    pub fn parse(geography: bool, text: &str) -> Result<Option<Self>, SqlError> {
        if text.eq_ignore_ascii_case("null") {
            return Ok(None);
        }
        Self::read_text(geography, None, text, if geography { 4326 } else { 0 }).map(Some)
            .map_err(|fault| fault.through(&format!("{}.Parse(SqlString s)", class(geography))).into_error(geography))
    }

    /// The function `Point`.
    pub fn from_coordinates(geography: bool, first: f64, second: f64, srid: i32) -> Result<Self, SqlError> {
        const POINT: &str = "SqlGeography.Point(Double latitude, Double longitude, Int32 srid)";
        let build = || {
            if !geography {
                check_geometry_srid(srid).map_err(|f| Fault::new(f.message, &["SqlGeometry.Point(Double x, Double y, Int32 srid)"]))?;
                return Self::build(false, srid, Shape::point(Point::new(first, second)));
            }
            wkt::check_coordinates(true, &Point::new(second, first)).map_err(|f| Fault::new(f.message, &[POINT]))?;
            Self::construct(true, srid, Shape::point(Point::new(second, first))).map_err(|f| f.through(POINT))
        };
        build().map_err(|fault| fault.into_error(geography))
    }

    /// The bytes of a value that is in a table or comes from a client.
    /// `None` is NULL.
    pub fn from_bytes(geography: bool, bytes: &[u8]) -> Result<Option<Self>, SqlError> {
        binary::read(geography, bytes).map_err(|fault| fault.into_error(geography))
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        binary::write(self)
    }

    pub fn from_wkb(geography: bool, kind: Option<Kind>, bytes: &[u8], srid: i32) -> Result<Self, SqlError> {
        let from = if geography {
            "SqlGeography.GeographyFromBinary(OpenGisType type, SqlBytes wkbGeography, Int32 srid)"
        } else {
            "SqlGeometry.GeometryFromBinary(OpenGisType type, SqlBytes binary, Int32 srid)"
        };
        wkb::read(geography, kind, bytes, srid).and_then(|shape| Self::construct(geography, srid, shape))
            .map_err(|fault| fault.through(from).into_error(geography))
    }

    /// `STAsBinary`, or `AsBinaryZM`.
    pub fn to_wkb(&self, all: bool) -> Vec<u8> {
        wkb::write(&self.shape, all)
    }

    pub fn from_gml(geography: bool, xml: &str, srid: i32) -> Result<Self, SqlError> {
        gml::read(geography, xml, srid).and_then(|shape| Self::construct(geography, srid, shape))
            .map_err(|fault| fault.through(&format!("{}.GeomFromGml(SqlXml xml, Int32 srid)", class(geography))).into_error(geography))
    }

    pub fn to_gml(&self) -> String {
        gml::write(self)
    }

    /// `ToString` and `AsTextZM`, or `STAsText`, which has no Z and M.
    pub fn to_text(&self, all: bool) -> String {
        text::shape(&self.shape, all)
    }

    /// The lowest and the highest coordinates.
    pub fn bounds(&self) -> Option<((f64, f64), (f64, f64))> {
        topology::bounds(&self.shape.points())
    }

    /// The value with another reference system.
    pub fn set_srid(&self, srid: Option<i32>) -> Result<Self, SqlError> {
        let Some(srid) = srid else {
            let method = format!("{}.set_STSrid(SqlInt32 value)", class(self.geography));
            let fault = Fault { exception: "System.ArgumentNullException", ..Fault::new("Value cannot be null.", &[&method]) };
            return Err(fault.into_error(self.geography));
        };
        let checked = if self.geography {
            check_geography_srid(srid).map_err(|f| f.through("SqlGeography.set_STSrid(SqlInt32 value)"))
        } else {
            check_geometry_srid(srid).map_err(|f| Fault::argument(f.message, &["SqlGeometry.set_Srid(Int32 value)", "SqlGeometry.set_STSrid(SqlInt32 value)"]))
        };
        checked.map_err(|fault| fault.into_error(self.geography))?;
        Ok(Self { srid, ..self.clone() })
    }
}

/// Which of the two types a column type is.
pub fn is_geography(ty: &SqlType) -> Option<bool> {
    match ty {
        SqlType::Geometry => Some(false),
        SqlType::Geography => Some(true),
        _ => None,
    }
}
