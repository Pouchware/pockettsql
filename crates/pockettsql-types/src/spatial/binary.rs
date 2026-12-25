//! The bytes of a value in a table and on the wire (MS-SSCLRT).
use super::{check_geography_srid, Fault, Figure, Kind, Path, Point, Segment, Shape, Spatial};

const HAS_Z: u8 = 1;
const HAS_M: u8 = 2;
const VALID: u8 = 4;
const ONE_POINT: u8 = 8;
const ONE_LINE: u8 = 16;
const LARGE: u8 = 32;

fn is_second_version(value: &Spatial) -> bool {
    value.shape.has_curves() || value.geography && (!value.valid || value.large)
}

pub(super) fn write(value: &Spatial) -> Vec<u8> {
    let shape = &value.shape;
    let points = shape.points();
    let (z, m) = (points.iter().any(|p| p.z.is_some()), points.iter().any(|p| p.m.is_some()));
    let second = is_second_version(value);
    let one_point = shape.kind == Kind::Point && points.len() == 1;
    let one_line = shape.kind == Kind::LineString && points.len() == 2;
    let flags = [(z, HAS_Z), (m, HAS_M), (value.valid, VALID), (one_point, ONE_POINT), (one_line, ONE_LINE), (value.large, LARGE)]
        .into_iter().filter(|(set, _)| *set).map(|(_, flag)| flag).sum();
    let mut out = value.srid.to_le_bytes().to_vec();
    out.extend([if second { 2 } else { 1 }, flags]);
    let count = |n: usize| (n as u32).to_le_bytes();
    if !one_point && !one_line {
        out.extend(count(points.len()));
    }
    for p in &points {
        let (first, next) = if value.geography { (p.y, p.x) } else { (p.x, p.y) };
        out.extend(first.to_le_bytes());
        out.extend(next.to_le_bytes());
    }
    // A missing value is the NaN of .NET.
    let missing = f64::from_bits(0xFFF8_0000_0000_0000);
    if z {
        points.iter().for_each(|p| out.extend(p.z.unwrap_or(missing).to_le_bytes()));
    }
    if m {
        points.iter().for_each(|p| out.extend(p.m.unwrap_or(missing).to_le_bytes()));
    }
    if one_point || one_line {
        return out;
    }
    let (mut figures, mut shapes, mut segments) = (Vec::new(), Vec::new(), Vec::new());
    let mut table = Table { second, geography: value.geography, figures: &mut figures, shapes: &mut shapes, segments: &mut segments, points: 0 };
    table.add(shape, -1);
    out.extend(count(figures.len()));
    for (attribute, offset) in figures {
        out.push(attribute);
        out.extend(count(offset));
    }
    out.extend(count(shapes.len()));
    for (parent, figure, kind) in shapes {
        out.extend(parent.to_le_bytes());
        out.extend(figure.to_le_bytes());
        out.push(kind as u8);
    }
    if !segments.is_empty() {
        out.extend(count(segments.len()));
        out.extend(segments);
    }
    out
}

struct Table<'a> {
    second: bool,
    geography: bool,
    figures: &'a mut Vec<(u8, usize)>,
    shapes: &'a mut Vec<(i32, i32, Kind)>,
    segments: &'a mut Vec<u8>,
    points: usize,
}

impl Table<'_> {
    fn add(&mut self, shape: &Shape, parent: i32) {
        let index = self.shapes.len();
        let figure = if shape.is_empty() || shape.kind == Kind::FullGlobe { -1 } else { self.figures.len() as i32 };
        self.shapes.push((parent, figure, shape.kind));
        for (i, figure) in shape.figures.iter().enumerate() {
            let attribute = match (&figure.path, self.second) {
                (Path::Lines, true) => 1,
                (Path::Arcs, _) => 2,
                (Path::Compound(segments), _) => {
                    self.segments.extend(segments.iter().map(|s| *s as u8));
                    3
                }
                (Path::Lines, false) if shape.kind.is_surface() => if i == 0 { 2 } else { 0 },
                (Path::Lines, false) => 1,
            };
            self.figures.push((attribute, self.points));
            self.points += figure.points.len();
        }
        shape.parts.iter().for_each(|part| self.add(part, index as i32));
        let _ = self.geography;
    }
}

struct Input<'a>(&'a [u8]);

impl<'a> Input<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn byte(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn int(&mut self) -> Option<i32> {
        self.take(4)?.try_into().ok().map(i32::from_le_bytes)
    }

    fn double(&mut self) -> Option<f64> {
        self.take(8)?.try_into().ok().map(f64::from_le_bytes)
    }

    /// The number of elements of a list, if they fit.
    fn count(&mut self, size: usize) -> Option<usize> {
        usize::try_from(self.int()?).ok().filter(|n| n.checked_mul(size).is_some_and(|all| all <= self.0.len()))
    }
}

pub(super) fn read(geography: bool, bytes: &[u8]) -> Result<Option<Spatial>, Fault> {
    let damaged = || Fault::new("One of the identified items was in an invalid format.", &[]);
    let mut input = Input(bytes);
    let srid = input.int().ok_or_else(damaged)?;
    if srid == -1 {
        return Ok(None);
    }
    let version = input.byte().ok_or_else(damaged)?;
    if version > 2 {
        return Err(Fault::new(format!("24210: {} type with an unexpected version of {version} received; only versions up to 2 are accepted.",
            if geography { "Geography" } else { "Geometry" }), &[]));
    }
    let (shape, flags) = shape(geography, version, &mut input).ok_or_else(damaged)?;
    if geography {
        check_geography_srid(srid).map_err(|f| Fault::argument(f.message, &[]))?;
    }
    Ok(Some(Spatial { geography, srid, shape, valid: flags & VALID != 0, large: flags & LARGE != 0 }))
}

fn shape(geography: bool, version: u8, input: &mut Input<'_>) -> Option<(Shape, u8)> {
    let flags = input.byte()?;
    let count = if flags & ONE_POINT != 0 { 1 } else if flags & ONE_LINE != 0 { 2 } else { input.count(16)? };
    let mut points = Vec::with_capacity(count);
    for _ in 0..count {
        let (first, next) = (input.double()?, input.double()?);
        points.push(if geography { Point::new(next, first) } else { Point::new(first, next) });
    }
    if flags & HAS_Z != 0 {
        for p in &mut points {
            p.z = Some(input.double()?).filter(|z| !z.is_nan());
        }
    }
    if flags & HAS_M != 0 {
        for p in &mut points {
            p.m = Some(input.double()?).filter(|m| !m.is_nan());
        }
    }
    if flags & (ONE_POINT | ONE_LINE) != 0 {
        let kind = if flags & ONE_POINT != 0 { Kind::Point } else { Kind::LineString };
        return input.0.is_empty().then(|| (Shape::simple(kind, vec![Figure::lines(points)]), flags));
    }
    let figure_count = input.count(5)?;
    let figures = (0..figure_count).map(|_| Some((input.byte()?, usize::try_from(input.int()?).ok()?))).collect::<Option<Vec<_>>>()?;
    let shape_count = input.count(9)?;
    let shapes = (0..shape_count).map(|_| Some((input.int()?, input.int()?, Kind::from_code(input.byte()?)?))).collect::<Option<Vec<_>>>()?;
    let mut segments = Vec::new().into_iter();
    if version == 2 && figures.iter().any(|(attribute, _)| *attribute == 3) {
        let count = input.count(1)?;
        segments = input.take(count)?.iter().map(|code| match code {
            0 => Some(Segment::Line),
            1 => Some(Segment::Arc),
            2 => Some(Segment::FirstLine),
            3 => Some(Segment::FirstArc),
            _ => None,
        }).collect::<Option<Vec<_>>>()?.into_iter();
    }
    if !input.0.is_empty() {
        return None;
    }
    let mut read = Vec::with_capacity(figures.len());
    for (i, (attribute, start)) in figures.iter().enumerate() {
        let end = figures.get(i + 1).map_or(points.len(), |next| next.1);
        let own = points.get(*start..end).filter(|own| !own.is_empty())?.to_vec();
        let path = match (version, attribute) {
            (2, 2) => Path::Arcs,
            (2, 3) => {
                let (mut left, mut list) = (own.len() - 1, Vec::new());
                while left > 0 {
                    let segment = segments.next()?;
                    left = left.checked_sub(if segment.is_arc() { 2 } else { 1 })?;
                    list.push(segment);
                }
                Path::Compound(list)
            }
            _ => Path::Lines,
        };
        read.push(Figure { path, points: own });
    }
    let tree = tree(&shapes, &read, 0)?;
    (shapes.first()?.0 == -1 && tree.1 == shapes.len()).then_some((tree.0, flags))
}

/// The shape at an index, and the index after its parts.
fn tree(shapes: &[(i32, i32, Kind)], figures: &[Figure], index: usize) -> Option<(Shape, usize)> {
    let (_, figure, kind) = *shapes.get(index)?;
    let mut next = index + 1;
    if kind.is_collection() {
        let mut parts = Vec::new();
        while shapes.get(next).is_some_and(|s| s.0 == index as i32) {
            let (part, after) = tree(shapes, figures, next)?;
            parts.push(part);
            next = after;
        }
        return Some((Shape::collection(kind, parts), next));
    }
    if figure < 0 {
        return Some((Shape::empty(kind), next));
    }
    let start = figure as usize;
    let end = shapes[next..].iter().find(|s| s.1 >= 0).map_or(figures.len(), |s| s.1 as usize);
    let own = figures.get(start..end)?.to_vec();
    if own.is_empty() || !kind.is_surface() && own.len() != 1 {
        return None;
    }
    Some((Shape::simple(kind, own), next))
}
