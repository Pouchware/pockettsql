use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pt {
    pub x: f64,
    pub y: f64,
}

#[derive(Debug, Clone)]
pub enum GeomShape {
    Empty,
    Point(Pt),
    LineString(Vec<Pt>),
    Polygon(Vec<Vec<Pt>>),
    MultiPoint(Vec<Pt>),
    MultiLineString(Vec<Vec<Pt>>),
    MultiPolygon(Vec<Vec<Vec<Pt>>>),
    Collection(Vec<SpatialGeom>),
}

#[derive(Debug, Clone)]
pub struct SpatialGeom {
    pub srid: i32,
    pub shape: GeomShape,
}

impl SpatialGeom {
    pub fn encode(&self, default_srid: i32) -> String {
        let wkt = self.to_wkt();
        if self.srid != default_srid {
            format!("SRID={};{wkt}", self.srid)
        } else {
            wkt
        }
    }

    pub fn to_wkt(&self) -> String {
        shape_to_wkt(&self.shape)
    }

    pub fn bbox(&self) -> (f64, f64, f64, f64) {
        let pts = self.all_points();
        if pts.is_empty() {
            return (0.0, 0.0, 0.0, 0.0);
        }
        let mut min_x = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for p in pts {
            if p.x < min_x {
                min_x = p.x;
            }
            if p.x > max_x {
                max_x = p.x;
            }
            if p.y < min_y {
                min_y = p.y;
            }
            if p.y > max_y {
                max_y = p.y;
            }
        }
        (min_x, max_x, min_y, max_y)
    }

    pub fn all_points(&self) -> Vec<Pt> {
        let mut out = Vec::new();
        collect_pts(&self.shape, &mut out);
        out
    }

    pub fn type_name(&self) -> &'static str {
        match &self.shape {
            GeomShape::Empty | GeomShape::Collection(_) => "GeometryCollection",
            GeomShape::Point(_) => "Point",
            GeomShape::LineString(_) => "LineString",
            GeomShape::Polygon(_) => "Polygon",
            GeomShape::MultiPoint(_) => "MultiPoint",
            GeomShape::MultiLineString(_) => "MultiLineString",
            GeomShape::MultiPolygon(_) => "MultiPolygon",
        }
    }

    pub fn dimension(&self) -> i64 {
        match &self.shape {
            GeomShape::Empty => -1,
            GeomShape::Point(_) | GeomShape::MultiPoint(_) => 0,
            GeomShape::LineString(_) | GeomShape::MultiLineString(_) => 1,
            GeomShape::Polygon(_) | GeomShape::MultiPolygon(_) => 2,
            GeomShape::Collection(items) => items.iter().map(|i| i.dimension()).max().unwrap_or(-1),
        }
    }
}

fn collect_pts(shape: &GeomShape, out: &mut Vec<Pt>) {
    match shape {
        GeomShape::Empty => {}
        GeomShape::Point(p) => out.push(*p),
        GeomShape::LineString(ps) | GeomShape::MultiPoint(ps) => out.extend(ps),
        GeomShape::Polygon(rings) | GeomShape::MultiLineString(rings) => {
            for r in rings {
                out.extend(r);
            }
        }
        GeomShape::MultiPolygon(polys) => {
            for p in polys {
                for r in p {
                    out.extend(r);
                }
            }
        }
        GeomShape::Collection(cs) => {
            for c in cs {
                collect_pts(&c.shape, out);
            }
        }
    }
}

fn fmt_num(n: f64) -> String {
    if (n - n.round()).abs() < 1e-12 && n.abs() < 1e15 {
        format!("{}", n.round() as i64)
    } else {
        let s = format!("{n:.8}");
        s.trim_end_matches('0').trim_end_matches('.').to_string()
    }
}

fn fmt_pt(p: Pt) -> String {
    format!("{} {}", fmt_num(p.x), fmt_num(p.y))
}

fn shape_to_wkt(shape: &GeomShape) -> String {
    match shape {
        GeomShape::Empty => "GEOMETRYCOLLECTION EMPTY".into(),
        GeomShape::Point(p) => format!("POINT ({})", fmt_pt(*p)),
        GeomShape::LineString(ps) => {
            let s: Vec<String> = ps.iter().copied().map(fmt_pt).collect();
            format!("LINESTRING ({})", s.join(", "))
        }
        GeomShape::Polygon(rings) => {
            let rs: Vec<String> = rings
                .iter()
                .map(|r| {
                    let s: Vec<String> = r.iter().copied().map(fmt_pt).collect();
                    format!("({})", s.join(", "))
                })
                .collect();
            format!("POLYGON ({})", rs.join(", "))
        }
        GeomShape::MultiPoint(ps) => {
            let s: Vec<String> = ps.iter().map(|p| format!("({})", fmt_pt(*p))).collect();
            format!("MULTIPOINT ({})", s.join(", "))
        }
        GeomShape::MultiLineString(ls) => {
            let rs: Vec<String> = ls
                .iter()
                .map(|l| {
                    let s: Vec<String> = l.iter().copied().map(fmt_pt).collect();
                    format!("({})", s.join(", "))
                })
                .collect();
            format!("MULTILINESTRING ({})", rs.join(", "))
        }
        GeomShape::MultiPolygon(ps) => {
            let p_strs: Vec<String> = ps
                .iter()
                .map(|rings| {
                    let rs: Vec<String> = rings
                        .iter()
                        .map(|r| {
                            let s: Vec<String> = r.iter().copied().map(fmt_pt).collect();
                            format!("({})", s.join(", "))
                        })
                        .collect();
                    format!("({})", rs.join(", "))
                })
                .collect();
            format!("MULTIPOLYGON ({})", p_strs.join(", "))
        }
        GeomShape::Collection(items) => {
            if items.is_empty() {
                "GEOMETRYCOLLECTION EMPTY".into()
            } else {
                let s: Vec<String> = items.iter().map(|g| g.to_wkt()).collect();
                format!("GEOMETRYCOLLECTION ({})", s.join(", "))
            }
        }
    }
}

pub fn parse_spatial(raw: &str, default_srid: i32) -> Result<SpatialGeom, String> {
    let t = raw.trim();
    let (srid, body) = if let Some(rest) = t.strip_prefix("SRID=").or_else(|| t.strip_prefix("srid=")) {
        if let Some((num_str, wkt)) = rest.split_once(';') {
            let s = num_str
                .trim()
                .parse::<i32>()
                .map_err(|_| format!("Invalid SRID in '{raw}'"))?;
            (s, wkt.trim())
        } else {
            (default_srid, t)
        }
    } else {
        (default_srid, t)
    };
    let shape = parse_wkt_shape(body)?;
    Ok(SpatialGeom { srid, shape })
}

fn parse_wkt_shape(s: &str) -> Result<GeomShape, String> {
    let up = s.trim();
    let upper = up.to_ascii_uppercase();
    if upper.ends_with("EMPTY") {
        return Ok(GeomShape::Empty);
    }
    let open = up
        .find('(')
        .ok_or_else(|| format!("Invalid WKT '{s}': missing '('"))?;
    let kind = up[..open].trim().to_ascii_uppercase();
    let close = up
        .rfind(')')
        .ok_or_else(|| format!("Invalid WKT '{s}': missing ')'"))?;
    let inner = up[open + 1..close].trim();

    match kind.as_str() {
        "POINT" => {
            let pt = parse_pt(inner)?;
            Ok(GeomShape::Point(pt))
        }
        "LINESTRING" => Ok(GeomShape::LineString(parse_pt_list(inner)?)),
        "POLYGON" => Ok(GeomShape::Polygon(parse_paren_groups(inner)?)),
        "MULTIPOINT" => {
            let mut pts = Vec::new();
            for part in split_top_level(inner) {
                let c = part.trim().trim_start_matches('(').trim_end_matches(')');
                pts.push(parse_pt(c)?);
            }
            Ok(GeomShape::MultiPoint(pts))
        }
        "MULTILINESTRING" => Ok(GeomShape::MultiLineString(parse_paren_groups(inner)?)),
        "MULTIPOLYGON" => {
            let mut polys = Vec::new();
            for p_str in split_top_level(inner) {
                let trimmed = p_str.trim();
                let p_inner = trimmed
                    .strip_prefix('(')
                    .and_then(|x| x.strip_suffix(')'))
                    .unwrap_or(trimmed);
                polys.push(parse_paren_groups(p_inner)?);
            }
            Ok(GeomShape::MultiPolygon(polys))
        }
        "GEOMETRYCOLLECTION" => {
            let mut items = Vec::new();
            for sub in split_top_level(inner) {
                items.push(SpatialGeom {
                    srid: 0,
                    shape: parse_wkt_shape(sub.trim())?,
                });
            }
            Ok(GeomShape::Collection(items))
        }
        _ => Err(format!("Unsupported WKT geometry type '{kind}'")),
    }
}

fn parse_pt(s: &str) -> Result<Pt, String> {
    let mut nums = s.split_whitespace();
    let x: f64 = nums
        .next()
        .ok_or_else(|| format!("Invalid point '{s}'"))?
        .parse()
        .map_err(|_| format!("Invalid X coordinate in '{s}'"))?;
    let y: f64 = nums
        .next()
        .ok_or_else(|| format!("Invalid point '{s}'"))?
        .parse()
        .map_err(|_| format!("Invalid Y coordinate in '{s}'"))?;
    Ok(Pt { x, y })
}

fn parse_pt_list(s: &str) -> Result<Vec<Pt>, String> {
    let mut pts = Vec::new();
    for part in s.split(',') {
        let t = part.trim();
        if !t.is_empty() {
            pts.push(parse_pt(t)?);
        }
    }
    Ok(pts)
}

fn parse_paren_groups(s: &str) -> Result<Vec<Vec<Pt>>, String> {
    let mut out = Vec::new();
    for g in split_top_level(s) {
        let t = g.trim();
        let inner = t
            .strip_prefix('(')
            .and_then(|x| x.strip_suffix(')'))
            .unwrap_or(t);
        out.push(parse_pt_list(inner)?);
    }
    Ok(out)
}

fn split_top_level(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// WGS84 Vincenty inverse distance in meters (with spherical fallback).
fn geodesic_distance_m(p1: Pt, p2: Pt) -> f64 {
    if (p1.x - p2.x).abs() < 1e-12 && (p1.y - p2.y).abs() < 1e-12 {
        return 0.0;
    }
    let a = 6378137.0_f64;
    let f = 1.0_f64 / 298.257223563_f64;
    let b = (1.0 - f) * a;

    let lat1 = p1.y.to_radians();
    let lat2 = p2.y.to_radians();
    let l = (p2.x - p1.x).to_radians();

    let u1 = ((1.0 - f) * lat1.tan()).atan();
    let u2 = ((1.0 - f) * lat2.tan()).atan();
    let (sin_u1, cos_u1) = u1.sin_cos();
    let (sin_u2, cos_u2) = u2.sin_cos();

    let mut lambda = l;
    let mut sin_sigma = 0.0;
    let mut cos_sigma = 0.0;
    let mut sigma = 0.0;
    let mut cos_sq_alpha = 0.0;
    let mut cos_2sigma_m = 0.0;

    let mut converged = false;
    for _ in 0..100 {
        let (sin_l, cos_l) = lambda.sin_cos();
        let t1 = cos_u2 * sin_l;
        let t2 = cos_u1 * sin_u2 - sin_u1 * cos_u2 * cos_l;
        sin_sigma = (t1 * t1 + t2 * t2).sqrt();
        if sin_sigma == 0.0 {
            return 0.0;
        }
        cos_sigma = sin_u1 * sin_u2 + cos_u1 * cos_u2 * cos_l;
        sigma = sin_sigma.atan2(cos_sigma);
        let sin_alpha = cos_u1 * cos_u2 * sin_l / sin_sigma;
        cos_sq_alpha = 1.0 - sin_alpha * sin_alpha;
        cos_2sigma_m = if cos_sq_alpha != 0.0 {
            cos_sigma - 2.0 * sin_u1 * sin_u2 / cos_sq_alpha
        } else {
            0.0
        };
        let c = (f / 16.0) * cos_sq_alpha * (4.0 + f * (4.0 - 3.0 * cos_sq_alpha));
        let prev = lambda;
        lambda = l
            + (1.0 - c)
                * f
                * sin_alpha
                * (sigma + c * sin_sigma * (cos_2sigma_m + c * cos_sigma * (-1.0 + 2.0 * cos_2sigma_m * cos_2sigma_m)));
        if (lambda - prev).abs() < 1e-12 {
            converged = true;
            break;
        }
    }

    if !converged {
        let dlat = lat2 - lat1;
        let dlon = l;
        let h = (dlat / 2.0).sin().powi(2) + lat1.cos() * lat2.cos() * (dlon / 2.0).sin().powi(2);
        return 2.0 * 6371008.8 * h.sqrt().asin();
    }

    let u_sq = cos_sq_alpha * (a * a - b * b) / (b * b);
    let aa = 1.0 + (u_sq / 16384.0) * (4096.0 + u_sq * (-768.0 + u_sq * (320.0 - 175.0 * u_sq)));
    let bb = (u_sq / 1024.0) * (256.0 + u_sq * (-128.0 + u_sq * (74.0 - 47.0 * u_sq)));
    let delta_sigma = bb
        * sin_sigma
        * (cos_2sigma_m
            + (bb / 4.0)
                * (cos_sigma * (-1.0 + 2.0 * cos_2sigma_m * cos_2sigma_m)
                    - (bb / 6.0)
                        * cos_2sigma_m
                        * (-3.0 + 4.0 * sin_sigma * sin_sigma)
                        * (-3.0 + 4.0 * cos_2sigma_m * cos_2sigma_m)));
    b * aa * (sigma - delta_sigma)
}

fn pt_dist(p1: Pt, p2: Pt, is_geog: bool) -> f64 {
    if is_geog {
        geodesic_distance_m(p1, p2)
    } else {
        ((p1.x - p2.x).powi(2) + (p1.y - p2.y).powi(2)).sqrt()
    }
}

fn seg_pt_dist(a: Pt, b: Pt, p: Pt) -> f64 {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let len2 = dx * dx + dy * dy;
    if len2 == 0.0 {
        return ((p.x - a.x).powi(2) + (p.y - a.y).powi(2)).sqrt();
    }
    let t = (((p.x - a.x) * dx + (p.y - a.y) * dy) / len2).clamp(0.0, 1.0);
    let proj = Pt {
        x: a.x + t * dx,
        y: a.y + t * dy,
    };
    ((p.x - proj.x).powi(2) + (p.y - proj.y).powi(2)).sqrt()
}

fn point_in_ring(p: Pt, ring: &[Pt]) -> bool {
    let mut inside = false;
    let n = ring.len();
    if n < 3 {
        return false;
    }
    let mut j = n - 1;
    for i in 0..n {
        let pi = ring[i];
        let pj = ring[j];
        if ((pi.y > p.y) != (pj.y > p.y))
            && (p.x < (pj.x - pi.x) * (p.y - pi.y) / (pj.y - pi.y) + pi.x)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn point_on_ring_boundary(p: Pt, ring: &[Pt]) -> bool {
    for w in ring.windows(2) {
        if seg_pt_dist(w[0], w[1], p) < 1e-9 {
            return true;
        }
    }
    false
}

fn ring_area(ring: &[Pt]) -> f64 {
    if ring.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..ring.len() {
        let j = (i + 1) % ring.len();
        sum += ring[i].x * ring[j].y - ring[j].x * ring[i].y;
    }
    sum.abs() * 0.5
}

pub fn spatial_area(g: &SpatialGeom, is_geog: bool) -> f64 {
    let raw_area = match &g.shape {
        GeomShape::Polygon(rings) => {
            let outer = rings.first().map(|r| ring_area(r)).unwrap_or(0.0);
            let holes: f64 = rings.iter().skip(1).map(|r| ring_area(r)).sum();
            (outer - holes).max(0.0)
        }
        GeomShape::MultiPolygon(polys) => polys
            .iter()
            .map(|rings| {
                let outer = rings.first().map(|r| ring_area(r)).unwrap_or(0.0);
                let holes: f64 = rings.iter().skip(1).map(|r| ring_area(r)).sum();
                (outer - holes).max(0.0)
            })
            .sum(),
        GeomShape::Collection(items) => items.iter().map(|i| spatial_area(i, false)).sum(),
        _ => 0.0,
    };
    if is_geog && raw_area > 0.0 {
        let pts = g.all_points();
        let avg_lat = pts.iter().map(|p| p.y).sum::<f64>() / (pts.len().max(1) as f64);
        let m_per_deg_lat = 111_132.92;
        let m_per_deg_lon = 111_412.84 * avg_lat.to_radians().cos();
        raw_area * m_per_deg_lat * m_per_deg_lon
    } else {
        raw_area
    }
}

pub fn spatial_length(g: &SpatialGeom, is_geog: bool) -> f64 {
    match &g.shape {
        GeomShape::LineString(ps) => ps.windows(2).map(|w| pt_dist(w[0], w[1], is_geog)).sum(),
        GeomShape::MultiLineString(ls) => ls
            .iter()
            .map(|ps| ps.windows(2).map(|w| pt_dist(w[0], w[1], is_geog)).sum::<f64>())
            .sum(),
        GeomShape::Polygon(rings) => rings
            .iter()
            .map(|r| r.windows(2).map(|w| pt_dist(w[0], w[1], is_geog)).sum::<f64>())
            .sum(),
        GeomShape::MultiPolygon(polys) => polys
            .iter()
            .flat_map(|rings| rings.iter())
            .map(|r| r.windows(2).map(|w| pt_dist(w[0], w[1], is_geog)).sum::<f64>())
            .sum(),
        GeomShape::Collection(cs) => cs.iter().map(|c| spatial_length(c, is_geog)).sum(),
        _ => 0.0,
    }
}

pub fn spatial_distance(a: &SpatialGeom, b: &SpatialGeom, is_geog: bool) -> f64 {
    if !is_geog && spatial_intersects(a, b) {
        return 0.0;
    }
    let pa = a.all_points();
    let pb = b.all_points();
    let mut best = f64::INFINITY;
    for x in &pa {
        for y in &pb {
            let d = pt_dist(*x, *y, is_geog);
            if d < best {
                best = d;
            }
        }
    }
    if !is_geog {
        let a_segs = extract_segments(&a.shape);
        let b_segs = extract_segments(&b.shape);
        for (segs, pts) in [(&a_segs, &pb), (&b_segs, &pa)] {
            for (s0, s1) in segs {
                for p in pts {
                    let d = seg_pt_dist(*s0, *s1, *p);
                    if d < best {
                        best = d;
                    }
                }
            }
        }
    }
    if best.is_finite() { best } else { 0.0 }
}

fn extract_segments(shape: &GeomShape) -> Vec<(Pt, Pt)> {
    let mut out = Vec::new();
    match shape {
        GeomShape::LineString(ps) => {
            for w in ps.windows(2) {
                out.push((w[0], w[1]));
            }
        }
        GeomShape::Polygon(rings) | GeomShape::MultiLineString(rings) => {
            for r in rings {
                for w in r.windows(2) {
                    out.push((w[0], w[1]));
                }
            }
        }
        GeomShape::MultiPolygon(polys) => {
            for p in polys {
                for r in p {
                    for w in r.windows(2) {
                        out.push((w[0], w[1]));
                    }
                }
            }
        }
        GeomShape::Collection(cs) => {
            for c in cs {
                out.extend(extract_segments(&c.shape));
            }
        }
        _ => {}
    }
    out
}

fn segments_intersect(a: Pt, b: Pt, c: Pt, d: Pt) -> bool {
    let cross = |o: Pt, p: Pt, q: Pt| (p.x - o.x) * (q.y - o.y) - (p.y - o.y) * (q.x - o.x);
    let d1 = cross(c, d, a);
    let d2 = cross(c, d, b);
    let d3 = cross(a, b, c);
    let d4 = cross(a, b, d);
    ((d1 > 0.0 && d2 < 0.0) || (d1 < 0.0 && d2 > 0.0))
        && ((d3 > 0.0 && d4 < 0.0) || (d3 < 0.0 && d4 > 0.0))
}

fn point_inside_geom(p: Pt, geom: &GeomShape) -> bool {
    match geom {
        GeomShape::Point(q) => (p.x - q.x).abs() < 1e-9 && (p.y - q.y).abs() < 1e-9,
        GeomShape::Polygon(rings) => {
            let Some(outer) = rings.first() else {
                return false;
            };
            if !point_in_ring(p, outer) && !point_on_ring_boundary(p, outer) {
                return false;
            }
            !rings.iter().skip(1).any(|h| point_in_ring(p, h))
        }
        GeomShape::MultiPolygon(polys) => polys.iter().any(|rings| {
            let Some(outer) = rings.first() else {
                return false;
            };
            (point_in_ring(p, outer) || point_on_ring_boundary(p, outer))
                && !rings.iter().skip(1).any(|h| point_in_ring(p, h))
        }),
        GeomShape::LineString(ps) => ps.windows(2).any(|w| seg_pt_dist(w[0], w[1], p) < 1e-9),
        GeomShape::Collection(cs) => cs.iter().any(|c| point_inside_geom(p, &c.shape)),
        _ => false,
    }
}

pub fn spatial_contains(a: &SpatialGeom, b: &SpatialGeom) -> bool {
    let pts = b.all_points();
    !pts.is_empty() && pts.iter().all(|p| point_inside_geom(*p, &a.shape))
}

pub fn spatial_intersects(a: &SpatialGeom, b: &SpatialGeom) -> bool {
    let (aminx, amaxx, aminy, amaxy) = a.bbox();
    let (bminx, bmaxx, bminy, bmaxy) = b.bbox();
    if amaxx < bminx || bmaxx < aminx || amaxy < bminy || bmaxy < aminy {
        return false;
    }
    if b.all_points().iter().any(|p| point_inside_geom(*p, &a.shape))
        || a.all_points().iter().any(|p| point_inside_geom(*p, &b.shape))
    {
        return true;
    }
    let sa = extract_segments(&a.shape);
    let sb = extract_segments(&b.shape);
    for (p1, p2) in &sa {
        for (q1, q2) in &sb {
            if segments_intersect(*p1, *p2, *q1, *q2) {
                return true;
            }
        }
    }
    false
}

pub fn spatial_buffer(g: &SpatialGeom, dist: f64) -> SpatialGeom {
    let (minx, maxx, miny, maxy) = g.bbox();
    if dist <= 0.0 {
        return g.clone();
    }
    if let GeomShape::Point(p) = g.shape {
        let mut ring = Vec::with_capacity(17);
        for i in 0..=16 {
            let ang = (i as f64) * std::f64::consts::TAU / 16.0;
            ring.push(Pt {
                x: p.x + dist * ang.cos(),
                y: p.y + dist * ang.sin(),
            });
        }
        return SpatialGeom {
            srid: g.srid,
            shape: GeomShape::Polygon(vec![ring]),
        };
    }
    let ring = vec![
        Pt { x: minx - dist, y: miny - dist },
        Pt { x: maxx + dist, y: miny - dist },
        Pt { x: maxx + dist, y: maxy + dist },
        Pt { x: minx - dist, y: maxy + dist },
        Pt { x: minx - dist, y: miny - dist },
    ];
    SpatialGeom {
        srid: g.srid,
        shape: GeomShape::Polygon(vec![ring]),
    }
}

fn polygon_ring_centroid(ring: &[Pt]) -> Option<(f64, Pt)> {
    if ring.len() < 3 {
        return None;
    }
    let mut signed_area2 = 0.0;
    let mut cx = 0.0;
    let mut cy = 0.0;
    for i in 0..ring.len() {
        let j = (i + 1) % ring.len();
        let cross = ring[i].x * ring[j].y - ring[j].x * ring[i].y;
        signed_area2 += cross;
        cx += (ring[i].x + ring[j].x) * cross;
        cy += (ring[i].y + ring[j].y) * cross;
    }
    if signed_area2.abs() < 1e-12 {
        return None;
    }
    let area = signed_area2 * 0.5;
    Some((
        area.abs(),
        Pt {
            x: cx / (3.0 * signed_area2),
            y: cy / (3.0 * signed_area2),
        },
    ))
}

fn spatial_centroid(g: &SpatialGeom) -> Option<(f64, f64)> {
    match &g.shape {
        GeomShape::Empty => None,
        GeomShape::Point(p) => Some((p.x, p.y)),
        GeomShape::Polygon(rings) => {
            if let Some(outer) = rings.first()
                && let Some((_, c)) = polygon_ring_centroid(outer)
            {
                return Some((c.x, c.y));
            }
            None
        }
        GeomShape::MultiPolygon(polys) => {
            let mut total_a = 0.0;
            let mut wx = 0.0;
            let mut wy = 0.0;
            for rings in polys {
                if let Some(outer) = rings.first()
                    && let Some((a, c)) = polygon_ring_centroid(outer)
                {
                    total_a += a;
                    wx += a * c.x;
                    wy += a * c.y;
                }
            }
            if total_a > 0.0 {
                Some((wx / total_a, wy / total_a))
            } else {
                None
            }
        }
        _ => {
            let pts = g.all_points();
            if pts.is_empty() {
                None
            } else {
                let cx = pts.iter().map(|p| p.x).sum::<f64>() / (pts.len() as f64);
                let cy = pts.iter().map(|p| p.y).sum::<f64>() / (pts.len() as f64);
                Some((cx, cy))
            }
        }
    }
}

fn value_ref_to_f64(v: ValueRef<'_>) -> rusqlite::Result<f64> {
    match v {
        ValueRef::Real(f) => Ok(f),
        ValueRef::Integer(i) => Ok(i as f64),
        ValueRef::Text(t) => std::str::from_utf8(t)
            .unwrap_or("")
            .trim()
            .parse::<f64>()
            .map_err(|_| rusqlite::Error::InvalidFunctionParameterType(0, rusqlite::types::Type::Real)),
        other => Err(rusqlite::Error::InvalidFunctionParameterType(0, other.data_type())),
    }
}

fn value_ref_to_i64(v: ValueRef<'_>) -> Option<i64> {
    match v {
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(f) => Some(f as i64),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub fn register_spatial_udfs(conn: &Connection) -> rusqlite::Result<()> {
    let det = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;

    conn.create_scalar_function("tsql_geom_from_text", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let wkt: String = ctx.get(0)?;
        let srid: i32 = ctx.get::<i64>(1).unwrap_or(0) as i32;
        let mut g = parse_spatial(&wkt, srid).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        g.srid = srid;
        Ok(Value::Text(g.encode(0)))
    })?;

    conn.create_scalar_function("tsql_geog_from_text", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let wkt: String = ctx.get(0)?;
        let srid: i32 = ctx.get::<i64>(1).unwrap_or(4326) as i32;
        let mut g = parse_spatial(&wkt, srid).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        g.srid = srid;
        Ok(Value::Text(g.encode(4326)))
    })?;

    conn.create_scalar_function("tsql_geom_point", 3, det, |ctx| {
        let x = value_ref_to_f64(ctx.get_raw(0))?;
        let y = value_ref_to_f64(ctx.get_raw(1))?;
        let srid: i32 = value_ref_to_i64(ctx.get_raw(2)).unwrap_or(0) as i32;
        let g = SpatialGeom {
            srid,
            shape: GeomShape::Point(Pt { x, y }),
        };
        Ok(Value::Text(g.encode(0)))
    })?;

    conn.create_scalar_function("tsql_geog_point", 3, det, |ctx| {
        let lat = value_ref_to_f64(ctx.get_raw(0))?;
        let lon = value_ref_to_f64(ctx.get_raw(1))?;
        let srid: i32 = value_ref_to_i64(ctx.get_raw(2)).unwrap_or(4326) as i32;
        let g = SpatialGeom {
            srid,
            shape: GeomShape::Point(Pt { x: lon, y: lat }),
        };
        Ok(Value::Text(g.encode(4326)))
    })?;

    conn.create_scalar_function("tsql_spatial_distance", 3, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a_s: String = ctx.get(0)?;
        let b_s: String = ctx.get(1)?;
        let is_geog = ctx.get::<i64>(2).unwrap_or(0) != 0;
        let def_srid = if is_geog { 4326 } else { 0 };
        let a = parse_spatial(&a_s, def_srid).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&b_s, def_srid).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Real(spatial_distance(&a, &b, is_geog)))
    })?;

    conn.create_scalar_function("tsql_spatial_length", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s: String = ctx.get(0)?;
        let is_geog = ctx.get::<i64>(1).unwrap_or(0) != 0;
        let g = parse_spatial(&s, if is_geog { 4326 } else { 0 })
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Real(spatial_length(&g, is_geog)))
    })?;

    conn.create_scalar_function("tsql_spatial_area", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s: String = ctx.get(0)?;
        let is_geog = ctx.get::<i64>(1).unwrap_or(0) != 0;
        let g = parse_spatial(&s, if is_geog { 4326 } else { 0 })
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Real(spatial_area(&g, is_geog)))
    })?;

    conn.create_scalar_function("tsql_spatial_contains", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(if spatial_contains(&a, &b) { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_spatial_intersects", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(if spatial_intersects(&a, &b) { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_spatial_within", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(if spatial_contains(&b, &a) { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_spatial_buffer", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let d = value_ref_to_f64(ctx.get_raw(1))?;
        Ok(Value::Text(spatial_buffer(&g, d).encode(0)))
    })?;

    conn.create_scalar_function("tsql_spatial_centroid", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        if let Some((cx, cy)) = spatial_centroid(&g) {
            let out = SpatialGeom {
                srid: g.srid,
                shape: GeomShape::Point(Pt { x: cx, y: cy }),
            };
            return Ok(Value::Text(out.encode(0)));
        }
        Ok(Value::Text("POINT EMPTY".into()))
    })?;

    conn.create_scalar_function("tsql_spatial_envelope", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let (minx, maxx, miny, maxy) = g.bbox();
        let ring = vec![
            Pt { x: minx, y: miny },
            Pt { x: maxx, y: miny },
            Pt { x: maxx, y: maxy },
            Pt { x: minx, y: maxy },
            Pt { x: minx, y: miny },
        ];
        Ok(Value::Text(
            SpatialGeom {
                srid: g.srid,
                shape: GeomShape::Polygon(vec![ring]),
            }
            .encode(0),
        ))
    })?;

    conn.create_scalar_function("tsql_spatial_dimension", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(g.dimension()))
    })?;

    conn.create_scalar_function("tsql_spatial_type", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Text(g.type_name().into()))
    })?;

    conn.create_scalar_function("tsql_spatial_is_empty", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(if matches!(g.shape, GeomShape::Empty) { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_spatial_is_valid", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ok = parse_spatial(&ctx.get::<String>(0)?, 0).is_ok();
        Ok(Value::Integer(if ok { 1 } else { 0 }))
    })?;

    conn.create_scalar_function("tsql_spatial_srid", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let def_srid = ctx.get::<i64>(1).unwrap_or(0) as i32;
        let g = parse_spatial(&ctx.get::<String>(0)?, def_srid)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(g.srid as i64))
    })?;

    conn.create_scalar_function("tsql_spatial_x", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(g.all_points().first().map(|p| Value::Real(p.x)).unwrap_or(Value::Null))
    })?;

    conn.create_scalar_function("tsql_spatial_y", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(g.all_points().first().map(|p| Value::Real(p.y)).unwrap_or(Value::Null))
    })?;

    conn.create_scalar_function("tsql_spatial_num_points", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(g.all_points().len() as i64))
    })?;

    conn.create_scalar_function("tsql_spatial_point_n", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let n = ctx.get::<i64>(1)? as usize;
        if n == 0 {
            return Ok(Value::Null);
        }
        Ok(match g.all_points().get(n - 1) {
            Some(p) => Value::Text(
                SpatialGeom {
                    srid: g.srid,
                    shape: GeomShape::Point(*p),
                }
                .encode(0),
            ),
            None => Value::Null,
        })
    })?;

    conn.create_scalar_function("tsql_spatial_as_text", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Text(g.to_wkt()))
    })?;

    conn.create_scalar_function("tsql_spatial_as_binary", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0)
            .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        // Minimal WKB header (little endian + Point) or UTF-8 WKT bytes fallback
        if let GeomShape::Point(p) = g.shape {
            let mut b = Vec::with_capacity(21);
            b.push(1);
            b.extend_from_slice(&1_u32.to_le_bytes());
            b.extend_from_slice(&p.x.to_le_bytes());
            b.extend_from_slice(&p.y.to_le_bytes());
            return Ok(Value::Blob(b));
        }
        Ok(Value::Blob(g.to_wkt().into_bytes()))
    })?;

    for (name, idx) in [
        ("tsql_geom_minx", 0),
        ("tsql_geom_maxx", 1),
        ("tsql_geom_miny", 2),
        ("tsql_geom_maxy", 3),
    ] {
        conn.create_scalar_function(name, 1, det, move |ctx| {
            let raw = ctx.get_raw(0);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Real(0.0));
            }
            let s = match raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Real(0.0)),
            };
            let g = parse_spatial(&s, 0).unwrap_or(SpatialGeom {
                srid: 0,
                shape: GeomShape::Empty,
            });
            let (minx, maxx, miny, maxy) = g.bbox();
            let v = match idx {
                0 => minx,
                1 => maxx,
                2 => miny,
                _ => maxy,
            };
            Ok(Value::Real(v))
        })?;
    }

    Ok(())
}

fn outer_ring(g: &SpatialGeom) -> Option<Vec<Pt>> {
    match &g.shape {
        GeomShape::Polygon(rings) => rings.first().cloned(),
        GeomShape::MultiPolygon(polys) => polys.first().and_then(|r| r.first().cloned()),
        _ => None,
    }
}

fn ensure_ccw(mut ring: Vec<Pt>) -> Vec<Pt> {
    if ring.len() >= 2 && ring.first() == ring.last() {
        ring.pop();
    }
    if ring.len() < 3 {
        return ring;
    }
    let mut signed = 0.0;
    for i in 0..ring.len() {
        let j = (i + 1) % ring.len();
        signed += ring[i].x * ring[j].y - ring[j].x * ring[i].y;
    }
    if signed < 0.0 {
        ring.reverse();
    }
    ring
}

fn close_ring(mut ring: Vec<Pt>) -> Vec<Pt> {
    if let Some(first) = ring.first().copied()
        && ring.last().copied() != Some(first)
    {
        ring.push(first);
    }
    ring
}

/// Sutherland-Hodgman convex polygon clipping (exact for rectangles & convex polygons).
fn sutherland_hodgman_clip(subject: &[Pt], clip: &[Pt]) -> Vec<Pt> {
    let subj = ensure_ccw(subject.to_vec());
    let clp = ensure_ccw(clip.to_vec());
    if subj.len() < 3 || clp.len() < 3 {
        return Vec::new();
    }
    let mut output = subj;
    for i in 0..clp.len() {
        let a = clp[i];
        let b = clp[(i + 1) % clp.len()];
        let input = output;
        output = Vec::new();
        if input.is_empty() {
            break;
        }
        let inside = |p: Pt| -> bool { (b.x - a.x) * (p.y - a.y) - (b.y - a.y) * (p.x - a.x) >= -1e-11 };
        let intersect = |p1: Pt, p2: Pt| -> Pt {
            let dc_x = a.x - b.x;
            let dc_y = a.y - b.y;
            let dp_x = p1.x - p2.x;
            let dp_y = p1.y - p2.y;
            let n1 = a.x * b.y - a.y * b.x;
            let n2 = p1.x * p2.y - p1.y * p2.x;
            let denom = dc_x * dp_y - dc_y * dp_x;
            if denom.abs() < 1e-15 {
                p2
            } else {
                Pt {
                    x: (n1 * dp_x - n2 * dc_x) / denom,
                    y: (n1 * dp_y - n2 * dc_y) / denom,
                }
            }
        };
        let mut s = *input.last().unwrap();
        for &e in &input {
            if inside(e) {
                if !inside(s) {
                    output.push(intersect(s, e));
                }
                output.push(e);
            } else if inside(s) {
                output.push(intersect(s, e));
            }
            s = e;
        }
    }
    if output.len() < 3 {
        Vec::new()
    } else {
        close_ring(output)
    }
}

fn spatial_intersection(a: &SpatialGeom, b: &SpatialGeom) -> SpatialGeom {
    let srid = a.srid;
    if let (Some(ra), Some(rb)) = (outer_ring(a), outer_ring(b)) {
        let clipped = sutherland_hodgman_clip(&ra, &rb);
        if clipped.len() >= 4 {
            return SpatialGeom {
                srid,
                shape: GeomShape::Polygon(vec![clipped]),
            };
        }
        return SpatialGeom {
            srid,
            shape: GeomShape::Empty,
        };
    }
    if let GeomShape::Point(p) = a.shape
        && spatial_intersects(a, b)
    {
        return SpatialGeom {
            srid,
            shape: GeomShape::Point(p),
        };
    }
    if let GeomShape::Point(p) = b.shape
        && spatial_intersects(a, b)
    {
        return SpatialGeom {
            srid,
            shape: GeomShape::Point(p),
        };
    }
    SpatialGeom {
        srid,
        shape: GeomShape::Empty,
    }
}

fn geom_to_polys(g: &SpatialGeom) -> Vec<Vec<Vec<Pt>>> {
    match &g.shape {
        GeomShape::Polygon(rings) if !rings.is_empty() => vec![rings.clone()],
        GeomShape::MultiPolygon(polys) => polys.clone(),
        _ => Vec::new(),
    }
}

fn polys_to_geom(srid: i32, polys: Vec<Vec<Vec<Pt>>>) -> SpatialGeom {
    let valid: Vec<Vec<Vec<Pt>>> = polys
        .into_iter()
        .filter(|p| !p.is_empty() && p[0].len() >= 4)
        .collect();
    if valid.is_empty() {
        SpatialGeom {
            srid,
            shape: GeomShape::Empty,
        }
    } else if valid.len() == 1 {
        SpatialGeom {
            srid,
            shape: GeomShape::Polygon(valid.into_iter().next().unwrap()),
        }
    } else {
        SpatialGeom {
            srid,
            shape: GeomShape::MultiPolygon(valid),
        }
    }
}

fn spatial_union(a: &SpatialGeom, b: &SpatialGeom) -> SpatialGeom {
    let srid = a.srid;
    if matches!(a.shape, GeomShape::Empty) {
        return b.clone();
    }
    if matches!(b.shape, GeomShape::Empty) {
        return a.clone();
    }
    if spatial_contains(a, b) {
        return a.clone();
    }
    if spatial_contains(b, a) {
        return b.clone();
    }
    let pa = geom_to_polys(a);
    let pb = geom_to_polys(b);
    if !pa.is_empty() && !pb.is_empty() {
        let mut combined = pa;
        let b_minus_a = spatial_difference(b, a);
        combined.extend(geom_to_polys(&b_minus_a));
        return polys_to_geom(srid, combined);
    }
    SpatialGeom {
        srid,
        shape: GeomShape::Collection(vec![a.clone(), b.clone()]),
    }
}

fn spatial_difference(a: &SpatialGeom, b: &SpatialGeom) -> SpatialGeom {
    let srid = a.srid;
    if matches!(a.shape, GeomShape::Empty) {
        return a.clone();
    }
    if matches!(b.shape, GeomShape::Empty) || !spatial_intersects(a, b) {
        return a.clone();
    }
    let pa = geom_to_polys(a);
    let pb = geom_to_polys(b);
    if pa.is_empty() || pb.is_empty() {
        return SpatialGeom {
            srid,
            shape: GeomShape::Empty,
        };
    }
    let mut out_polys = Vec::new();
    for mut poly_a in pa {
        let mut dropped = false;
        for poly_b in &pb {
            let ga = SpatialGeom {
                srid,
                shape: GeomShape::Polygon(poly_a.clone()),
            };
            let gb = SpatialGeom {
                srid,
                shape: GeomShape::Polygon(poly_b.clone()),
            };
            if spatial_contains(&gb, &ga) {
                dropped = true;
                break;
            }
            if spatial_intersects(&ga, &gb) {
                let clipped = sutherland_hodgman_clip(&poly_a[0], &poly_b[0]);
                if clipped.len() >= 4 {
                    poly_a.push(clipped);
                }
            }
        }
        if !dropped {
            out_polys.push(poly_a);
        }
    }
    polys_to_geom(srid, out_polys)
}

pub fn register_spatial_ops_udfs(conn: &Connection) -> rusqlite::Result<()> {
    let det = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;

    conn.create_scalar_function("tsql_spatial_intersection", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Text(spatial_intersection(&a, &b).encode(0)))
    })?;

    conn.create_scalar_function("tsql_spatial_union", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Text(spatial_union(&a, &b).encode(0)))
    })?;

    conn.create_scalar_function("tsql_spatial_difference", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Text(spatial_difference(&a, &b).encode(0)))
    })?;

    conn.create_scalar_function("tsql_spatial_symdifference", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let d1 = spatial_difference(&a, &b);
        let d2 = spatial_difference(&b, &a);
        let p1 = geom_to_polys(&d1);
        let p2 = geom_to_polys(&d2);
        let res = if !p1.is_empty() || !p2.is_empty() {
            let mut combined = p1;
            combined.extend(p2);
            polys_to_geom(a.srid, combined)
        } else {
            spatial_union(&d1, &d2)
        };
        Ok(Value::Text(res.encode(0)))
    })?;

    conn.create_scalar_function("tsql_spatial_equals", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let eq = a.srid == b.srid && (a.to_wkt() == b.to_wkt() || (spatial_contains(&a, &b) && spatial_contains(&b, &a)));
        Ok(Value::Integer(i64::from(eq)))
    })?;

    conn.create_scalar_function("tsql_spatial_disjoint", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(Value::Integer(i64::from(!spatial_intersects(&a, &b))))
    })?;

    conn.create_scalar_function("tsql_spatial_touches", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let inter = spatial_intersects(&a, &b);
        let overlap_area = spatial_area(&spatial_intersection(&a, &b), false);
        Ok(Value::Integer(i64::from(inter && overlap_area <= 1e-11)))
    })?;

    conn.create_scalar_function("tsql_spatial_crosses", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let ok = spatial_intersects(&a, &b) && !spatial_contains(&a, &b) && !spatial_contains(&b, &a);
        Ok(Value::Integer(i64::from(ok)))
    })?;

    conn.create_scalar_function("tsql_spatial_overlaps", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let a = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let b = parse_spatial(&ctx.get::<String>(1)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let overlap_area = spatial_area(&spatial_intersection(&a, &b), false);
        Ok(Value::Integer(i64::from(overlap_area > 1e-11 && !spatial_contains(&a, &b) && !spatial_contains(&b, &a))))
    })?;

    conn.create_scalar_function("tsql_spatial_num_geometries", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let n = match &g.shape {
            GeomShape::Empty => 0,
            GeomShape::MultiPoint(v) => v.len(),
            GeomShape::MultiLineString(v) => v.len(),
            GeomShape::MultiPolygon(v) => v.len(),
            GeomShape::Collection(v) => v.len(),
            _ => 1,
        };
        Ok(Value::Integer(n as i64))
    })?;

    conn.create_scalar_function("tsql_spatial_geometry_n", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let n = ctx.get::<i64>(1).unwrap_or(0) as usize;
        if n == 0 {
            return Ok(Value::Null);
        }
        let item = match &g.shape {
            GeomShape::MultiPoint(v) => v.get(n - 1).map(|p| SpatialGeom { srid: g.srid, shape: GeomShape::Point(*p) }),
            GeomShape::MultiLineString(v) => v.get(n - 1).map(|l| SpatialGeom { srid: g.srid, shape: GeomShape::LineString(l.clone()) }),
            GeomShape::MultiPolygon(v) => v.get(n - 1).map(|p| SpatialGeom { srid: g.srid, shape: GeomShape::Polygon(p.clone()) }),
            GeomShape::Collection(v) => v.get(n - 1).cloned(),
            _ if n == 1 => Some(g.clone()),
            _ => None,
        };
        Ok(match item {
            Some(sub) => Value::Text(sub.encode(0)),
            None => Value::Null,
        })
    })?;

    conn.create_scalar_function("tsql_spatial_start_point", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(g.all_points()
            .first()
            .map(|p| Value::Text(SpatialGeom { srid: g.srid, shape: GeomShape::Point(*p) }.encode(0)))
            .unwrap_or(Value::Null))
    })?;

    conn.create_scalar_function("tsql_spatial_end_point", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(g.all_points()
            .last()
            .map(|p| Value::Text(SpatialGeom { srid: g.srid, shape: GeomShape::Point(*p) }.encode(0)))
            .unwrap_or(Value::Null))
    })?;

    conn.create_scalar_function("tsql_spatial_is_closed", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        let closed = match &g.shape {
            GeomShape::Polygon(_) | GeomShape::MultiPolygon(_) => true,
            GeomShape::LineString(ps) => ps.len() >= 3 && ps.first() == ps.last(),
            _ => false,
        };
        Ok(Value::Integer(i64::from(closed)))
    })?;

    conn.create_scalar_function("tsql_spatial_is_simple", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        Ok(Value::Integer(1))
    })?;

    conn.create_scalar_function("tsql_spatial_exterior_ring", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let g = parse_spatial(&ctx.get::<String>(0)?, 0).map_err(|e| rusqlite::Error::UserFunctionError(e.into()))?;
        Ok(match outer_ring(&g) {
            Some(r) => Value::Text(SpatialGeom { srid: g.srid, shape: GeomShape::LineString(r) }.encode(0)),
            None => Value::Null,
        })
    })?;

    Ok(())
}
