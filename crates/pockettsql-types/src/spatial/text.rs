//! Well-known text of a value.
use super::{Figure, Kind, Path, Point, Segment, Shape};

/// A number as the .NET Framework writes it: 15 digits if they give the same
/// value, else 17.
pub fn number(value: f64) -> String {
    if value == 0.0 {
        return "0".into();
    }
    let digits = |precision: usize| format!("{value:.*e}", precision - 1);
    let mut precision = 15;
    let mut text = digits(precision);
    if text.parse::<f64>() != Ok(value) {
        precision = 17;
        text = digits(precision);
    }
    let (mantissa, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (sign, mantissa) = mantissa.strip_prefix('-').map_or(("", mantissa), |m| ("-", m));
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0');
    if exponent < -4 || exponent >= precision as i32 {
        let (first, rest) = digits.split_at(1);
        let point = if rest.is_empty() { "" } else { "." };
        return format!("{sign}{first}{point}{rest}E{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs());
    }
    if exponent < 0 {
        return format!("{sign}0.{}{digits}", "0".repeat((-exponent - 1) as usize));
    }
    let whole = exponent as usize + 1;
    if digits.len() <= whole {
        return format!("{sign}{digits}{}", "0".repeat(whole - digits.len()));
    }
    format!("{sign}{}.{}", &digits[..whole], &digits[whole..])
}

fn point(p: &Point, all: bool) -> String {
    let mut text = format!("{} {}", number(p.x), number(p.y));
    if all && (p.z.is_some() || p.m.is_some()) {
        text.push(' ');
        text.push_str(&p.z.map_or("NULL".into(), number));
        if let Some(m) = p.m {
            text.push(' ');
            text.push_str(&number(m));
        }
    }
    text
}

fn points(points: &[Point], all: bool) -> String {
    format!("({})", points.iter().map(|p| point(p, all)).collect::<Vec<_>>().join(", "))
}

/// The parts of a compound curve: whether the part has arcs, and its points.
pub(super) fn parts<'a>(figure: &'a Figure, segments: &[Segment]) -> Vec<(bool, &'a [Point])> {
    let mut parts: Vec<(bool, usize, usize)> = Vec::new();
    let mut at = 0;
    for segment in segments {
        let end = at + if segment.is_arc() { 2 } else { 1 };
        match parts.last_mut() {
            Some(part) if matches!(segment, Segment::Line | Segment::Arc) => part.2 = end,
            _ => parts.push((segment.is_arc(), at, end)),
        }
        at = end;
    }
    parts.into_iter().filter_map(|(arc, from, to)| Some((arc, figure.points.get(from..=to)?))).collect()
}

/// A curve in a polygon or a compound curve, where lines have no name.
fn ring(figure: &Figure, all: bool) -> String {
    match &figure.path {
        Path::Lines => points(&figure.points, all),
        Path::Arcs => format!("CIRCULARSTRING {}", points(&figure.points, all)),
        Path::Compound(_) => format!("COMPOUNDCURVE {}", body(figure, all)),
    }
}

fn body(figure: &Figure, all: bool) -> String {
    let Path::Compound(segments) = &figure.path else { return points(&figure.points, all) };
    let list: Vec<String> = parts(figure, segments).into_iter()
        .map(|(arc, part)| format!("{}{}", if arc { "CIRCULARSTRING " } else { "" }, points(part, all))).collect();
    format!("({})", list.join(", "))
}

/// The text of a shape after its name.
fn content(shape: &Shape, all: bool) -> String {
    if shape.figures.is_empty() && shape.parts.is_empty() {
        return "EMPTY".into();
    }
    let list: Vec<String> = match shape.kind {
        Kind::Polygon | Kind::CurvePolygon => shape.figures.iter().map(|figure| ring(figure, all)).collect(),
        Kind::GeometryCollection => shape.parts.iter().map(|part| self::shape(part, all)).collect(),
        kind if kind.is_collection() => shape.parts.iter().map(|part| content(part, all)).collect(),
        _ => return body(&shape.figures[0], all),
    };
    format!("({})", list.join(", "))
}

pub(super) fn shape(shape: &Shape, all: bool) -> String {
    let name = shape.kind.name().to_ascii_uppercase();
    if shape.kind == Kind::FullGlobe { name } else { format!("{name} {}", content(shape, all)) }
}
