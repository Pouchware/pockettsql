//! Geography Markup Language. The functions of the reader have the names of
//! the methods in the messages of SQL Server.
use super::{check_geography_srid, check_geometry_srid, wkt, Fault, Figure, Kind, Path, Point, Segment, Shape, Spatial};
use super::text::{number, parts};

const NAMESPACE: &str = "http://www.opengis.net/gml";

pub(super) fn write(value: &Spatial) -> String {
    let mut text = String::new();
    write_shape(&mut text, &value.shape, value.geography);
    // The first element has the namespace.
    let end = text.find([' ', '>']).unwrap_or(text.len());
    text.insert_str(end, &format!(" xmlns=\"{NAMESPACE}\""));
    text
}

fn element(out: &mut String, name: &str, content: impl FnOnce(&mut String)) {
    let mut inner = String::new();
    content(&mut inner);
    if inner.is_empty() {
        out.push_str(&format!("<{name} />"));
    } else {
        out.push_str(&format!("<{name}>{inner}</{name}>"));
    }
}

fn coordinates(out: &mut String, points: &[Point], geography: bool) {
    let list: Vec<String> = points.iter().map(|p| {
        let (first, next) = if geography { (p.y, p.x) } else { (p.x, p.y) };
        format!("{} {}", number(first), number(next))
    }).collect();
    out.push_str(&list.join(" "));
}

fn curve(out: &mut String, arc: bool, points: &[Point], geography: bool) {
    element(out, if arc { "ArcString" } else { "LineString" }, |out| {
        element(out, "posList", |out| coordinates(out, points, geography));
    });
}

fn curve_members(out: &mut String, figure: &Figure, geography: bool) {
    let list = match &figure.path {
        Path::Compound(segments) => parts(figure, segments),
        path => vec![(*path == Path::Arcs, figure.points.as_slice())],
    };
    for (arc, points) in list {
        element(out, "curveMember", |out| curve(out, arc, points, geography));
    }
}

fn write_shape(out: &mut String, shape: &Shape, geography: bool) {
    let figure = shape.figures.first();
    let points = figure.map_or(&[][..], |figure| &figure.points);
    let members = |out: &mut String, name: &str, member: &str| {
        element(out, name, |out| element(out, member, |out| {
            shape.parts.iter().for_each(|part| write_shape(out, part, geography));
        }));
    };
    match shape.kind {
        Kind::Point => element(out, "Point", |out| element(out, "pos", |out| coordinates(out, points, geography))),
        Kind::LineString | Kind::CircularString => curve(out, shape.kind == Kind::CircularString, points, geography),
        Kind::CompoundCurve => element(out, "CompositeCurve", |out| {
            if let Some(figure) = figure {
                curve_members(out, figure, geography);
            }
        }),
        Kind::Polygon | Kind::CurvePolygon => {
            let lines = shape.kind == Kind::Polygon;
            element(out, if lines { "Polygon" } else { "PolygonPatch" }, |out| {
                for (i, ring) in shape.figures.iter().enumerate() {
                    element(out, if i == 0 { "exterior" } else { "interior" }, |out| {
                        if lines {
                            element(out, "LinearRing", |out| element(out, "posList", |out| coordinates(out, &ring.points, geography)));
                        } else {
                            element(out, "Ring", |out| curve_members(out, ring, geography));
                        }
                    });
                }
            });
        }
        Kind::MultiPoint => members(out, "MultiPoint", "pointMembers"),
        Kind::MultiLineString => members(out, "MultiCurve", "curveMembers"),
        Kind::MultiPolygon => members(out, "MultiSurface", "surfaceMembers"),
        Kind::GeometryCollection => members(out, "MultiGeometry", "geometryMembers"),
        Kind::FullGlobe => out.push_str("<FullGlobe />"),
    }
}

type Read<T> = Result<T, Fault>;
type Node<'a, 'x> = roxmltree::Node<'a, 'x>;

/// The place in the list of the children of an element.
struct Cursor<'a, 'x> {
    parent: Node<'a, 'x>,
    next: Option<Node<'a, 'x>>,
}

struct Reader {
    geography: bool,
}

const READ: &str = "Read(Int32 srid)";
const START: &str = "System.Xml.XmlReader.ReadStartElement(String localname, String ns)";

/// A method of the reader.
fn at(method: &str) -> String {
    format!("GeographyMarkupLanguageReader.{method}")
}

fn xml_fault(message: String, trace: &str) -> Fault {
    Fault { exception: "System.Xml.XmlException", ..Fault::new(message, &[trace]) }
}

pub(super) fn read(geography: bool, xml: &str, srid: i32) -> Read<Shape> {
    let read = || {
        if geography {
            check_geography_srid(srid).map_err(|f: Fault| Fault::new(f.message, &["GeographyValidator.ValidateSrid(Int32 srid)",
                "Validator.SetSrid(Int32 srid)", "ForwardingGeoDataSink.SetSrid(Int32 srid)"]))?;
        } else {
            check_geometry_srid(srid)?;
        }
        let invalid = || Fault::new("One of the identified items was in an invalid format.", &[&at("ParseGmlGeometry()")]);
        // A value can have more than one element.
        let whole = format!("<x>{xml}</x>");
        let document = roxmltree::Document::parse(&whole).map_err(|_| invalid())?;
        let mut cursor = Cursor::inside(document.root_element());
        let shape = Reader { geography }.geometry(&mut cursor)?;
        if cursor.peek().is_some() {
            return Err(Fault::new("24128: The Geography Markup Language (GML) input must have a single top-level tag.", &[]));
        }
        Ok(shape)
    };
    read().map_err(|f: Fault| f.through(&at(READ)))
}

impl<'a, 'x> Cursor<'a, 'x> {
    fn inside(parent: Node<'a, 'x>) -> Self {
        Self { parent, next: parent.first_child() }
    }

    /// The next node that is not a comment or white space.
    fn peek(&mut self) -> Option<Node<'a, 'x>> {
        while let Some(node) = self.next {
            if node.is_element() || node.is_text() && !node.text().unwrap_or("").trim().is_empty() {
                return Some(node);
            }
            self.next = node.next_sibling();
        }
        None
    }

    fn is_next(&mut self, name: &str) -> bool {
        self.peek().is_some_and(|node| node.has_tag_name((NAMESPACE, name)))
    }

    /// The content of the next element, which must have the name.
    fn start(&mut self, name: &str) -> Read<Self> {
        let method = at("ReadStartOrEmptyElement(String element)");
        let missing = |found: &str| xml_fault(format!("'{found}' is an invalid XmlNodeType."), START).through(&method);
        let node = self.peek().ok_or_else(|| missing("EndElement"))?;
        if node.is_text() {
            return Err(missing("Text"));
        }
        if !node.has_tag_name((NAMESPACE, name)) {
            return Err(xml_fault(format!("Element '{name}' with namespace name '{NAMESPACE}' was not found."), START).through(&method));
        }
        if node.attributes().next().is_some() {
            return Err(Fault::new("24130: The given XML instance contains attributes. Attributes in Geography Markup Language (GML) input are not permitted.", &[&method]));
        }
        self.next = node.next_sibling();
        Ok(Self::inside(node))
    }

    fn end(mut self) -> Read<()> {
        match self.peek() {
            None => Ok(()),
            Some(node) => Err(xml_fault(format!("'{}' is an invalid XmlNodeType.", if node.is_text() { "Text" } else { "Element" }),
                "System.Xml.XmlReader.ReadEndElement()")),
        }
    }

    fn numbers(&self) -> Read<Vec<f64>> {
        const CONTENT: &str = "System.Xml.XmlReader.ReadContentAs(Type returnType, IXmlNamespaceResolver namespaceResolver)";
        let text: String = self.parent.children().filter_map(|node| node.text().filter(|_| node.is_text())).collect();
        text.split_whitespace().map(|token| match token {
            "INF" => Ok(f64::INFINITY),
            "-INF" => Ok(f64::NEG_INFINITY),
            _ => wkt::double(token).ok_or_else(|| {
                let converters = ["System.Number.ParseDouble(String value, NumberStyles options, NumberFormatInfo numfmt)",
                    "System.Xml.XmlConvert.ToDouble(String s)",
                    "System.Xml.Schema.XmlUntypedConverter.ChangeType(Object value, Type destinationType, IXmlNamespaceResolver nsResolver)",
                    "System.Xml.Schema.XmlListConverter.ToArray[T](Object list, IXmlNamespaceResolver nsResolver)",
                    "System.Xml.Schema.XmlUntypedConverter.ChangeType(String value, Type destinationType, IXmlNamespaceResolver nsResolver)",
                    CONTENT].map(|method| format!("   at {method}\r\n")).concat();
                xml_fault(format!("Content cannot be converted to the type System.Double[]. ---> System.FormatException: Input string was not in a correct format.\r\nSystem.FormatException: \r\n{}",
                    converters.trim_end()), CONTENT)
            }),
        }).collect()
    }
}

/// The last end of the figure must be the start of the next part.
fn join(points: &mut Vec<Point>, own: Vec<Point>) -> Read<()> {
    if points.last().is_some_and(|last| own.first().is_some_and(|first| first != last)) {
        return Err(Fault::new("24134: Sequential parts of a compound curve must have one common endpoint. Add a common endpoint. All coordinates, including optional Z and M, must be equal.",
            &[&at("AddPoint(Double x, Double y)"), &at("ParseGmlPosListElement(Boolean allowEmpty)")]));
    }
    points.extend(own.into_iter().skip(usize::from(!points.is_empty())));
    Ok(())
}

impl Reader {
    fn point(&self, first: f64, next: f64, begin: bool) -> Read<Point> {
        let point = if self.geography { Point::new(next, first) } else { Point::new(first, next) };
        wkt::sink_point(self.geography, point, if begin { wkt::BEGIN_FIGURE } else { wkt::ADD_LINE })
            .map_err(|mut f: Fault| {
                // The reader swaps the coordinates itself.
                f.trace.retain(|method| !method.starts_with("CoordinateReversing"));
                f.through(&at("AddPoint(Double x, Double y)"))
            })
    }

    fn pos(&self, cursor: &mut Cursor<'_, '_>, begin: bool) -> Read<Option<Point>> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let numbers = cursor.start("pos")?.numbers()?;
            match numbers[..] {
                [] => Ok(None),
                [first, next] => self.point(first, next, begin).map(Some),
                _ => Err(Fault::new(format!("24131: The given pos element provides {} coordinates. A pos element must contain exactly two coordinates.", numbers.len()), &[])),
            }
        };
        read(cursor).map_err(|f: Fault| f.through(&at("ParseGmlPosElement(Boolean allowEmpty)")))
    }

    fn pos_list(&self, cursor: &mut Cursor<'_, '_>) -> Read<Vec<Point>> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let numbers = cursor.start("posList")?.numbers()?;
            if numbers.len() % 2 != 0 {
                return Err(Fault::new(format!("24132: The posList element provided has {} coordinates. The number of coordinates in a posList element must be an even number.", numbers.len()), &[]));
            }
            numbers.as_chunks::<2>().0.iter().enumerate().map(|(i, pair)| self.point(pair[0], pair[1], i == 0)).collect()
        };
        read(cursor).map_err(|f: Fault| f.through(&at("ParseGmlPosListElement(Boolean allowEmpty)")))
    }

    /// The points of a line, an arc or a ring.
    fn points(&self, cursor: &mut Cursor<'_, '_>, name: &str, method: &str) -> Read<Vec<Point>> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let mut inner = cursor.start(name)?;
            let mut points = Vec::new();
            if inner.peek().is_none() {
                return Ok(points);
            }
            if inner.is_next("pos") {
                while inner.is_next("pos") {
                    points.extend(self.pos(&mut inner, points.is_empty())?);
                }
            } else {
                points = self.pos_list(&mut inner)?;
            }
            inner.end()?;
            Ok(points)
        };
        read(cursor).map_err(|f: Fault| f.through(&at(method)))
    }

    fn point_shape(&self, cursor: &mut Cursor<'_, '_>) -> Read<Shape> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let mut inner = cursor.start("Point")?;
            if inner.peek().is_none() {
                return Ok(Shape::empty(Kind::Point));
            }
            let point = self.pos(&mut inner, true)?;
            inner.end()?;
            Ok(point.map_or(Shape::empty(Kind::Point), Shape::point))
        };
        read(cursor).map_err(|f: Fault| f.through(&at("ParseGmlPointElement(Boolean allowEmpty)")).through(&at("ParseGmlPointShape()")))
    }

    fn line_shape(&self, cursor: &mut Cursor<'_, '_>) -> Read<Shape> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let points = self.points(cursor, "LineString", "ParseGmlLineString()")?;
            if points.is_empty() {
                return Ok(Shape::empty(Kind::LineString));
            }
            wkt::check_line(&points).map_err(|f: Fault| f.through(wkt::END_FIGURE))?;
            Ok(Shape::simple(Kind::LineString, vec![Figure::lines(points)]))
        };
        read(cursor).map_err(|f: Fault| f.through(&at("ParseGmlLineStringShape()")))
    }

    fn arc_shape(&self, cursor: &mut Cursor<'_, '_>, name: &str) -> Read<Shape> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let points = self.points(cursor, name, "ParseGmlArcString()")?;
            if points.is_empty() {
                return Ok(Shape::empty(Kind::CircularString));
            }
            wkt::check_arc(&points).map_err(|f: Fault| f.through(wkt::END_FIGURE))?;
            Ok(Shape::simple(Kind::CircularString, vec![Figure { path: Path::Arcs, points }]))
        };
        read(cursor).map_err(|f: Fault| f.through(&at("ParseGmlArcStringShape()")))
    }

    /// The members of a compound curve or of a ring.
    fn composite(&self, inner: &mut Cursor<'_, '_>) -> Read<Option<Figure>> {
        let read = |inner: &mut Cursor<'_, '_>| {
            let (mut points, mut segments, mut arcs) = (Vec::new(), Vec::new(), true);
            while inner.peek().is_some() {
                let mut member = inner.start("curveMember")?;
                let arc = !member.is_next("LineString");
                let method = if arc { "ParseGmlArcString()" } else { "ParseGmlLineString()" };
                let own = self.points(&mut member, if arc { "ArcString" } else { "LineString" }, method)?;
                member.end()?;
                let edges = if arc { own.len() / 2 } else { own.len().saturating_sub(1) };
                segments.extend(Segment::run(arc, edges));
                arcs &= arc;
                join(&mut points, own).map_err(|f: Fault| f.through(&at(method)))?;
            }
            let path = if arcs { Path::Arcs } else { Path::Compound(segments) };
            Ok(Some(Figure { path, points }).filter(|figure| !figure.points.is_empty()))
        };
        read(inner).map_err(|f: Fault| f.through(&at("ParseGmlCompositeCurveFigure()")))
    }

    fn compound_shape(&self, cursor: &mut Cursor<'_, '_>) -> Read<Shape> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let mut inner = cursor.start("CompositeCurve")?;
            let mut figure = self.composite(&mut inner)?;
            if let Some(Figure { path, points }) = &mut figure
                && *path == Path::Arcs
            {
                *path = Path::Compound(Segment::run(true, points.len() / 2).collect());
            }
            Ok(Shape::simple(Kind::CompoundCurve, figure.into_iter().collect()))
        };
        read(cursor).map_err(|f: Fault| f.through(&at("ParseGmlCompositeCurveShape()")))
    }

    /// The rings of a polygon.
    fn rings(&self, cursor: &mut Cursor<'_, '_>, name: &str, linear: bool) -> Read<Vec<Figure>> {
        let mut inner = cursor.start(name)?;
        let mut rings: Vec<Figure> = Vec::new();
        while rings.is_empty() && inner.peek().is_some() || inner.is_next("interior") {
            let (side, word) = if rings.is_empty() { ("exterior", "Exterior") } else { ("interior", "Interior") };
            let method = at(&format!("ParseGml{word}{}RingElement()", if linear { "Linear" } else { "" }));
            let check = |points: &[Point]| wkt::check_ring(self.geography, rings.len(), points).map_err(|f: Fault| f.through(wkt::END_FIGURE));
            let read = |inner: &mut Cursor<'_, '_>| {
                let mut ring = inner.start(side)?;
                if ring.peek().is_none() {
                    check(&[])?;
                }
                let figure = if linear {
                    Figure::lines(self.points(&mut ring, "LinearRing", "ParseGmlLinearRingElement()")?)
                } else {
                    let mut content = ring.start("Ring").map_err(|f: Fault| f.through(&at("ParseGmlRingElement()")))?;
                    self.composite(&mut content)?.unwrap_or(Figure::lines(Vec::new()))
                };
                ring.end()?;
                Ok(figure)
            };
            let figure = read(&mut inner).map_err(|f: Fault| f.through(&method))?;
            check(&figure.points)?;
            rings.push(figure);
        }
        inner.end()?;
        Ok(rings)
    }

    /// A collection with members in one element or in one element each.
    fn collection(&self, cursor: &mut Cursor<'_, '_>, kind: Kind, name: &str, member: &str) -> Read<Shape> {
        let read = |cursor: &mut Cursor<'_, '_>| {
            let mut inner = cursor.start(name)?;
            let mut parts = Vec::new();
            let mut part = |cursor: &mut Cursor<'_, '_>| {
                parts.push(match kind {
                    Kind::MultiPoint => self.point_shape(cursor)?,
                    Kind::MultiLineString => self.line_shape(cursor)?,
                    Kind::MultiPolygon => self.polygon_shape(cursor)?,
                    _ => self.geometry(cursor)?,
                });
                Ok::<_, Fault>(())
            };
            while inner.is_next(member) {
                let mut one = inner.start(member)?;
                part(&mut one)?;
                one.end()?;
            }
            if inner.peek().is_some() {
                let mut all = inner.start(&format!("{member}s"))?;
                while all.peek().is_some() {
                    part(&mut all)?;
                }
            }
            inner.end()?;
            Ok(Shape::collection(kind, parts))
        };
        read(cursor).map_err(|f: Fault| f.through(&at("ParseMultiItemElement(String header, String member, String members, ItemParserDelegate parseItem)"))
            .through(&at(&format!("ParseGml{name}Shape()"))))
    }

    fn polygon_shape(&self, cursor: &mut Cursor<'_, '_>) -> Read<Shape> {
        self.rings(cursor, "Polygon", true).map(|rings| Shape::simple(Kind::Polygon, rings))
            .map_err(|f: Fault| f.through(&at("ParseGmlPolygonShape()")))
    }

    fn geometry(&self, cursor: &mut Cursor<'_, '_>) -> Read<Shape> {
        let node = cursor.peek().filter(Node::is_element)
            .ok_or_else(|| Fault::new("One of the identified items was in an invalid format.", &[&at("ParseGmlGeometry()")]))?;
        let name = node.tag_name();
        match name.name() {
            _ if name.namespace() != Some(NAMESPACE) => {}
            "Point" => return self.point_shape(cursor),
            "LineString" => return self.line_shape(cursor),
            "Polygon" => return self.polygon_shape(cursor),
            "MultiPoint" => return self.collection(cursor, Kind::MultiPoint, "MultiPoint", "pointMember"),
            "MultiCurve" => return self.collection(cursor, Kind::MultiLineString, "MultiCurve", "curveMember"),
            "MultiSurface" => return self.collection(cursor, Kind::MultiPolygon, "MultiSurface", "surfaceMember"),
            "MultiGeometry" => return self.collection(cursor, Kind::GeometryCollection, "MultiGeometry", "geometryMember"),
            arc @ ("Arc" | "ArcString") => return self.arc_shape(cursor, arc),
            "CompositeCurve" => return self.compound_shape(cursor),
            "PolygonPatch" => {
                return self.rings(cursor, "PolygonPatch", false).map(|rings| Shape::simple(Kind::CurvePolygon, rings))
                    .map_err(|f: Fault| f.through(&at("ParseGmlPolygonPatchShape()")));
            }
            _ => {}
        }
        Err(Fault::new(format!("24129: The given XML instance is not valid because the top-level tag is {}. The top-level element of the input Geographic Markup Language (GML) must contain a Point, LineString, Polygon, MultiPoint, MultiGeometry, MultiCurve, MultiSurface, Arc, ArcString, CompositeCurve, PolygonPatch or FullGlobe (geography Data Type only) object.", name.name()),
            &[&at("ParseGmlGeometry()")]))
    }
}
