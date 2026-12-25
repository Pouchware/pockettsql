//! The reader of well-known text. Its functions have the names and the order
//! of the methods in the messages of SQL Server.
use super::{Fault, Figure, Kind, Path, Point, Segment, Shape, KINDS};

pub(super) const READ: &str = "WellKnownTextReader.Read(OpenGisType type, Int32 srid)";
const TAGGED: &str = "WellKnownTextReader.ParseTaggedText(OpenGisType type)";
const TOKEN: &str = "WellKnownTextReader.RecognizeToken(Char token)";
const KEYWORD: &str = "WellKnownTextReader.RecognizeToken(String token)";
const OPTIONAL: &str = "WellKnownTextReader.RecognizeOptionalKeyword(String keyword)";
const EXECUTE: &str = "Validator.Execute(Transition transition)";
pub(super) const END_FIGURE: &str = "ForwardingGeoDataSink.EndFigure()";
const EMPTY_INPUT: &str = "24112: The well-known text (WKT) input is empty. To input an empty instance, specify an empty instance of one of the following types: Point, LineString, Polygon, MultiPoint, MultiLineString, MultiPolygon, CircularString, CompoundCurve, CurvePolygon or GeometryCollection.";
pub(super) const END: &str = "24209: Unexpected end of input. Check that the input data is complete and has not been truncated.";

type Read<T> = Result<T, Fault>;

struct Reader {
    text: Vec<char>,
    at: usize,
    geography: bool,
    /// An error of the sink that appears only at the end.
    late: Option<Fault>,
}

pub(super) fn read(geography: bool, kind: Option<Kind>, text: &str) -> Read<Shape> {
    if text.is_empty() {
        return Err(Fault::new(EMPTY_INPUT, &["WellKnownTextReader..ctor(SqlChars chars, GeoDataSink sink)"]));
    }
    let mut reader = Reader { text: text.chars().collect(), at: 0, geography, late: None };
    let whole = |r: &mut Reader| {
        let shape = r.tagged(kind, 0)?;
        r.skip_space();
        if r.at < r.text.len() {
            return Err(Fault::new("24111: The well-known text (WKT) input is not valid.", &[]));
        }
        r.late.take().map_or(Ok(shape), Err)
    };
    whole(&mut reader).map_err(|f: Fault| f.through(READ))
}

/// The rules for the coordinates of a point.
pub(super) fn check_coordinates(geography: bool, p: &Point) -> Read<()> {
    const POINT: &str = "Validator.ValidatePoint(Double x, Double y, Nullable`1 z, Nullable`1 m)";
    const GEOGRAPHY_POINT: &str = "GeographyValidator.ValidatePoint(Double x, Double y, Nullable`1 z, Nullable`1 m)";
    if ![Some(p.x), Some(p.y), p.z, p.m].into_iter().flatten().all(f64::is_finite) {
        let trace: &[&str] = if geography { &[POINT, GEOGRAPHY_POINT] } else { &[POINT] };
        return Err(Fault::new("24126: Point coordinates cannot be infinite or not a number (NaN).", trace));
    }
    if geography && p.y.abs() > 90.0 {
        return Err(Fault::new("24201: Latitude values must be between -90 and 90 degrees.", &[GEOGRAPHY_POINT]));
    }
    if geography && p.x.abs() > 15069.0 {
        return Err(Fault::new("24202: Longitude values must be between -15069 and 15069 degrees.", &[GEOGRAPHY_POINT]));
    }
    Ok(())
}

pub(super) const BEGIN_FIGURE: &str = "BeginFigure(Double x, Double y, Nullable`1 z, Nullable`1 m)";
pub(super) const ADD_LINE: &str = "AddLine(Double x, Double y, Nullable`1 z, Nullable`1 m)";
const ADD_ARC: &str = "AddCircularArc(Double x1, Double y1, Nullable`1 z1, Nullable`1 m1, Double x2, Double y2, Nullable`1 z2, Nullable`1 m2)";

/// A point on its way to the value.
pub(super) fn sink_point(geography: bool, point: Point, method: &str) -> Read<Point> {
    check_coordinates(geography, &point).map_err(|mut f| {
        f = f.through(&format!("Validator.{method}")).through(&format!("ForwardingGeoDataSink.{method}"));
        if geography { f.through(&format!("CoordinateReversingGeoDataSink.{method}")) } else { f }
    })?;
    Ok(point)
}

/// The rules for a ring of a polygon. `ring` counts from 0.
pub(super) fn check_ring(geography: bool, ring: usize, points: &[Point]) -> Read<()> {
    let of = |short: bool| {
        let (code, name) = match (geography, ring, short) {
            (true, _, true) => ("24305", format!("the ring number {}", ring + 1)),
            (true, _, false) => ("24306", format!("the ring number {}", ring + 1)),
            (false, 0, true) => ("24118", "the exterior ring".into()),
            (false, 0, false) => ("24119", "the exterior ring".into()),
            (false, _, true) => ("24120", format!("the interior ring number {ring}")),
            (false, _, false) => ("24121", format!("the interior ring number {ring}")),
        };
        if short {
            format!("{code}: The Polygon input is not valid because {name} does not have enough points. Each ring of a polygon must contain at least four points.")
        } else {
            format!("{code}: The Polygon input is not valid because the start and end points of {name} are not the same. Each ring of a polygon must have the same start and end points.")
        }
    };
    let method = format!("{}Validator.ValidatePolygonRing(Int32 iRing, Int32 cPoints, Double firstX, Double firstY, Double lastX, Double lastY)",
        if geography { "Geography" } else { "Geometry" });
    if points.len() < 4 {
        return Err(Fault::new(of(true), &[&method, EXECUTE]));
    }
    if points[0].at() != points[points.len() - 1].at() {
        return Err(Fault::new(of(false), &[&method, EXECUTE]));
    }
    Ok(())
}

pub(super) fn check_line(points: &[Point]) -> Read<()> {
    if points.len() < 2 {
        return Err(Fault::new("24117: The LineString input is not valid because it does not have enough points. A LineString must have at least two points.", &[EXECUTE]));
    }
    Ok(())
}

pub(super) fn check_arc(points: &[Point]) -> Read<()> {
    if points.len() < 3 {
        return Err(Fault::new("24212: The CircularString input is not valid because it does not have enough points. A CircularString must have at least three points.", &[EXECUTE]));
    }
    Ok(())
}

/// A number of the .NET Framework without white space.
pub(super) fn double(token: &str) -> Option<f64> {
    match token {
        "NaN" => return Some(f64::NAN),
        "Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    if !token.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'+' | b'-' | b'.' | b'e' | b'E')) {
        return None;
    }
    // The value of -0 is 0.
    token.parse::<f64>().ok().filter(|v| v.is_finite()).map(|v| v + 0.0)
}

impl Reader {
    fn skip_space(&mut self) {
        while self.text.get(self.at).is_some_and(|c| c.is_whitespace()) {
            self.at += 1;
        }
    }

    fn next(&mut self) -> Option<char> {
        self.skip_space();
        self.text.get(self.at).copied()
    }

    fn rest(&self, length: usize) -> String {
        self.text[self.at..].iter().take(length).collect()
    }

    fn starts_with(&self, word: &str) -> bool {
        self.rest(word.len()).eq_ignore_ascii_case(word)
    }

    fn token(&mut self, expected: char) -> Read<()> {
        match self.next() {
            Some(c) if c == expected => {
                self.at += 1;
                Ok(())
            }
            None => Err(Fault::new(END, &[TOKEN])),
            Some(c) => Err(Fault::new(format!("24142: Expected \"{expected}\" at position {}. The input has \"{c}\".", self.at), &[TOKEN])),
        }
    }

    fn keyword(&mut self, expected: &str) -> Read<()> {
        self.skip_space();
        let (length, left) = (expected.len(), self.text.len() - self.at);
        if left == 0 {
            return Err(Fault::new(END, &[KEYWORD]));
        }
        if left >= length && self.starts_with(expected) {
            self.at += length;
            return Ok(());
        }
        let found = self.rest(if left >= length { length } else { 1 });
        Err(Fault::new(format!("24142: Expected \"{expected}\" at position {}. The input has \"{found}\".",
            self.at + usize::from(left > length)), &[KEYWORD]))
    }

    /// The keyword, if the next letter is its first letter.
    fn optional_keyword(&mut self, keyword: &str) -> Read<bool> {
        if !self.next().is_some_and(|c| keyword.starts_with(c.to_ascii_uppercase())) {
            return Ok(false);
        }
        let read = |r: &mut Self| {
            r.keyword(keyword)?;
            // Another letter or digit makes it another word.
            match r.text.get(r.at) {
                Some(c) if !c.is_whitespace() && !matches!(c, '(' | ')' | ',') => {
                    Err(Fault::new("24111: The well-known text (WKT) input is not valid.", &[]))
                }
                _ => Ok(true),
            }
        };
        read(self).map_err(|f: Fault| f.through(OPTIONAL))
    }

    fn double(&mut self) -> Read<f64> {
        self.skip_space();
        let start = self.at;
        while self.text.get(self.at).is_some_and(|c| !c.is_whitespace() && *c != ')' && (*c != ',' || self.at == start)) {
            self.at += 1;
        }
        let token: String = self.text[start..self.at].iter().collect();
        double(&token).ok_or_else(|| {
            let shown = if token.is_empty() { self.rest(1) } else { token };
            let after = start + shown.chars().count();
            let position = if after == self.text.len() && after > start { after - 1 } else { after };
            Fault::new(format!("24141: A number is expected at position {position} of the input. The input has {shown}."),
                &["WellKnownTextReader.RecognizeDouble()"])
        })
    }

    fn optional_double(&mut self) -> Read<Option<f64>> {
        let read = |r: &mut Self| match r.next() {
            None | Some(')' | ',') => Ok(None),
            Some(_) if r.optional_keyword("NULL")? => Ok(None),
            Some(_) => r.double().map(Some),
        };
        read(self).map_err(|f: Fault| f.through("WellKnownTextReader.RecognizeOptionalDouble()"))
    }

    /// The next point. `first` is the first point of a figure.
    fn point(&mut self, first: Option<bool>) -> Read<Point> {
        let point = Point { x: self.double()?, y: self.double()?, z: self.optional_double()?, m: self.optional_double()? };
        sink_point(self.geography, point, match first {
            Some(true) => BEGIN_FIGURE,
            Some(false) => ADD_LINE,
            None => ADD_ARC,
        })
    }

    /// Whether another element of a list follows.
    fn more(&mut self) -> bool {
        let comma = self.next() == Some(',');
        self.at += usize::from(comma);
        comma
    }

    fn line_points(&mut self) -> Read<Vec<Point>> {
        self.token('(')?;
        let mut points = vec![self.point(Some(true))?];
        while self.more() {
            points.push(self.point(Some(false))?);
        }
        self.token(')')?;
        Ok(points)
    }

    fn arc_points(&mut self) -> Read<Vec<Point>> {
        self.token('(')?;
        let mut points = vec![self.point(Some(true))?];
        while self.more() {
            points.push(self.point(None)?);
            self.token(',')?;
            points.push(self.point(None)?);
        }
        self.token(')')?;
        Ok(points)
    }

    fn point_text(&mut self, parentheses: bool) -> Read<Shape> {
        let read = |r: &mut Self| {
            if r.optional_keyword("EMPTY")? {
                return Ok(Shape::empty(Kind::Point));
            }
            if parentheses {
                r.token('(')?;
            }
            let point = r.point(Some(true))?;
            if parentheses {
                r.token(')')?;
            }
            Ok(Shape::point(point))
        };
        read(self).map_err(|f: Fault| f.through("WellKnownTextReader.ParsePointText(Boolean parseParentheses)"))
    }

    /// A curve of lines. A ring of a polygon has its own rules.
    fn line_text(&mut self, ring: Option<usize>) -> Read<Figure> {
        let read = |r: &mut Self| {
            let points = r.line_points()?;
            r.end_figure(ring, &points, check_line)?;
            Ok(Figure::lines(points))
        };
        read(self).map_err(|f: Fault| f.through("WellKnownTextReader.ParseLineStringText()"))
    }

    fn end_figure(&self, ring: Option<usize>, points: &[Point], check: fn(&[Point]) -> Read<()>) -> Read<()> {
        match ring {
            Some(ring) => check_ring(self.geography, ring, points),
            None => check(points),
        }.map_err(|f: Fault| f.through(END_FIGURE))
    }

    fn arc_text(&mut self, ring: Option<usize>) -> Read<Option<Figure>> {
        let read = |r: &mut Self| {
            if r.optional_keyword("EMPTY")? {
                return Ok(None);
            }
            let points = r.arc_points()?;
            r.end_figure(ring, &points, check_arc)?;
            Ok(Some(Figure { path: Path::Arcs, points }))
        };
        read(self).map_err(|f: Fault| f.through("WellKnownTextReader.ParseCircularStringText()"))
    }

    fn compound_text(&mut self, ring: Option<usize>) -> Read<Option<Figure>> {
        let read = |r: &mut Self| {
            if r.optional_keyword("EMPTY")? {
                return Ok(None);
            }
            r.token('(')?;
            let (mut points, mut segments) = (Vec::<Point>::new(), Vec::new());
            loop {
                let arc = r.optional_keyword("CIRCULARSTRING")
                    .map_err(|f: Fault| f.through("WellKnownTextReader.RecognizeArcOrLineStart()"))?;
                let part = if arc { r.arc_points()? } else { r.line_points()? };
                if points.last().is_some_and(|last| *last != part[0]) {
                    return Err(Fault::new("24134: Sequential parts of a compound curve must have one common endpoint. Add a common endpoint. All coordinates, including optional Z and M, must be equal.", &[]));
                }
                let edges = if arc { part.len() / 2 } else { part.len() - 1 };
                segments.extend(Segment::run(arc, edges));
                let skip = usize::from(!points.is_empty());
                points.extend(&part[skip..]);
                if !r.more() {
                    break;
                }
            }
            r.token(')')?;
            r.end_figure(ring, &points, check_line)?;
            Ok(Some(Figure { path: Path::Compound(segments), points }))
        };
        read(self).map_err(|f: Fault| f.through("WellKnownTextReader.ParseCompoundCurveText()"))
    }

    fn polygon_text(&mut self) -> Read<Shape> {
        let read = |r: &mut Self| {
            if r.optional_keyword("EMPTY")? {
                return Ok(Shape::empty(Kind::Polygon));
            }
            r.token('(')?;
            let mut rings = Vec::new();
            loop {
                if r.optional_keyword("EMPTY")? {
                    r.end_figure(Some(rings.len()), &[], check_line)?;
                }
                rings.push(r.line_text(Some(rings.len()))?);
                if !r.more() {
                    break;
                }
            }
            r.token(')')?;
            Ok(Shape::simple(Kind::Polygon, rings))
        };
        read(self).map_err(|f: Fault| f.through("WellKnownTextReader.ParsePolygonText()"))
    }

    fn curve_polygon_text(&mut self) -> Read<Shape> {
        let read = |r: &mut Self| {
            if r.optional_keyword("EMPTY")? {
                return Ok(Shape::empty(Kind::CurvePolygon));
            }
            r.token('(')?;
            let mut rings = Vec::new();
            loop {
                let ring = Some(rings.len());
                let late = |code: &str, expected: &str, method: &str, geography: bool| Fault::new(
                    format!("{code}: Expected a call to {expected}, but {} was called.", if geography { "EndGeography" } else { "EndGeometry" }),
                    &[method, "Validator.EndGeo()", "ForwardingGeoDataSink.EndGeo()"]);
                if r.optional_keyword("EMPTY")? {
                    let fault = check_ring(false, rings.len(), &[]).err();
                    return Err(Fault::new(fault.map(|f| f.message).unwrap_or_default(), &["WellKnownTextReader.ParseRingText(Int32 i)"]));
                }
                let next: String = r.rest(2).to_ascii_uppercase();
                let figure = match next.as_str() {
                    "CI" => {
                        r.keyword("CIRCULARSTRING")?;
                        let figure = r.arc_text(ring)?;
                        if figure.is_none() {
                            r.late.get_or_insert(late("24300", "BeginFigure", "Validator.Expected(Transition what)", r.geography));
                        }
                        figure
                    }
                    "CO" => {
                        r.keyword("COMPOUNDCURVE")?;
                        let figure = r.compound_text(ring)?;
                        if figure.is_none() {
                            r.late.get_or_insert(late("24301", "AddSegmentLine or AddSegmentArc", "Validator.Expected(Transition what, Transition what2)", r.geography));
                        }
                        figure
                    }
                    _ => Some(r.line_text(ring)?),
                };
                rings.extend(figure);
                if !r.more() {
                    break;
                }
            }
            r.token(')')?;
            Ok(Shape::simple(Kind::CurvePolygon, rings))
        };
        read(self).map_err(|f: Fault| f.through("WellKnownTextReader.ParseCurvePolygonText()"))
    }

    /// A list of parts in parentheses.
    fn list(&mut self, kind: Kind, method: &str, mut part: impl FnMut(&mut Self) -> Read<Shape>) -> Read<Shape> {
        let mut read = |r: &mut Self| {
            if r.optional_keyword("EMPTY")? {
                return Ok(Shape::empty(kind));
            }
            r.token('(')?;
            let mut parts = vec![part(r)?];
            while r.more() {
                parts.push(part(r)?);
            }
            r.token(')')?;
            Ok(Shape::collection(kind, parts))
        };
        read(self).map_err(|f: Fault| f.through(&format!("WellKnownTextReader.{method}()")))
    }

    fn label(&mut self) -> Read<Kind> {
        self.skip_space();
        // A longer name that starts with a shorter one does not exist.
        let word: String = self.text[self.at..].iter().take_while(|c| c.is_alphabetic()).collect();
        if let Some((kind, name)) = KINDS.iter().find(|(_, name)| name.eq_ignore_ascii_case(&word)) {
            self.at += name.len();
            return Ok(*kind);
        }
        // At the end, the text before the end appears.
        let start = if self.at == self.text.len() { self.at - 1 } else { self.at };
        let shown: String = self.text[start..].iter().take(20).collect();
        let shown = shown.trim();
        Err(Fault::new(format!("24114: The label {shown} in the input well-known text (WKT) is not valid. Valid labels are POINT, LINESTRING, POLYGON, MULTIPOINT, MULTILINESTRING, MULTIPOLYGON, GEOMETRYCOLLECTION, CIRCULARSTRING, COMPOUNDCURVE, CURVEPOLYGON and FULLGLOBE (geography Data Type only)."),
            &["OpenGisTypes.ParseLabel(String input)"]))
    }

    fn tagged(&mut self, expected: Option<Kind>, depth: usize) -> Read<Shape> {
        let read = |r: &mut Self| {
            let kind = match expected {
                Some(kind) => {
                    r.keyword(&kind.name().to_ascii_uppercase())?;
                    kind
                }
                None => r.label()?,
            };
            let curve = |figure: Option<Figure>| Shape::simple(kind, figure.into_iter().collect());
            Ok(match kind {
                Kind::Point => r.point_text(true)?,
                Kind::LineString => {
                    if r.optional_keyword("EMPTY").map_err(|f: Fault| f.through("WellKnownTextReader.ParseLineStringText()"))? {
                        return Ok(Shape::empty(kind));
                    }
                    curve(Some(r.line_text(None)?))
                }
                Kind::CircularString => curve(r.arc_text(None)?),
                Kind::CompoundCurve => curve(r.compound_text(None)?),
                Kind::Polygon => r.polygon_text()?,
                Kind::CurvePolygon => r.curve_polygon_text()?,
                Kind::MultiPoint => {
                    // The first point decides whether all have parentheses.
                    let mut parentheses = None;
                    r.list(kind, "ParseMultiPointText", |r| {
                        let own = *parentheses.get_or_insert_with(|| {
                            matches!(r.next(), None | Some('(' | 'E' | 'e'))
                        });
                        r.point_text(own)
                    })?
                }
                Kind::MultiLineString => r.list(kind, "ParseMultiLineStringText", |r| {
                    if r.optional_keyword("EMPTY")? {
                        return Ok(Shape::empty(Kind::LineString));
                    }
                    Ok(Shape::simple(Kind::LineString, vec![r.line_text(None)?]))
                })?,
                Kind::MultiPolygon => r.list(kind, "ParseMultiPolygonText", Self::polygon_text)?,
                Kind::GeometryCollection => r.list(kind, "ParseGeometryCollectionText", |r| r.tagged(None, depth + 1))?,
                Kind::FullGlobe => {
                    const BEGIN: &str = "ForwardingGeoDataSink.BeginGeo(OpenGisType type)";
                    if !r.geography {
                        return Err(Fault::new("24303: The OpenGisGeometryType provided, FullGlobe, is not valid.",
                            &["Validator.BeginGeo(OpenGisType type)", BEGIN]));
                    }
                    if depth > 0 {
                        return Err(Fault::new("24150: FullGlobe instances cannot be objects in the GeometryCollection. GeometryCollections can contain the following instances: Points, MultiPoints, LineStrings, MultiLineStrings, Polygons, MultiPolygons, CircularStrings, CompoundCurves, CurvePolygons and GeometryCollections.",
                            &[EXECUTE, BEGIN]));
                    }
                    Shape::empty(kind)
                }
            })
        };
        read(self).map_err(|f: Fault| f.through(TAGGED))
    }
}
