//! Well-known binary.
use super::{check_geography_srid, check_geometry_srid, wkt, Fault, Figure, Kind, Path, Point, Segment, Shape};
use super::text::parts;

pub(super) fn write(shape: &Shape, all: bool) -> Vec<u8> {
    let points = shape.points();
    let (z, m) = (all && points.iter().any(|p| p.z.is_some()), all && points.iter().any(|p| p.m.is_some()));
    let mut out = Vec::new();
    write_shape(&mut out, shape, z, m);
    out
}

fn head(out: &mut Vec<u8>, kind: Kind, z: bool, m: bool) {
    out.push(1);
    out.extend((kind as u32 + 1000 * u32::from(z) + 2000 * u32::from(m)).to_le_bytes());
}

fn count(out: &mut Vec<u8>, n: usize) {
    out.extend((n as u32).to_le_bytes());
}

fn write_point(out: &mut Vec<u8>, p: &Point, z: bool, m: bool) {
    let missing = f64::from_bits(0xFFF8_0000_0000_0000);
    out.extend(p.x.to_le_bytes());
    out.extend(p.y.to_le_bytes());
    if z {
        out.extend(p.z.unwrap_or(missing).to_le_bytes());
    }
    if m {
        out.extend(p.m.unwrap_or(missing).to_le_bytes());
    }
}

fn write_points(out: &mut Vec<u8>, points: &[Point], z: bool, m: bool) {
    count(out, points.len());
    points.iter().for_each(|p| write_point(out, p, z, m));
}

fn write_figure(out: &mut Vec<u8>, figure: &Figure, z: bool, m: bool) {
    match &figure.path {
        Path::Compound(segments) => {
            let list = parts(figure, segments);
            count(out, list.len());
            for (arc, points) in list {
                head(out, if arc { Kind::CircularString } else { Kind::LineString }, z, m);
                write_points(out, points, z, m);
            }
        }
        _ => write_points(out, &figure.points, z, m),
    }
}

fn write_shape(out: &mut Vec<u8>, shape: &Shape, z: bool, m: bool) {
    // An empty point has no code of its own.
    let kind = if shape.kind == Kind::Point && shape.is_empty() { Kind::MultiPoint } else { shape.kind };
    head(out, if kind == Kind::FullGlobe { Kind::FullGlobe } else { kind }, z, m);
    match kind {
        Kind::FullGlobe => {}
        Kind::Point => write_point(out, &shape.figures[0].points[0], z, m),
        Kind::Polygon => {
            count(out, shape.figures.len());
            shape.figures.iter().for_each(|ring| write_points(out, &ring.points, z, m));
        }
        Kind::CurvePolygon => {
            count(out, shape.figures.len());
            for ring in &shape.figures {
                head(out, match ring.path {
                    Path::Lines => Kind::LineString,
                    Path::Arcs => Kind::CircularString,
                    Path::Compound(_) => Kind::CompoundCurve,
                }, z, m);
                write_figure(out, ring, z, m);
            }
        }
        kind if kind.is_curve() => match shape.figures.first() {
            Some(figure) => write_figure(out, figure, z, m),
            None => count(out, 0),
        },
        _ => {
            count(out, shape.parts.len());
            shape.parts.iter().for_each(|part| write_shape(out, part, z, m));
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    geography: bool,
    little: bool,
}

const READ_BYTES: &str = "WellKnownBinaryReader.ReadBytes(Int32 n, ByteOrder byteOrder)";
const READ_HEADER: &str = "WellKnownBinaryReader.ReadHeader(OpenGisType geoTypeExpected, Boolean& readZ, Boolean& readM)";
const INVALID: &str = "24115: The well-known binary (WKB) input is not valid.";

pub(super) fn read(geography: bool, kind: Option<Kind>, bytes: &[u8], srid: i32) -> Result<Shape, Fault> {
    if bytes.is_empty() {
        return Err(Fault::new(INVALID, &["WellKnownBinaryReader..ctor(SqlBytes bytes, GeoDataSink sink)"]));
    }
    const READ: &str = "WellKnownBinaryReader.Read(OpenGisType type, Int32 srid)";
    if geography { check_geography_srid(srid) } else { check_geometry_srid(srid).map_err(|f| f.through(READ)) }?;
    let mut reader = Reader { bytes, geography, little: true };
    let shape = reader.shape(kind).map_err(|f| f.through("WellKnownBinaryReader.ParseWkb(OpenGisType type)").through(READ))?;
    if !reader.bytes.is_empty() {
        return Err(Fault::new(INVALID, &[READ]));
    }
    Ok(shape)
}

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], Fault> {
        let Some((head, rest)) = self.bytes.split_first_chunk::<N>() else {
            return Err(Fault::new(wkt::END, &[READ_BYTES]));
        };
        self.bytes = rest;
        let mut head = *head;
        if !self.little {
            head.reverse();
        }
        Ok(head)
    }

    fn int(&mut self, method: &str) -> Result<u32, Fault> {
        self.take().map(u32::from_le_bytes).map_err(|f| f.through(method))
    }

    fn count(&mut self) -> Result<usize, Fault> {
        self.int("WellKnownBinaryReader.ReadUInt32()").map(|n| n as usize)
    }

    fn head(&mut self, expected: Option<Kind>) -> Result<(Kind, bool, bool), Fault> {
        const READ_TYPE: &str = "WellKnownBinaryReader.ReadType(ByteOrder byteOrder, Boolean& readZ, Boolean& readM)";
        self.little = true;
        let order = self.take::<1>().map_err(|f| f.through("WellKnownBinaryReader.ReadByteOrder()"))?[0];
        if order > 1 {
            return Err(Fault::new(INVALID, &["WellKnownBinaryReader.ReadByteOrder()"]));
        }
        self.little = order == 1;
        let code = self.int(READ_TYPE)?;
        let (z, m) = match code / 1000 {
            0 => (false, false),
            1 => (true, false),
            2 => (false, true),
            3 => (true, true),
            _ => return Err(Fault::new(INVALID, &[READ_TYPE])),
        };
        let kind = u8::try_from(code % 1000).ok().and_then(Kind::from_code)
            .filter(|kind| *kind != Kind::FullGlobe || self.geography)
            .ok_or_else(|| Fault::new(INVALID, &[READ_TYPE]))?;
        if expected.is_some_and(|expected| expected != kind) {
            return Err(Fault::new(INVALID, &[READ_HEADER]));
        }
        Ok((kind, z, m))
    }

    fn point(&mut self, z: bool, m: bool) -> Result<Point, Fault> {
        let mut next = || self.take().map(f64::from_le_bytes).map_err(|f| f.through("WellKnownBinaryReader.ReadDouble()"));
        let point = Point {
            x: next()?,
            y: next()?,
            z: if z { Some(next()?).filter(|v| !v.is_nan()) } else { None },
            m: if m { Some(next()?).filter(|v| !v.is_nan()) } else { None },
        };
        wkt::check_coordinates(self.geography, &point)?;
        Ok(point)
    }

    fn points(&mut self, z: bool, m: bool) -> Result<Vec<Point>, Fault> {
        (0..self.count()?).map(|_| self.point(z, m)).collect()
    }

    fn curve(&mut self, kind: Kind, z: bool, m: bool, ring: Option<usize>) -> Result<Option<Figure>, Fault> {
        let figure = if kind == Kind::CompoundCurve {
            let (mut points, mut segments) = (Vec::<Point>::new(), Vec::new());
            for _ in 0..self.count()? {
                let (part, z, m) = self.head(None)?;
                if !matches!(part, Kind::LineString | Kind::CircularString) {
                    return Err(Fault::new(INVALID, &[READ_HEADER]));
                }
                let own = self.points(z, m)?;
                let arc = part == Kind::CircularString;
                if points.last().is_some_and(|last| Some(last) != own.first()) {
                    return Err(Fault::new("24134: Sequential parts of a compound curve must have one common endpoint. Add a common endpoint. All coordinates, including optional Z and M, must be equal.", &[]));
                }
                let edges = if arc { own.len() / 2 } else { own.len().saturating_sub(1) };
                segments.extend(Segment::run(arc, edges));
                points.extend(own.into_iter().skip(usize::from(!points.is_empty())));
            }
            Figure { path: Path::Compound(segments), points }
        } else {
            Figure { path: if kind == Kind::CircularString { Path::Arcs } else { Path::Lines }, points: self.points(z, m)? }
        };
        if figure.points.is_empty() && ring.is_none() {
            return Ok(None);
        }
        match ring {
            Some(ring) => wkt::check_ring(self.geography, ring, &figure.points)?,
            None if kind == Kind::CircularString => wkt::check_arc(&figure.points)?,
            None => wkt::check_line(&figure.points)?,
        }
        Ok(Some(figure))
    }

    fn shape(&mut self, expected: Option<Kind>) -> Result<Shape, Fault> {
        let (kind, z, m) = self.head(expected)?;
        Ok(match kind {
            Kind::Point => Shape::point(self.point(z, m)?),
            Kind::FullGlobe => Shape::empty(kind),
            Kind::Polygon | Kind::CurvePolygon => {
                let mut rings = Vec::new();
                for i in 0..self.count()? {
                    let (path, z, m) = if kind == Kind::Polygon { (Kind::LineString, z, m) } else { self.head(None)? };
                    rings.extend(self.curve(path, z, m, Some(i))?);
                }
                Shape::simple(kind, rings)
            }
            kind if kind.is_curve() => Shape::simple(kind, self.curve(kind, z, m, None)?.into_iter().collect()),
            _ => {
                let parts = (0..self.count()?).map(|_| self.shape(kind.element())).collect::<Result<Vec<_>, _>>()?;
                Shape::collection(kind, parts)
            }
        })
    }
}
