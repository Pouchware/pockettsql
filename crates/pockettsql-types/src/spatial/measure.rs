//! Lengths, areas and distances.
use super::topology::{bounds, circle, straight, turned, Relation, Space};
use super::{Ellipsoid, Figure, Path, Point, Spatial};
use std::f64::consts::{PI, TAU};

/// The places and the weights of a Gauss-Legendre sum with 10 terms.
const TERMS: [(f64, f64); 5] = [
    (0.148_874_338_981_631_2, 0.295_524_224_714_752_9),
    (0.433_395_394_129_247_2, 0.269_266_719_309_996_35),
    (0.679_409_568_299_024_4, 0.219_086_362_515_982_04),
    (0.865_063_366_688_984_5, 0.149_451_349_150_580_6),
    (0.973_906_528_517_171_7, 0.066_671_344_308_688_14),
];

fn integral(from: f64, to: f64, f: impl Fn(f64) -> f64) -> f64 {
    let pieces = ((to - from).abs() / 0.05).ceil().max(1.0);
    let half = (to - from) / pieces / 2.0;
    (0..pieces as usize).map(|i| {
        let center = from + half * (2.0 * i as f64 + 1.0);
        TERMS.iter().map(|(x, w)| w * (f(center - half * x) + f(center + half * x))).sum::<f64>() * half
    }).sum()
}

type Vector = [f64; 3];

/// An edge of a `geography`: a part of an ellipse around the center of the
/// earth, as a part of a circle on a sphere that is not flat.
struct Course {
    a: Vector,
    b: Vector,
    angle: f64,
    ellipsoid: Ellipsoid,
}

impl Course {
    fn new(from: &Point, to: &Point, ellipsoid: Ellipsoid) -> Self {
        let on_sphere = |p: &Point| {
            let lat = ((1.0 - ellipsoid.flattening()) * p.y.to_radians().tan()).atan();
            let across = if p.y.abs() == 90.0 { 0.0 } else { lat.cos() };
            let lon = p.x.to_radians();
            [across * lon.cos(), across * lon.sin(), lat.sin()]
        };
        let (a, b) = (on_sphere(from), on_sphere(to));
        let cross = [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]];
        let sine = cross.iter().map(|c| c * c).sum::<f64>().sqrt();
        let cosine: f64 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
        // The direction of the edge at its start.
        let side = if sine == 0.0 { [0.0; 3] } else {
            let n = cross.map(|c| c / sine);
            [n[1] * a[2] - n[2] * a[1], n[2] * a[0] - n[0] * a[2], n[0] * a[1] - n[1] * a[0]]
        };
        Self { a, b: side, angle: sine.atan2(cosine), ellipsoid }
    }

    fn at(&self, t: f64) -> (Vector, Vector) {
        let (s, c) = t.sin_cos();
        let mix = |x: f64, y: f64| [0, 1, 2].map(|i| self.a[i] * x + self.b[i] * y);
        (mix(c, s), mix(-s, c))
    }

    fn point(&self, t: f64) -> Point {
        let (p, _) = self.at(t);
        let lat = p[2].atan2((1.0 - self.ellipsoid.flattening()) * p[0].hypot(p[1]));
        Point::new(p[1].atan2(p[0]).to_degrees(), lat.to_degrees())
    }

    fn length(&self) -> f64 {
        let short = 1.0 - self.ellipsoid.flattening();
        self.ellipsoid.axis * integral(0.0, self.angle, |t| {
            let (_, d) = self.at(t);
            (d[0] * d[0] + d[1] * d[1] + (short * d[2]).powi(2)).sqrt()
        })
    }

    /// The change of the longitude, and the area between the edge and the
    /// equator on the ellipsoid.
    fn sweep(&self) -> (f64, f64) {
        let turn = |t: f64| {
            let (p, d) = self.at(t);
            let across = p[0] * p[0] + p[1] * p[1];
            if across == 0.0 { 0.0 } else { (p[0] * d[1] - p[1] * d[0]) / across }
        };
        let around = {
            let (p, _) = self.at(self.angle);
            (self.a[0] * p[1] - self.a[1] * p[0]).atan2(self.a[0] * p[0] + self.a[1] * p[1])
        };
        (around, integral(0.0, self.angle, |t| turn(t) * zone(self.at(t).0[2], &self.ellipsoid)))
    }
}

/// The area from the equator to a latitude, for one radian of longitude.
/// `sine` belongs to the latitude on the sphere that is not flat.
fn zone(sine: f64, ellipsoid: &Ellipsoid) -> f64 {
    let f = ellipsoid.flattening();
    let square = f * (2.0 - f) / (1.0 - f).powi(2);
    let (a, b) = (ellipsoid.axis, ellipsoid.axis * (1.0 - f));
    let k = square.sqrt() * sine;
    let part = if square == 0.0 { sine } else { (k * (1.0 + k * k).sqrt() + k.asinh()) / square.sqrt() / 2.0 };
    a * b * part
}

/// A measure of a figure of a `geography`. The error of lines in place of arcs
/// becomes four times smaller with twice the steps.
fn extrapolated(figure: &Figure, value: &Spatial, measure: impl Fn(&[Point]) -> f64) -> f64 {
    const STEPS: usize = 64;
    let space = Space::of(&[value]);
    let with = |steps| measure(&straight(figure, steps, &space));
    if figure.path == Path::Lines { with(1) } else { (4.0 * with(2 * STEPS) - with(STEPS)) / 3.0 }
}

fn planar_length(figure: &Figure) -> f64 {
    figure.edges().iter().map(|(a, middle, b)| match middle.and_then(|middle| circle(a, &middle, b)) {
        Some((_, radius, angle)) => radius * angle.abs(),
        None => match middle {
            Some(m) => (m.x - a.x).hypot(m.y - a.y) + (b.x - m.x).hypot(b.y - m.y),
            None => (b.x - a.x).hypot(b.y - a.y),
        },
    }).sum()
}

pub(super) fn length(value: &Spatial) -> f64 {
    let leaves = value.shape.leaves();
    let figures = leaves.iter().filter(|leaf| leaf.kind != super::Kind::Point).flat_map(|leaf| &leaf.figures);
    // The sum of no numbers is -0.
    let Some(ellipsoid) = ellipsoid(value) else { return figures.map(planar_length).sum::<f64>() + 0.0 };
    figures.map(|figure| extrapolated(figure, value, |points| {
        points.windows(2).map(|w| Course::new(&w[0], &w[1], ellipsoid).length()).sum()
    })).sum::<f64>() / ellipsoid.unit + 0.0
}

fn ellipsoid(value: &Spatial) -> Option<Ellipsoid> {
    if value.geography { super::reference_system(value.srid) } else { None }
}

/// The signed area in a ring: positive if the ring turns to the left.
fn planar_area(figure: &Figure) -> f64 {
    let ends: Vec<Point> = figure.edges().iter().enumerate()
        .flat_map(|(i, (a, _, b))| if i == 0 { vec![*a, *b] } else { vec![*b] }).collect();
    turned(&ends) + figure.edges().iter().filter_map(|(a, middle, b)| circle(a, middle.as_ref()?, b))
        .map(|(_, radius, angle)| radius * radius * (angle - angle.sin()) / 2.0).sum::<f64>()
}

pub(super) fn area(value: &Spatial) -> f64 {
    let leaves = value.shape.leaves();
    let surfaces = leaves.iter().filter(|leaf| leaf.kind.is_surface() && !leaf.figures.is_empty());
    let Some(ellipsoid) = ellipsoid(value) else {
        return surfaces.map(|leaf| {
            leaf.figures.iter().enumerate().map(|(i, ring)| planar_area(ring).abs() * if i == 0 { 1.0 } else { -1.0 }).sum::<f64>()
        }).sum::<f64>() + 0.0;
    };
    let whole = 2.0 * TAU * zone(1.0, &ellipsoid);
    if value.shape.kind == super::Kind::FullGlobe {
        return whole / ellipsoid.unit.powi(2);
    }
    // The area on the left of a ring, or on its right.
    let side = |ring: &Figure, left: bool| extrapolated(ring, value, |points| {
        let (around, swept) = points.windows(2).map(|w| Course::new(&w[0], &w[1], ellipsoid).sweep())
            .fold((0.0, 0.0), |sum, part| (sum.0 + part.0, sum.1 + part.1));
        let part = if left { -swept } else { swept };
        if around.abs() > PI { whole / 2.0 + part } else if part < 0.0 { whole + part } else { part }
    });
    surfaces.map(|leaf| leaf.figures.iter().enumerate().map(|(i, ring)| if i == 0 { side(ring, true) } else { -side(ring, false) }).sum::<f64>())
        .sum::<f64>() / ellipsoid.unit.powi(2) + 0.0
}

/// The points and the edges of a value, with arcs in many steps.
fn pieces(value: &Spatial) -> (Vec<Point>, Vec<(Point, Point)>) {
    let (mut points, mut edges) = (Vec::new(), Vec::new());
    let space = Space::of(&[value]);
    for figure in value.shape.figures() {
        let steps = if figure.path == Path::Lines { 1 } else { 256 };
        let own = straight(figure, steps, &space);
        edges.extend(own.windows(2).map(|w| (w[0], w[1])));
        points.extend(own);
    }
    (points, edges)
}

/// The nearest point of an edge of the plane.
fn nearest_on_line(p: &Point, a: &Point, b: &Point) -> Point {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let square = dx * dx + dy * dy;
    let t = if square == 0.0 { 0.0 } else { (((p.x - a.x) * dx + (p.y - a.y) * dy) / square).clamp(0.0, 1.0) };
    Point::new(a.x + t * dx, a.y + t * dy)
}

/// The nearest point of an edge on the earth: the best of a search.
fn nearest_on_course(p: &Point, a: &Point, b: &Point, ellipsoid: Ellipsoid) -> Point {
    let course = Course::new(a, b, ellipsoid);
    let away = |t: f64| Course::new(p, &course.point(t), ellipsoid).length();
    let (mut low, mut high) = (0.0, course.angle);
    for _ in 0..60 {
        let third = (high - low) / 3.0;
        if away(low + third) < away(high - third) { high -= third } else { low += third }
    }
    let inner = course.point((low + high) / 2.0);
    [*a, *b, inner].into_iter().min_by(|x, y| {
        Course::new(p, x, ellipsoid).length().total_cmp(&Course::new(p, y, ellipsoid).length())
    }).unwrap_or(*a)
}

/// The nearest points of two values and their distance. `None` if a value is
/// empty.
pub(super) fn nearest(a: &Spatial, b: &Spatial) -> Option<(f64, Point, Point)> {
    if a.shape.is_empty() || b.shape.is_empty() {
        return None;
    }
    let ((first, first_edges), (second, second_edges)) = (pieces(a), pieces(b));
    if Relation::new(a, b).intersects() {
        let common = super::topology::overlay(a, b, super::topology::Operation::Intersection);
        let p = common.points().first().or(first.first()).copied()?;
        return Some((0.0, p, p));
    }
    let ellipsoid = ellipsoid(a);
    let distance = |p: &Point, q: &Point| match ellipsoid {
        Some(ellipsoid) => Course::new(p, q, ellipsoid).length() / ellipsoid.unit,
        None => (q.x - p.x).hypot(q.y - p.y),
    };
    let on = |p: &Point, e: &(Point, Point)| match ellipsoid {
        Some(ellipsoid) => nearest_on_course(p, &e.0, &e.1, ellipsoid),
        None => nearest_on_line(p, &e.0, &e.1),
    };
    let mut best: Option<(f64, Point, Point)> = None;
    let mut offer = |p: Point, q: Point| {
        let d = distance(&p, &q);
        if best.is_none_or(|(least, ..)| d < least) {
            best = Some((d, p, q));
        }
    };
    for p in &first {
        second.iter().for_each(|q| offer(*p, *q));
        second_edges.iter().for_each(|e| offer(*p, on(p, e)));
    }
    for q in &second {
        first_edges.iter().for_each(|e| offer(on(q, e), *q));
    }
    best
}

/// The center of the area of a `geometry`.
pub(super) fn centroid(value: &Spatial) -> Option<Point> {
    if !(value.shape.kind.is_surface() || value.shape.kind == super::Kind::MultiPolygon) {
        return None;
    }
    let space = Space::of(&[value]);
    let ((low_x, low_y), _) = bounds(&value.shape.points())?;
    let (mut area, mut x, mut y) = (0.0, 0.0, 0.0);
    for leaf in value.shape.leaves().iter().filter(|leaf| leaf.kind.is_surface()) {
        for (i, ring) in leaf.figures.iter().enumerate() {
            let points = straight(ring, 256, &space);
            let sign = if (turned(&points) > 0.0) == (i == 0) { 1.0 } else { -1.0 };
            for w in points.windows(2) {
                let (ax, ay, bx, by) = (w[0].x - low_x, w[0].y - low_y, w[1].x - low_x, w[1].y - low_y);
                let part = sign * (ax * by - bx * ay);
                area += part;
                x += part * (ax + bx);
                y += part * (ay + by);
            }
        }
    }
    (area != 0.0).then(|| Point::new(low_x + x / area / 3.0, low_y + y / area / 3.0))
}
