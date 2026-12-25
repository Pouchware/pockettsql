//! Points, lines and areas of two values in one arrangement of edges.
//!
//! A point is a vector: (x, y, 1) in the plane, and a direction from the center
//! of the earth for `geography`. An edge is a part of the plane through its two
//! ends and the origin, so both types have the same formulas.
use super::{Figure, Kind, Path, Point, Shape, Spatial};

pub(super) type Vector = [f64; 3];

/// Points that are closer are the same point. The unit is the size of the
/// arrangement, or the radius of the earth.
const NEAR: f64 = 1e-14;

fn cross(a: Vector, b: Vector) -> Vector {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn add(a: Vector, b: Vector) -> Vector {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

fn scale(a: Vector, by: f64) -> Vector {
    [a[0] * by, a[1] * by, a[2] * by]
}

fn unit(a: Vector) -> Vector {
    let length = dot(a, a).sqrt();
    if length == 0.0 { a } else { scale(a, 1.0 / length) }
}

fn gap(a: Vector, b: Vector) -> f64 {
    let d = add(a, scale(b, -1.0));
    dot(d, d).sqrt()
}

/// How coordinates become vectors.
#[derive(Clone, Copy, Debug)]
pub(super) struct Space {
    geography: bool,
    center: (f64, f64),
    size: f64,
    /// The square of the ratio of the axes.
    flat: f64,
}

impl Space {
    pub(super) fn of(values: &[&Spatial]) -> Self {
        let geography = values.first().is_some_and(|v| v.geography);
        let flat = values.first().and_then(|v| super::reference_system(v.srid)).map_or(1.0, |system| (1.0 - system.flattening()).powi(2));
        let points: Vec<Point> = values.iter().flat_map(|v| v.shape.points()).collect();
        let (low, high) = bounds(&points).unwrap_or(((0.0, 0.0), (1.0, 1.0)));
        let size = (high.0 - low.0).max(high.1 - low.1);
        Self {
            geography,
            center: (low.0 + (high.0 - low.0) / 2.0, low.1 + (high.1 - low.1) / 2.0),
            size: if size > 0.0 && size.is_finite() { size } else { 1.0 },
            flat,
        }
    }

    pub(super) fn vector(&self, p: (f64, f64)) -> Vector {
        if !self.geography {
            return [(p.0 - self.center.0) / self.size, (p.1 - self.center.1) / self.size, 1.0];
        }
        let (lon, lat) = (p.0.to_radians(), p.1.to_radians());
        // A pole has one direction.
        let across = if p.1.abs() == 90.0 { 0.0 } else { lat.cos() };
        unit([across * lon.cos(), across * lon.sin(), lat.sin() * self.flat])
    }

    pub(super) fn point(&self, v: Vector) -> Point {
        if !self.geography {
            return Point::new(v[0] / v[2] * self.size + self.center.0, v[1] / v[2] * self.size + self.center.1);
        }
        let lat = v[2].atan2(self.flat * v[0].hypot(v[1])).to_degrees();
        Point::new(v[1].atan2(v[0]).to_degrees(), lat)
    }

    /// The place of a point in the order of the parts of a result: across, and
    /// down from the top. A `geography` is seen from the side of 90 degrees east.
    fn sweep(&self, p: &Point) -> (f64, f64) {
        if !self.geography {
            return p.at();
        }
        let v = self.vector(p.at());
        ((v[2] * 1e12).round(), (v[1] * 1e12).round())
    }

    fn norm(&self, v: Vector) -> Vector {
        if self.geography { unit(v) } else { scale(v, 1.0 / v[2]) }
    }

    fn middle(&self, a: Vector, b: Vector) -> Vector {
        self.norm(add(a, b))
    }
}

pub(super) fn bounds(points: &[Point]) -> Option<((f64, f64), (f64, f64))> {
    let first = points.first()?;
    Some(points.iter().fold((first.at(), first.at()), |(low, high), p| {
        ((low.0.min(p.x), low.1.min(p.y)), (high.0.max(p.x), high.1.max(p.y)))
    }))
}

/// A part of a plane through the origin.
#[derive(Clone, Copy, Debug)]
pub(super) struct Edge {
    a: Vector,
    b: Vector,
    normal: Vector,
}

impl Edge {
    pub(super) fn new(a: Vector, b: Vector) -> Self {
        Self { a, b, normal: unit(cross(a, b)) }
    }

    /// Whether a point of the plane of the edge is between its ends.
    fn between(&self, p: Vector) -> bool {
        dot(cross(self.a, p), self.normal) >= -NEAR && dot(cross(p, self.b), self.normal) >= -NEAR
            && dot(p, add(self.a, self.b)) > 0.0
    }

    fn holds(&self, p: Vector) -> bool {
        gap(p, self.a) <= NEAR || gap(p, self.b) <= NEAR || dot(self.normal, p).abs() <= NEAR && self.between(p)
    }

    /// The points where two edges meet. Edges on one line meet in their ends.
    fn meet(&self, other: &Edge, space: &Space) -> Vec<Vector> {
        let mut found: Vec<Vector> = Vec::new();
        for (edge, p) in [(self, other.a), (self, other.b), (other, self.a), (other, self.b)] {
            if edge.holds(p) && !found.iter().any(|q| gap(*q, p) <= NEAR) {
                found.push(p);
            }
        }
        if found.is_empty() {
            let side = |edge: &Edge, p| dot(edge.normal, p) > 0.0;
            if side(self, other.a) != side(self, other.b) && side(other, self.a) != side(other, self.b) {
                let mut p = cross(self.normal, other.normal);
                if dot(p, add(self.a, self.b)) < 0.0 {
                    p = scale(p, -1.0);
                }
                let p = space.norm(p);
                if self.between(p) && other.between(p) {
                    found.push(p);
                }
            }
        }
        found
    }
}

/// The points of a figure with lines in place of its arcs.
pub(super) fn straight(figure: &Figure, steps: usize, space: &Space) -> Vec<Point> {
    if figure.path == Path::Lines {
        return figure.points.clone();
    }
    let mut points: Vec<Point> = figure.points.first().copied().into_iter().collect();
    for (a, middle, b) in figure.edges() {
        if let Some(middle) = middle {
            points.extend(if space.geography { round_points(&a, &middle, &b, steps, space) } else { arc_points(&a, &middle, &b, steps) });
        }
        points.push(b);
    }
    points
}

/// The center and the radius of the circle of an arc, and its signed angle.
/// `None` is a line.
pub(super) fn circle(a: &Point, middle: &Point, b: &Point) -> Option<((f64, f64), f64, f64)> {
    use std::f64::consts::TAU;
    let (ux, uy, vx, vy) = (middle.x - a.x, middle.y - a.y, b.x - a.x, b.y - a.y);
    if vx == 0.0 && vy == 0.0 {
        // The middle is the other side of a full circle.
        let center = (a.x + ux / 2.0, a.y + uy / 2.0);
        return Some((center, ux.hypot(uy) / 2.0, TAU));
    }
    let d = 2.0 * (ux * vy - uy * vx);
    if d.abs() <= 1e-15 * (ux.hypot(uy) * vx.hypot(vy)) {
        return None;
    }
    let (u, v) = (ux * ux + uy * uy, vx * vx + vy * vy);
    let (cx, cy) = ((vy * u - uy * v) / d, (ux * v - vx * u) / d);
    let from = (-cy).atan2(-cx);
    let to = (vy - cy).atan2(vx - cx);
    let mut angle = to - from;
    if d > 0.0 && angle <= 0.0 {
        angle += TAU;
    } else if d < 0.0 && angle >= 0.0 {
        angle -= TAU;
    }
    Some(((a.x + cx, a.y + cy), cx.hypot(cy), angle))
}

/// The points between the ends of an arc.
fn arc_points(a: &Point, middle: &Point, b: &Point, steps: usize) -> Vec<Point> {
    let Some((center, radius, angle)) = circle(a, middle, b) else { return vec![*middle] };
    let from = (a.y - center.1).atan2(a.x - center.0);
    (1..steps).map(|i| {
        let at = from + angle * i as f64 / steps as f64;
        Point::new(center.0 + radius * at.cos(), center.1 + radius * at.sin())
    }).collect()
}

/// The arc through three points on the earth is a circle around an axis.
fn round_points(a: &Point, middle: &Point, b: &Point, steps: usize, space: &Space) -> Vec<Point> {
    use std::f64::consts::TAU;
    let (p, q, r) = (space.vector(a.at()), space.vector(middle.at()), space.vector(b.at()));
    let away = |x: Vector, y: Vector| add(x, scale(y, -1.0));
    let mut axis = cross(away(q, p), away(r, q));
    if gap(p, r) <= NEAR {
        // The middle is the other side of a full circle.
        axis = add(p, q);
    }
    if dot(axis, axis).sqrt() <= 1e-15 {
        return vec![*middle];
    }
    let axis = unit(axis);
    let center = scale(axis, dot(axis, p));
    let (east, radius) = (away(p, center), gap(p, center));
    let north = cross(axis, east);
    let angle = |v: Vector| dot(away(v, center), north).atan2(dot(away(v, center), east)).rem_euclid(TAU);
    let whole = if gap(p, r) <= NEAR { TAU } else { angle(r) };
    if radius <= NEAR {
        return vec![*middle];
    }
    (1..steps).map(|i| {
        let at = whole * i as f64 / steps as f64;
        space.point(unit(add(center, add(scale(east, at.cos()), scale(north, at.sin())))))
    }).collect()
}

/// The steps of an arc in the relations between two values.
const STEPS: usize = 64;

/// One polygon. The inside is on the left of its edges.
struct Area {
    edges: Vec<Edge>,
    full: bool,
}

impl Area {
    /// Whether a point that is not on the border is inside.
    fn contains(&self, p: Vector, space: &Space) -> bool {
        if self.full {
            return true;
        }
        let mut last = false;
        for target in &self.edges {
            let line = Edge::new(p, space.middle(target.a, target.b));
            if dot(cross(p, line.b), cross(p, line.b)).sqrt() <= NEAR {
                continue;
            }
            let mut nearest: Option<(f64, &Edge, bool)> = None;
            for edge in &self.edges {
                for q in line.meet(edge, space) {
                    let (far, clean) = (gap(p, q), gap(q, edge.a) > 1e-9 && gap(q, edge.b) > 1e-9);
                    if nearest.is_none_or(|(least, ..)| far < least) {
                        nearest = Some((far, edge, clean));
                    }
                }
            }
            if let Some((_, edge, clean)) = nearest {
                last = dot(edge.normal, p) > 0.0;
                if clean && dot(edge.normal, p).abs() > NEAR {
                    return last;
                }
            }
        }
        last
    }
}

/// The parts of one value as vectors.
pub(super) struct Operand {
    areas: Vec<Area>,
    lines: Vec<Edge>,
    /// The ends of lines that belong to the border.
    ends: Vec<Vector>,
    points: Vec<Vector>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Inside,
    Border,
    Outside,
}

pub(super) fn turned(points: &[Point]) -> f64 {
    points.windows(2).map(|w| {
        let o = points[0];
        (w[0].x - o.x) * (w[1].y - o.y) - (w[1].x - o.x) * (w[0].y - o.y)
    }).sum::<f64>() / 2.0
}

impl Operand {
    pub(super) fn new(shape: &Shape, space: &Space) -> Self {
        let mut operand = Self { areas: Vec::new(), lines: Vec::new(), ends: Vec::new(), points: Vec::new() };
        for leaf in shape.leaves() {
            if leaf.kind == Kind::FullGlobe {
                operand.areas.push(Area { edges: Vec::new(), full: true });
            } else if leaf.kind == Kind::Point {
                operand.points.extend(leaf.points().iter().map(|p| space.vector(p.at())));
            } else if leaf.kind.is_surface() {
                if leaf.figures.is_empty() {
                    continue;
                }
                let mut edges = Vec::new();
                for (i, figure) in leaf.figures.iter().enumerate() {
                    let mut points = straight(figure, STEPS, space);
                    if !space.geography && (turned(&points) > 0.0) != (i == 0) {
                        points.reverse();
                    }
                    edges.extend(chain(&points, space));
                }
                operand.areas.push(Area { edges, full: false });
            } else {
                for figure in &leaf.figures {
                    let points = straight(figure, STEPS, space);
                    let edges = chain(&points, space);
                    if let (Some(first), Some(last)) = (edges.first(), edges.last()) {
                        for end in [first.a, last.b] {
                            match operand.ends.iter().position(|e| gap(*e, end) <= NEAR) {
                                Some(twice) => { operand.ends.swap_remove(twice); }
                                None => operand.ends.push(end),
                            }
                        }
                    }
                    operand.lines.extend(edges);
                }
            }
        }
        operand
    }

    fn edges(&self) -> impl Iterator<Item = &Edge> {
        self.areas.iter().flat_map(|area| &area.edges).chain(&self.lines)
    }

    /// Whether the left and the right side of an edge are inside an area. No
    /// other edge crosses the edge.
    fn sides(&self, edge: &Edge, space: &Space) -> (bool, bool) {
        let middle = space.middle(edge.a, edge.b);
        let mut sides = (false, false);
        for area in &self.areas {
            let mut on = (false, false);
            for border in area.edges.iter().filter(|border| border.holds(middle)) {
                if dot(border.normal, edge.normal) > 0.0 { on.0 = true } else { on.1 = true }
            }
            if on == (false, false) {
                let inside = area.contains(middle, space);
                on = (inside, inside);
            }
            sides = (sides.0 || on.0, sides.1 || on.1);
        }
        sides
    }

    /// The place of a point.
    fn place(&self, p: Vector, space: &Space) -> Place {
        let mut place = Place::Outside;
        let (mut border, mut inside) = (0, false);
        for area in &self.areas {
            if area.edges.iter().any(|edge| edge.holds(p)) {
                border += 1;
            } else if area.contains(p, space) {
                inside = true;
            }
        }
        if border > 0 {
            place = Place::Border;
        }
        if self.lines.iter().any(|edge| edge.holds(p)) {
            if self.ends.iter().any(|end| gap(*end, p) <= NEAR) {
                place = Place::Border;
            } else {
                inside = true;
            }
        }
        if inside || self.points.iter().any(|q| gap(*q, p) <= NEAR) { Place::Inside } else { place }
    }

    /// The place of the middle of an edge that no other edge crosses.
    fn edge_place(&self, edge: &Edge, space: &Space) -> Place {
        let middle = space.middle(edge.a, edge.b);
        match self.sides(edge, space) {
            (true, true) => Place::Inside,
            _ if self.lines.iter().any(|line| line.holds(middle)) => Place::Inside,
            (false, false) => Place::Outside,
            _ => Place::Border,
        }
    }
}

fn chain(points: &[Point], space: &Space) -> Vec<Edge> {
    let vectors: Vec<Vector> = points.iter().map(|p| space.vector(p.at())).collect();
    vectors.windows(2).filter(|w| gap(w[0], w[1]) > NEAR).map(|w| Edge::new(w[0], w[1])).collect()
}

/// All edges of two operands, cut where they meet.
struct Arrangement {
    nodes: Vec<Vector>,
    edges: Vec<(usize, usize)>,
}

impl Arrangement {
    fn new(operands: &[&Operand], space: &Space) -> Self {
        let all: Vec<&Edge> = operands.iter().flat_map(|o| o.edges()).collect();
        let mut arrangement = Self { nodes: Vec::new(), edges: Vec::new() };
        let mut cuts: Vec<Vec<Vector>> = all.iter().map(|e| vec![e.a, e.b]).collect();
        let points: Vec<Vector> = operands.iter().flat_map(|o| o.points.iter().copied()).collect();
        for (i, edge) in all.iter().enumerate() {
            for (j, other) in all.iter().enumerate().skip(i + 1) {
                for p in edge.meet(other, space) {
                    cuts[i].push(p);
                    cuts[j].push(p);
                }
            }
            cuts[i].extend(points.iter().filter(|p| edge.holds(**p)));
        }
        // The ends of the edges come first: they keep their coordinates.
        for edge in &all {
            arrangement.node(edge.a);
            arrangement.node(edge.b);
        }
        points.iter().for_each(|p| { arrangement.node(*p); });
        for (edge, mut cuts) in all.iter().zip(cuts) {
            cuts.sort_by(|p, q| gap(*p, edge.a).total_cmp(&gap(*q, edge.a)));
            let nodes: Vec<usize> = cuts.into_iter().map(|p| arrangement.node(p)).collect();
            for w in nodes.windows(2).filter(|w| w[0] != w[1]) {
                let pair = (w[0].min(w[1]), w[0].max(w[1]));
                if !arrangement.edges.contains(&pair) {
                    arrangement.edges.push(pair);
                }
            }
        }
        arrangement
    }

    fn node(&mut self, p: Vector) -> usize {
        self.nodes.iter().position(|q| gap(*q, p) <= 4.0 * NEAR).unwrap_or_else(|| {
            self.nodes.push(p);
            self.nodes.len() - 1
        })
    }

    fn edge(&self, (a, b): (usize, usize)) -> Edge {
        Edge::new(self.nodes[a], self.nodes[b])
    }
}

/// The matrix of the dimensions of the common parts: the inside, the border
/// and the outside of the first value against those of the second.
#[derive(Clone, Copy, Debug)]
pub struct Relation {
    pub cells: [[i8; 3]; 3],
}

impl Relation {
    pub fn new(a: &Spatial, b: &Spatial) -> Self {
        let space = Space::of(&[a, b]);
        let (first, second) = (Operand::new(&a.shape, &space), Operand::new(&b.shape, &space));
        let arrangement = Arrangement::new(&[&first, &second], &space);
        let mut cells = [[-1; 3]; 3];
        cells[2][2] = 2;
        let mut found = |x: Place, y: Place, dimension: i8| {
            let cell = &mut cells[x as usize][y as usize];
            *cell = (*cell).max(dimension);
        };
        for pair in &arrangement.edges {
            let edge = arrangement.edge(*pair);
            found(first.edge_place(&edge, &space), second.edge_place(&edge, &space), 1);
            let (x, y) = (first.sides(&edge, &space), second.sides(&edge, &space));
            let place = |inside| if inside { Place::Inside } else { Place::Outside };
            found(place(x.0), place(y.0), 2);
            found(place(x.1), place(y.1), 2);
        }
        for node in &arrangement.nodes {
            found(first.place(*node, &space), second.place(*node, &space), 0);
        }
        if arrangement.edges.is_empty() {
            let full = |o: &Operand| if o.areas.iter().any(|area| area.full) { Place::Inside } else { Place::Outside };
            found(full(&first), full(&second), 2);
        }
        Self { cells }
    }

    pub fn intersects(&self) -> bool {
        self.cells[0][0] >= 0 || self.cells[0][1] >= 0 || self.cells[1][0] >= 0 || self.cells[1][1] >= 0
    }

    pub fn contains(&self) -> bool {
        self.cells[0][0] >= 0 && self.cells[2][0] < 0 && self.cells[2][1] < 0
    }

    pub fn within(&self) -> bool {
        self.cells[0][0] >= 0 && self.cells[0][2] < 0 && self.cells[1][2] < 0
    }

    pub fn equals(&self) -> bool {
        [self.cells[0][2], self.cells[1][2], self.cells[2][0], self.cells[2][1]].iter().all(|cell| *cell < 0)
    }

    pub fn touches(&self) -> bool {
        self.cells[0][0] < 0 && self.intersects()
    }

    pub fn overlaps(&self, a: i64, b: i64) -> bool {
        a == b && i64::from(self.cells[0][0]) == a && self.cells[0][2] >= 0 && self.cells[2][0] >= 0
    }

    pub fn crosses(&self, a: i64, b: i64) -> bool {
        match a.cmp(&b) {
            std::cmp::Ordering::Less => self.cells[0][0] >= 0 && self.cells[0][2] >= 0,
            std::cmp::Ordering::Greater => false,
            std::cmp::Ordering::Equal => a == 1 && self.cells[0][0] == 0,
        }
    }

    /// `STRelate` with a pattern of nine signs.
    pub fn matches(&self, pattern: &str) -> Option<bool> {
        if pattern.len() != 9 {
            return None;
        }
        let mut all = true;
        for (sign, cell) in pattern.chars().zip(self.cells.iter().flatten()) {
            all &= match sign {
                'T' => *cell >= 0,
                'F' => *cell < 0,
                '*' => true,
                '0'..='2' => u32::from(sign) - u32::from('0') == (*cell).max(0) as u32 && *cell >= 0,
                _ => return None,
            };
        }
        Some(all)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Operation {
    Intersection,
    Union,
    Difference,
    SymmetricDifference,
}

impl Operation {
    fn keeps(self, a: bool, b: bool) -> bool {
        match self {
            Operation::Intersection => a && b,
            Operation::Union => a || b,
            Operation::Difference => a && !b,
            Operation::SymmetricDifference => a != b,
        }
    }
}

/// The result of a set operation.
pub fn overlay(a: &Spatial, b: &Spatial, operation: Operation) -> Shape {
    let space = Space::of(&[a, b]);
    let (first, second) = (Operand::new(&a.shape, &space), Operand::new(&b.shape, &space));
    let arrangement = Arrangement::new(&[&first, &second], &space);
    // Vertices keep their own coordinates.
    let known: Vec<Point> = [a, b].iter().flat_map(|v| v.shape.leaves()).flat_map(|leaf| leaf.figures.iter().flat_map(|f| straight(f, STEPS, &space)).collect::<Vec<_>>()).collect();
    let vectors: Vec<Vector> = known.iter().map(|p| space.vector(p.at())).collect();
    let points: Vec<Point> = arrangement.nodes.iter().map(|node| {
        vectors.iter().position(|v| gap(*v, *node) <= 4.0 * NEAR)
            .map_or_else(|| space.point(*node), |i| Point::new(known[i].x, known[i].y))
    }).collect();
    let (mut borders, mut lines) = (Vec::new(), Vec::new());
    let mut covered = vec![false; arrangement.nodes.len()];
    for pair in &arrangement.edges {
        let edge = arrangement.edge(*pair);
        let (x, y) = (first.sides(&edge, &space), second.sides(&edge, &space));
        let (left, right) = (operation.keeps(x.0, y.0), operation.keeps(x.1, y.1));
        let kept = match (left, right) {
            (true, false) => { borders.push(*pair); true }
            (false, true) => { borders.push((pair.1, pair.0)); true }
            (true, true) => true,
            (false, false) => {
                let on = |o: &Operand| o.edge_place(&edge, &space) != Place::Outside;
                let line = operation.keeps(on(&first), on(&second));
                if line {
                    lines.push(*pair);
                }
                line
            }
        };
        if kept {
            covered[pair.0] = true;
            covered[pair.1] = true;
        }
    }
    let mut singles = Vec::new();
    for (i, node) in arrangement.nodes.iter().enumerate().filter(|(i, _)| !covered[*i]) {
        let within = |o: &Operand| o.areas.iter().any(|area| area.contains(*node, &space));
        if operation.keeps(within(&first), within(&second)) {
            // An area has the point.
            continue;
        }
        let on = |o: &Operand| o.place(*node, &space) != Place::Outside;
        if operation.keeps(on(&first), on(&second)) {
            singles.push(i);
        }
    }
    if borders.is_empty() && (first.areas.iter().any(|a| a.full) || second.areas.iter().any(|a| a.full))
        && operation.keeps(!first.areas.is_empty(), !second.areas.is_empty()) {
        return Shape::empty(Kind::FullGlobe);
    }
    assemble(&points, &arrangement.nodes, borders, lines, singles, &space)
}

/// The parts in the order in which they end. A `geography` has its points first.
fn assemble(points: &[Point], nodes: &[Vector], borders: Vec<(usize, usize)>, lines: Vec<(usize, usize)>, singles: Vec<usize>, space: &Space) -> Shape {
    let places: Vec<(f64, f64)> = points.iter().map(|p| space.sweep(p)).collect();
    let before = |a: usize, b: usize| {
        let across = places[a].0.total_cmp(&places[b].0);
        places[b].1.total_cmp(&places[a].1).then(if space.geography { across } else { across.reverse() })
    };
    let mut parts: Vec<(usize, Shape)> = Vec::new();
    let end = |list: &[usize]| list.iter().copied().max_by(|a, b| before(*a, *b)).unwrap_or(0);
    for line in chains(&places, lines) {
        parts.push((end(&line), Shape::simple(Kind::LineString, vec![Figure::lines(line.iter().map(|i| points[*i]).collect())])));
    }
    for polygon in polygons(points, nodes, borders, space) {
        let at = end(&polygon[0]);
        let rings = polygon.iter().map(|ring| Figure::lines(ring.iter().map(|i| points[*i]).collect())).collect();
        parts.push((at, Shape::simple(Kind::Polygon, rings)));
    }
    parts.extend(singles.into_iter().map(|i| (i, Shape::point(points[i]))));
    let late = |shape: &Shape| space.geography && shape.kind != Kind::Point;
    parts.sort_by(|a, b| late(&a.1).cmp(&late(&b.1)).then(before(a.0, b.0)));
    let mut shapes: Vec<Shape> = parts.into_iter().map(|(_, shape)| shape).collect();
    let Some(kind) = shapes.first().map(|s| s.kind) else { return Shape::empty(Kind::GeometryCollection) };
    if shapes.len() == 1 {
        return shapes.remove(0);
    }
    let same = shapes.iter().all(|s| s.kind == kind);
    Shape::collection(match kind {
        Kind::Point if same => Kind::MultiPoint,
        Kind::LineString if same => Kind::MultiLineString,
        Kind::Polygon if same => Kind::MultiPolygon,
        _ => Kind::GeometryCollection,
    }, shapes)
}

/// The angle of an edge that leaves a node, against the first direction.
fn angle(nodes: &[Vector], from: usize, to: usize, space: &Space) -> f64 {
    let (p, q) = (nodes[from], nodes[to]);
    if !space.geography {
        return (q[1] - p[1]).atan2(q[0] - p[0]);
    }
    let east = if p[0].hypot(p[1]) < 1e-12 { [1.0, 0.0, 0.0] } else { unit([-p[1], p[0], 0.0]) };
    let north = cross(p, east);
    dot(q, north).atan2(dot(q, east))
}

/// Closed rings with the inside on the left, and the holes of each polygon.
fn polygons(points: &[Point], nodes: &[Vector], mut borders: Vec<(usize, usize)>, space: &Space) -> Vec<Vec<Vec<usize>>> {
    use std::f64::consts::TAU;
    let mut rings: Vec<Vec<usize>> = Vec::new();
    while let Some((start, mut at)) = borders.pop() {
        let (mut ring, mut from) = (vec![start], start);
        while at != start {
            ring.push(at);
            let back = angle(nodes, at, from, space);
            // The nearest edge on the side of the inside keeps areas that
            // touch in a point apart.
            let turn = |to: usize| (back - angle(nodes, at, to, space)).rem_euclid(TAU);
            let next = borders.iter().enumerate().filter(|(_, e)| e.0 == at)
                .min_by(|(_, x), (_, y)| turn(x.1).total_cmp(&turn(y.1))).map(|(i, _)| i);
            let Some(next) = next else { break };
            from = at;
            at = borders.swap_remove(next).1;
        }
        // A hole that touches its ring is a ring too.
        let mut open: Vec<usize> = Vec::new();
        for node in ring {
            if let Some(first) = open.iter().position(|n| *n == node) {
                rings.push(open.split_off(first));
            }
            open.push(node);
        }
        rings.push(open);
    }
    for ring in &mut rings {
        // A ring starts at its lowest point.
        let low = (0..ring.len()).min_by(|a, b| {
            let (p, q) = (space.sweep(&points[ring[*a]]), space.sweep(&points[ring[*b]]));
            let across = p.0.total_cmp(&q.0);
            p.1.total_cmp(&q.1).then(if space.geography { across.reverse() } else { across })
        }).unwrap_or(0);
        ring.rotate_left(low);
        ring.push(ring[0]);
    }
    let own = |ring: &[usize]| ring.iter().map(|i| points[*i]).collect::<Vec<_>>();
    let (outer, holes): (Vec<_>, Vec<_>) = rings.into_iter().partition(|ring| space.geography || turned(&own(ring)) > 0.0);
    let mut polygons: Vec<Vec<Vec<usize>>> = outer.into_iter().map(|ring| vec![ring]).collect();
    for hole in holes {
        let inside = |polygon: &Vec<Vec<usize>>| {
            let edges = polygon[0].windows(2).map(|w| Edge::new(nodes[w[0]], nodes[w[1]])).collect();
            let area = Area { edges, full: false };
            hole.iter().find(|i| !area.edges.iter().any(|e| e.holds(nodes[**i]))).is_some_and(|i| area.contains(nodes[*i], space))
        };
        let home = polygons.iter().enumerate().filter(|(_, polygon)| inside(polygon))
            .min_by(|(_, a), (_, b)| turned(&own(&a[0])).total_cmp(&turned(&own(&b[0])))).map(|(i, _)| i);
        match home {
            Some(home) => polygons[home].push(hole),
            None => polygons.push(vec![hole]),
        }
    }
    polygons
}

/// Lines through the nodes. At a node, two lines that come from above continue
/// each other, and so do two that go down.
fn chains(points: &[(f64, f64)], edges: Vec<(usize, usize)>) -> Vec<Vec<usize>> {
    use std::collections::BTreeMap;
    let mut around: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, (a, b)) in edges.iter().enumerate() {
        around.entry(*a).or_default().push(i);
        around.entry(*b).or_default().push(i);
    }
    let other = |edge: usize, node: usize| if edges[edge].0 == node { edges[edge].1 } else { edges[edge].0 };
    // The next edge after an edge that arrives at a node, and whether the
    // first of the two is the start.
    let mut next: BTreeMap<(usize, usize), (usize, bool)> = BTreeMap::new();
    for (node, list) in &around {
        let p = points[*node];
        let slope = |edge: &usize| {
            let q = points[other(*edge, *node)];
            (q.1 - p.1).atan2(q.0 - p.0)
        };
        let is_up = |edge: &usize| {
            let q = points[other(*edge, *node)];
            q.1 > p.1 || q.1 == p.1 && q.0 < p.0
        };
        let (mut up, mut down): (Vec<usize>, Vec<usize>) = list.iter().copied().partition(is_up);
        let mut link = |a: usize, b: usize| {
            next.insert((a, *node), (b, true));
            next.insert((b, *node), (a, false));
        };
        if up.len() == 1 && down.len() == 1 {
            link(up[0], down[0]);
            continue;
        }
        up.sort_by(|a, b| slope(b).rem_euclid(std::f64::consts::TAU).total_cmp(&slope(a).rem_euclid(std::f64::consts::TAU)));
        down.sort_by(|a, b| slope(b).total_cmp(&slope(a)));
        up.as_chunks::<2>().0.iter().chain(down.as_chunks::<2>().0).for_each(|pair| link(pair[0], pair[1]));
    }
    let mut used = vec![false; edges.len()];
    let mut chains = Vec::new();
    for start in 0..edges.len() {
        if used[start] {
            continue;
        }
        used[start] = true;
        let mut chain = std::collections::VecDeque::from([edges[start].0, edges[start].1]);
        let mut forward = None;
        for front in [false, true] {
            let (mut edge, mut node) = (start, if front { edges[start].0 } else { edges[start].1 });
            while let Some((following, first)) = next.get(&(edge, node)).copied() {
                forward.get_or_insert(first != front);
                if std::mem::replace(&mut used[following], true) {
                    break;
                }
                (edge, node) = (following, other(following, node));
                if front { chain.push_front(node) } else { chain.push_back(node) }
            }
        }
        let mut chain: Vec<usize> = chain.into();
        let (first, last) = (points[chain[0]], points[chain[chain.len() - 1]]);
        let from_top = first.1 > last.1 || first.1 == last.1 && first.0 < last.0;
        // A line without a turn starts at the top.
        let monotone = chain.windows(2).all(|w| {
            let (p, q) = (points[w[0]], points[w[1]]);
            (p.1 > q.1 || p.1 == q.1 && p.0 < q.0) == from_top
        });
        if if monotone { !from_top } else { forward == Some(false) } {
            chain.reverse();
        }
        chains.push(chain);
    }
    chains
}

/// What makes a value not valid, with the text of `IsValidDetailed`.
pub(super) fn problem(value: &Spatial) -> Option<(u16, String)> {
    let space = Space::of(&[value]);
    let geography = value.geography;
    let figures: Vec<(&Figure, Vec<Edge>)> = value.shape.leaves().into_iter().filter(|leaf| leaf.kind != Kind::Point)
        .flat_map(|leaf| &leaf.figures).map(|figure| (figure, chain(&straight(figure, STEPS, &space), &space))).collect();
    let degenerate = |figure: &Figure| {
        let first = figure.points[0].at();
        if figure.path == Path::Lines || !geography {
            let ends = figure.edges();
            ends.iter().all(|(a, _, b)| a.at() == first && b.at() == first)
        } else {
            false
        }
    };
    let mut points = (1..=figures.len()).filter(|i| degenerate(figures[i - 1].0));
    // The server reads the figures of a geometry from the last one.
    if let Some(i) = points.next() {
        let shown = if geography { i } else { figures.len() + 1 - i };
        return Some((24406, format!("curve ({shown}) degenerates to a point.")));
    }
    let same_line = |a: &Edge, b: &Edge| a.meet(b, &space).len() > 1;
    for (i, (figure, edges)) in figures.iter().enumerate() {
        if figure.path == Path::Lines && edges.iter().enumerate().any(|(k, e)| edges[k + 1..].iter().any(|o| same_line(e, o))) {
            return Some((24413, format!("of two overlapping edges in curve ({}).", i + 1)));
        }
    }
    // The figures of each element, with their first number.
    let (mut number, mut result) = (0, None);
    let mut entries: Vec<(usize, usize, &Shape)> = Vec::new();
    let mut entry = 0;
    fn elements<'a>(shape: &'a Shape, entry: &mut usize, number: &mut usize, out: &mut Vec<(usize, usize, &'a Shape)>) {
        *entry += 1;
        if shape.kind == Kind::GeometryCollection {
            shape.parts.iter().for_each(|part| elements(part, entry, number, out));
            return;
        }
        *entry += shape.parts.len();
        out.push((*entry, *number, shape));
        *number += shape.leaves().iter().filter(|leaf| leaf.kind != Kind::Point).map(|leaf| leaf.figures.len()).sum::<usize>();
    }
    elements(&value.shape, &mut entry, &mut number, &mut entries);
    for (entry, start, element) in entries {
        let count = element.leaves().iter().filter(|leaf| leaf.kind != Kind::Point).map(|leaf| leaf.figures.len()).sum::<usize>();
        let own = &figures[start..start + count];
        for i in 0..count {
            for j in i + 1..count {
                if own[i].1.iter().any(|e| own[j].1.iter().any(|o| same_line(e, o))) {
                    // Rings with the inside on the same side go in their order.
                    let turn = |k: usize| !geography && turned(&straight(own[k].0, STEPS, &space)) < 0.0;
                    let same = own[i].1.iter().any(|e| own[j].1.iter().any(|o| {
                        same_line(e, o) && (dot(e.normal, o.normal) > 0.0) == (turn(i) == turn(j))
                    }));
                    let rings = element.kind.is_surface() || element.kind == Kind::MultiPolygon;
                    let (first, second) = if if rings { same } else { geography } { (i, j) } else { (j, i) };
                    result.get_or_insert((entry, 24414, format!("an edge of curve ({}) overlaps an edge of curve ({}).",
                        start + first + 1, start + second + 1)));
                }
            }
        }
        if element.kind.is_surface() || element.kind == Kind::MultiPolygon {
            result = result.or_else(|| rings(element, start, own, &space, geography).map(|(code, text)| (entry, code, text)));
        }
        if let Some((entry, code, text)) = result {
            let place = if element.kind == Kind::MultiPolygon { format!(" The problem occurs in entry ({entry}) in a geometry collection.") } else { String::new() };
            return Some((code, text + &place));
        }
    }
    None
}

fn rings(element: &Shape, start: usize, own: &[(&Figure, Vec<Edge>)], space: &Space, geography: bool) -> Option<(u16, String)> {
    // Edges that cross: a real crossing, not a common point.
    let crosses = |x: &[Edge], y: &[Edge], same: bool| x.iter().enumerate().any(|(i, a)| {
        y.iter().enumerate().any(|(j, b)| {
            (!same || j > i) && a.meet(b, space).iter().any(|p| {
                [a.a, a.b, b.a, b.b].iter().all(|end| gap(*p, *end) > NEAR)
            })
        }) || {
            // A vertex on the other ring, where the ring changes the side.
            let next = &x[(i + 1) % x.len()];
            y.iter().enumerate().any(|(j, b)| {
                if same && (j == i || j == (i + 1) % x.len()) || !b.holds(a.b) {
                    return false;
                }
                let (from, to) = if gap(b.b, a.b) <= NEAR {
                    (b.a, y[(j + 1) % y.len()].b)
                } else if gap(b.a, a.b) <= NEAR {
                    return false;
                } else {
                    (b.a, b.b)
                };
                passes(a.b, a.a, next.b, from, to, space)
            })
        }
    });
    for i in 0..own.len() {
        for j in i..own.len() {
            if crosses(&own[i].1, &own[j].1, i == j) || i != j && crosses(&own[j].1, &own[i].1, false) {
                return Some(if geography {
                    (24409, format!("some portion of polygon ring ({}) lies in the interior of a polygon.", start + j + 1))
                } else {
                    (24404, format!("polygon ring ({}) intersects itself or some other ring.", start + i + 1))
                });
            }
        }
    }
    let area = |edges: &[Edge], figure: &Figure| {
        let turned = !geography && turned(&straight(figure, STEPS, space)) < 0.0;
        Area { edges: edges.iter().map(|e| if turned { Edge::new(e.b, e.a) } else { *e }).collect(), full: false }
    };
    let inside = |ring: usize, of: usize| {
        let border = area(&own[of].1, own[of].0);
        own[ring].1.iter().flat_map(|e| [e.a, space.middle(e.a, e.b)]).find(|p| !border.edges.iter().any(|e| e.holds(*p)))
            .map(|p| border.contains(p, space))
    };
    let mut first = 0;
    for leaf in element.leaves() {
        let last = first + leaf.figures.len();
        if is_split(leaf, space) {
            return Some(if geography && last - first > 1 {
                (24409, format!("some portion of polygon ring ({}) lies in the interior of a polygon.", start + first + 2))
            } else {
                (24404, format!("polygon ring ({}) intersects itself or some other ring.", start + first + 1))
            });
        }
        first = last;
    }
    first = 0;
    let mut outers: Vec<(usize, usize)> = Vec::new();
    for leaf in element.leaves() {
        let last = first + leaf.figures.len();
        for ring in first + 1..last {
            if inside(ring, first) == Some(false) {
                return Some(if geography {
                    (24412, format!("the interior of a polygon with rings ({}) and ({}) is not connected.", start + ring + 1, start + first + 1))
                } else {
                    (24411, format!("ring ({}) lies outside the exterior ring ({}) of its polygon.", start + ring + 1, start + first + 1))
                });
            }
            if geography && inside(first, ring) == Some(false) {
                return Some((24409, format!("some portion of polygon ring ({}) lies in the interior of a polygon.", start + ring + 1)));
            }
            for other in (first + 1..ring).filter(|_| !geography) {
                if inside(ring, other) == Some(true) || inside(other, ring) == Some(true) {
                    return Some((24404, format!("polygon ring ({}) intersects itself or some other ring.", start + other + 1)));
                }
            }
        }
        if last > first {
            for (outer, end) in &outers {
                let in_polygon = |ring: usize, first: usize, end: usize| {
                    inside(ring, first) == Some(true) && (first + 1..end).all(|hole| inside(ring, hole) == Some(geography))
                };
                let (nested, holding) = (in_polygon(first, *outer, *end), in_polygon(*outer, first, last));
                if nested || holding {
                    let ring = if nested { first } else { *outer };
                    return Some(if geography {
                        (24409, format!("some portion of polygon ring ({}) lies in the interior of a polygon.", start + first + 1))
                    } else {
                        (24410, format!("ring ({}) is the first ring in a polygon of which it is not the exterior ring.", start + ring + 1))
                    });
                }
            }
            outers.push((first, last));
        }
        first = last;
    }
    None
}

/// Whether points where the rings of a polygon touch cut its inside into
/// parts. The rings do not cross.
fn is_split(leaf: &Shape, space: &Space) -> bool {
    let flat = Space { geography: false, ..*space };
    let operand = Operand::new(leaf, &flat);
    let touching = |edges: &[Edge]| edges.iter().enumerate().any(|(i, e)| {
        edges.iter().enumerate().any(|(j, o)| i != j && gap(e.b, o.a) > NEAR && o.holds(e.b) && gap(e.b, o.b) > NEAR
            || j > i && gap(e.b, o.b) <= NEAR)
    });
    if !operand.areas.iter().any(|area| touching(&area.edges)) {
        return false;
    }
    let arrangement = Arrangement::new(&[&operand], &flat);
    let borders = arrangement.edges.iter().filter_map(|pair| {
        match operand.sides(&arrangement.edge(*pair), &flat) {
            (true, false) => Some(*pair),
            (false, true) => Some((pair.1, pair.0)),
            _ => None,
        }
    }).collect();
    let points: Vec<Point> = arrangement.nodes.iter().map(|node| flat.point(*node)).collect();
    polygons(&points, &arrangement.nodes, borders, &flat).len() > 1
}

/// Whether the way from `a` over `at` to `b` changes the side of the way from
/// `c` over `at` to `d`.
fn passes(at: Vector, a: Vector, b: Vector, c: Vector, d: Vector, space: &Space) -> bool {
    use std::f64::consts::TAU;
    let nodes = [at, a, b, c, d];
    let from = angle(&nodes, 0, 3, space);
    let turn = |i: usize| (angle(&nodes, 0, i, space) - from).rem_euclid(TAU);
    let (a, b, d) = (turn(1), turn(2), turn(4));
    let near = |x: f64, y: f64| (x - y).abs() < 1e-12 || (x - y).abs() > TAU - 1e-12;
    if [a, b].iter().any(|x| near(*x, 0.0) || near(*x, d)) {
        return false;
    }
    (a < d) != (b < d)
}

/// Whether the area is larger than one half of the earth.
pub(super) fn is_large(value: &Spatial) -> bool {
    let space = Space::of(&[value]);
    Operand::new(&value.shape, &space).areas.iter().map(|area| if area.full { 4.0 * std::f64::consts::PI } else { solid_angle(area) }).sum::<f64>()
        > 2.0 * std::f64::consts::PI + 1e-9
}

/// The area on a sphere with the radius 1.
fn solid_angle(area: &Area) -> f64 {
    use std::f64::consts::{PI, TAU};
    // Triangles with one common corner, with their signs.
    let Some(o) = area.edges.first().map(|e| e.a) else { return 0.0 };
    let sum: f64 = area.edges.iter().map(|e| {
        2.0 * dot(o, cross(e.a, e.b)).atan2(1.0 + dot(o, e.a) + dot(e.a, e.b) + dot(e.b, o))
    }).sum();
    let sum = sum.rem_euclid(4.0 * PI);
    if sum > 4.0 * PI - 1e-12 { 0.0 } else { sum.min(2.0 * TAU) }
}

/// Whether an edge joins two opposite points.
pub(super) fn has_opposite_ends(value: &Spatial) -> bool {
    let space = Space::of(&[value]);
    value.shape.figures().iter().flat_map(|figure| figure.edges()).any(|(a, _, b)| {
        gap(space.vector(a.at()), scale(space.vector(b.at()), -1.0)) < 1e-12
    })
}

/// Where a point is beside a line: positive on the left, zero on it.
pub(super) fn turn(space: &Space, o: &Point, a: &Point, b: &Point) -> f64 {
    let (o, a, b) = (space.vector(o.at()), space.vector(a.at()), space.vector(b.at()));
    let side = dot(cross(o, a), b);
    if side.abs() <= NEAR { 0.0 } else { side }
}

/// The border of a `geometry`, with the last part first.
pub(super) fn boundary(value: &Spatial) -> Shape {
    let space = Space::of(&[value]);
    let operand = Operand::new(&value.shape, &space);
    let on_border = |p: &Point| operand.place(space.vector(p.at()), &space) == Place::Border;
    let (mut lines, mut ends) = (Vec::new(), Vec::<Point>::new());
    for leaf in value.shape.leaves().iter().rev() {
        if leaf.kind.is_surface() {
            for ring in leaf.figures.iter().rev() {
                lines.push(Shape::simple(match ring.path {
                    Path::Lines => Kind::LineString,
                    Path::Arcs => Kind::CircularString,
                    Path::Compound(_) => Kind::CompoundCurve,
                }, vec![ring.clone()]));
            }
        } else if leaf.kind != Kind::Point {
            for p in leaf.figures.iter().flat_map(|f| [f.points[f.points.len() - 1], f.points[0]]) {
                let p = Point::new(p.x, p.y);
                if on_border(&p) && !ends.contains(&p) {
                    ends.push(p);
                }
            }
        }
    }
    let covered = |p: &Point| operand.areas.iter().any(|area| area.edges.iter().any(|e| e.holds(space.vector(p.at()))));
    ends.retain(|p| !covered(p));
    let mut shapes: Vec<Shape> = lines;
    let line_count = shapes.len();
    shapes.extend(ends.into_iter().map(Shape::point));
    if shapes.len() == 1 {
        return shapes.remove(0);
    }
    let all_lines = shapes.iter().all(|s| s.kind == Kind::LineString);
    Shape::collection(match line_count {
        0 if !shapes.is_empty() => Kind::MultiPoint,
        n if n > 0 && n == shapes.len() && all_lines => Kind::MultiLineString,
        _ => Kind::GeometryCollection,
    }, shapes)
}

/// Whether no part of a `geometry` meets another part inside.
pub(super) fn is_simple(value: &Spatial) -> bool {
    let space = Space::of(&[value]);
    let mut points: Vec<Vector> = Vec::new();
    // The edges of each line, and whether the line is closed.
    let mut lines: Vec<(Vec<Edge>, bool)> = Vec::new();
    for leaf in value.shape.leaves() {
        for figure in &leaf.figures {
            if leaf.kind == Kind::Point {
                let p = space.vector(figure.points[0].at());
                if points.iter().any(|q| gap(*q, p) <= NEAR) {
                    return false;
                }
                points.push(p);
            } else if !leaf.kind.is_surface() {
                let edges = chain(&straight(figure, STEPS, &space), &space);
                let closed = edges.first().zip(edges.last()).is_some_and(|(first, last)| gap(first.a, last.b) <= NEAR);
                lines.push((edges, closed));
            }
        }
    }
    for (n, (edges, closed)) in lines.iter().enumerate() {
        for (i, edge) in edges.iter().enumerate() {
            for (j, other) in edges.iter().enumerate().skip(i + 1) {
                let next = j == i + 1 || *closed && i == 0 && j + 1 == edges.len();
                let meets = edge.meet(other, &space);
                let common = |p: &Vector| gap(*p, edge.b) <= NEAR && gap(*p, other.a) <= NEAR || gap(*p, edge.a) <= NEAR && gap(*p, other.b) <= NEAR;
                if !meets.is_empty() && !(next && meets.iter().all(common) && meets.len() < 2) {
                    return false;
                }
            }
        }
        let border = |(edges, closed): &(Vec<Edge>, bool), p: Vector| !closed && [edges[0].a, edges[edges.len() - 1].b].iter().any(|end| gap(*end, p) <= NEAR);
        for line in &lines[n + 1..] {
            let inner = |p: &Vector| !(border(line, *p) && border(&lines[n], *p));
            if edges.iter().any(|a| line.0.iter().any(|b| a.meet(b, &space).iter().any(inner))) {
                return false;
            }
        }
    }
    true
}

/// A point in the inside: in the last triangle of an area, or in the middle of
/// a line.
pub(super) fn point_on_surface(value: &Spatial) -> Option<Point> {
    let space = Space::of(&[value]);
    let leaves: Vec<&Shape> = value.shape.leaves().into_iter().filter(|leaf| !leaf.is_empty()).collect();
    if let Some(area) = leaves.iter().rev().find(|leaf| leaf.kind.is_surface()) {
        let operand = Operand::new(area, &space);
        let mut nodes: Vec<Point> = area.figures.iter().flat_map(|ring| straight(ring, 2048, &space)).collect();
        nodes.sort_by(|a, b| b.y.total_cmp(&a.y).then(b.x.total_cmp(&a.x)));
        nodes.dedup_by(|a, b| a.at() == b.at());
        // The first triangle from the top that is inside.
        for i in 0..nodes.len() {
            for j in i + 1..nodes.len() {
                for k in j + 1..nodes.len() {
                    let center = Point::new((nodes[i].x + nodes[j].x + nodes[k].x) / 3.0, (nodes[i].y + nodes[j].y + nodes[k].y) / 3.0);
                    if turn(&space, &nodes[i], &nodes[j], &nodes[k]) != 0.0 && operand.place(space.vector(center.at()), &space) == Place::Inside {
                        return Some(center);
                    }
                }
            }
        }
    }
    if let Some(line) = leaves.iter().find(|leaf| leaf.kind != Kind::Point && !leaf.kind.is_surface()) {
        let points = straight(&line.figures[0], 2048, &space);
        return Some(Point::new((points[0].x + points[1].x) / 2.0, (points[0].y + points[1].y) / 2.0));
    }
    leaves.first().and_then(|leaf| leaf.points().first().map(|p| Point::new(p.x, p.y)))
}

/// The other side of the rings of a `geography`.
pub(super) fn reorient(shape: &Shape) -> Shape {
    if shape.is_empty() && shape.kind != Kind::FullGlobe {
        return Shape::empty(Kind::GeometryCollection);
    }
    if shape.kind == Kind::GeometryCollection {
        let part = |part: &Shape| if part.is_empty() { part.clone() } else { reorient(part) };
        return Shape::collection(shape.kind, shape.parts.iter().map(part).collect());
    }
    let turned_ring = |ring: &Figure| {
        let mut ring = ring.clone();
        ring.points.reverse();
        if let Path::Compound(segments) = &mut ring.path {
            let arcs: Vec<bool> = segments.iter().rev().map(|s| s.is_arc()).collect();
            *segments = arcs.iter().enumerate().flat_map(|(i, arc)| {
                super::Segment::run(*arc, if i > 0 && arcs[i - 1] == *arc { 2 } else { 1 }).last()
            }).collect();
        }
        ring
    };
    match shape.kind {
        Kind::Polygon | Kind::CurvePolygon if shape.figures.len() > 1 => {
            let parts = shape.figures.iter().rev().map(|ring| Shape::simple(shape.kind, vec![turned_ring(ring)])).collect();
            Shape::collection(if shape.kind == Kind::Polygon { Kind::MultiPolygon } else { Kind::GeometryCollection }, parts)
        }
        Kind::Polygon | Kind::CurvePolygon => Shape::simple(shape.kind, shape.figures.iter().map(turned_ring).collect()),
        Kind::MultiPolygon => Shape::simple(Kind::Polygon, shape.figures().into_iter().map(turned_ring).collect()),
        _ => shape.clone(),
    }
}

/// The angle of the circle around one point, in degrees.
pub(super) const SMALLEST: f64 = 1e-7;

/// All points of the earth in an angle around a point.
pub(super) fn circle_around(center: &Point, degrees: f64) -> Shape {
    let (lon, lat, far) = (center.x.to_radians(), center.y.to_radians(), degrees.to_radians());
    let at = |bearing: f64| {
        let y = (lat.sin() * far.cos() + lat.cos() * far.sin() * bearing.cos()).asin();
        let x = lon + (bearing.sin() * far.sin() * lat.cos()).atan2(far.cos() - lat.sin() * y.sin());
        Point::new(x.to_degrees(), y.to_degrees())
    };
    let quarter = std::f64::consts::FRAC_PI_2;
    let first = if degrees > SMALLEST { 1.0 } else { 0.5 };
    let mut points: Vec<Point> = [0.0, 3.0, 2.0, 1.0].iter().map(|n| at((n + first) * quarter)).collect();
    points.push(points[0]);
    Shape::simple(Kind::CurvePolygon, vec![Figure { path: Path::Arcs, points }])
}

/// All points in a distance around a value, with arcs of many lines.
pub(super) fn buffer(value: &Spatial, distance: f64) -> Shape {
    const SIDES: usize = 32;
    if distance == 0.0 || value.shape.is_empty() || value.shape.kind == Kind::FullGlobe {
        return if value.shape.is_empty() { Shape::empty(Kind::GeometryCollection) } else { value.shape.clone() };
    }
    let far = distance.abs();
    let space = Space::of(&[value]);
    let ellipsoid = value.geography.then(|| super::reference_system(value.srid)).flatten();
    let disk = |p: &Point| -> Vec<Point> {
        (0..=SIDES).map(|i| {
            let (s, c) = (std::f64::consts::TAU * (i % SIDES) as f64 / SIDES as f64).sin_cos();
            match ellipsoid {
                Some(e) => {
                    let (step, lat) = (far * e.unit / e.axis, p.y.to_radians());
                    let y = lat + step * s;
                    Point::new(p.x + (step * c / lat.cos().max(1e-9)).to_degrees(), y.to_degrees().clamp(-90.0, 90.0))
                }
                None => Point::new(p.x + far * c, p.y + far * s),
            }
        }).collect()
    };
    let polygon = |points: Vec<Point>| value.with_shape(Shape::simple(Kind::Polygon, vec![Figure::lines(points)]));
    let mut sum: Option<Spatial> = None;
    let mut join = |part: Spatial| {
        sum = Some(match sum.take() {
            Some(sum) => sum.with_shape(overlay(&sum, &part, Operation::Union)),
            None => part,
        });
    };
    for figure in value.shape.figures() {
        let points = straight(figure, 8, &space);
        if points.len() == 1 {
            join(polygon(disk(&points[0])));
        }
        for w in points.windows(2) {
            // The hull of the two disks at the ends.
            let both = value.with_shape(Shape::simple(Kind::LineString, vec![Figure::lines([disk(&w[0]), disk(&w[1])].concat())]));
            if let Ok(super::methods::Value::Spatial(part)) = super::methods::call(&both, "STConvexHull", &[]) {
                join(*part);
            }
        }
    }
    let Some(around) = sum else { return Shape::empty(Kind::GeometryCollection) };
    if value.shape.dimension() == 2 {
        overlay(value, &around, if distance > 0.0 { Operation::Union } else { Operation::Difference })
    } else if distance > 0.0 {
        around.shape
    } else {
        Shape::empty(Kind::GeometryCollection)
    }
}
