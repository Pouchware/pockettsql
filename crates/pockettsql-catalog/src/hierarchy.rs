use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;
use rusqlite::types::{Value, ValueRef};

pub fn normalize_hierarchyid(s: &str) -> Result<String, String> {
    let t = s.trim();
    if t == "/" {
        return Ok("/".into());
    }
    if !t.starts_with('/') || !t.ends_with('/') {
        return Err(format!("Invalid hierarchyid path '{s}'."));
    }
    let inner = &t[1..t.len() - 1];
    let mut segs = Vec::new();
    for seg in inner.split('/') {
        if seg.is_empty() {
            return Err(format!("Invalid hierarchyid path '{s}'."));
        }
        let mut sub_parts = Vec::new();
        for p in seg.split('.') {
            let n: i64 = p
                .parse()
                .map_err(|_| format!("Invalid hierarchyid path '{s}'."))?;
            sub_parts.push(n.to_string());
        }
        segs.push(sub_parts.join("."));
    }
    Ok(format!("/{}/", segs.join("/")))
}

pub fn hid_get_level(path: &str) -> i64 {
    let norm = normalize_hierarchyid(path).unwrap_or_else(|_| "/".into());
    if norm == "/" {
        0
    } else {
        norm[1..norm.len() - 1].split('/').count() as i64
    }
}

pub fn hid_get_ancestor(path: &str, n: i64) -> Option<String> {
    if n < 0 {
        return None;
    }
    let norm = normalize_hierarchyid(path).ok()?;
    if n == 0 {
        return Some(norm);
    }
    let level = hid_get_level(&norm);
    if n > level {
        return None;
    }
    if n == level {
        return Some("/".into());
    }
    let segs: Vec<&str> = norm[1..norm.len() - 1].split('/').collect();
    let keep = (level - n) as usize;
    Some(format!("/{}/", segs[..keep].join("/")))
}

pub fn hid_is_descendant_of(node: &str, parent: &str) -> bool {
    let Ok(n) = normalize_hierarchyid(node) else {
        return false;
    };
    let Ok(p) = normalize_hierarchyid(parent) else {
        return false;
    };
    n == p || n.starts_with(&p)
}

pub fn hid_get_descendant(parent: &str, child1: Option<&str>, child2: Option<&str>) -> Result<String, String> {
    let p = normalize_hierarchyid(parent)?;
    let prefix = if p == "/" { "/" } else { &p };

    let last_seg = |c: &str| -> Result<Vec<i64>, String> {
        let nc = normalize_hierarchyid(c)?;
        if !nc.starts_with(&p) || nc == p {
            return Err(format!("'{c}' is not a direct child of '{parent}'."));
        }
        let rem = &nc[p.len()..nc.len() - 1];
        let seg = rem.split('/').next().unwrap_or("1");
        seg.split('.')
            .map(|x| x.parse::<i64>().map_err(|_| format!("Invalid child segment '{seg}'")))
            .collect()
    };

    let seg_str = match (child1, child2) {
        (None, None) => "1".to_string(),
        (Some(c1), None) => {
            let v1 = last_seg(c1)?;
            format!("{}", v1[0] + 1)
        }
        (None, Some(c2)) => {
            let v2 = last_seg(c2)?;
            format!("{}", v2[0] - 1)
        }
        (Some(c1), Some(c2)) => {
            let mut v1 = last_seg(c1)?;
            let v2 = last_seg(c2)?;
            if v1 >= v2 {
                return Err("child1 must precede child2 in GetDescendant.".into());
            }
            if v1.len() == 1 && v2.len() == 1 && v2[0] - v1[0] > 1 {
                format!("{}", v1[0] + 1)
            } else {
                v1.push(1);
                v1.iter().map(|n| n.to_string()).collect::<Vec<_>>().join(".")
            }
        }
    };

    Ok(format!("{prefix}{seg_str}/"))
}

pub fn hid_get_reparented(node: &str, old_root: &str, new_root: &str) -> Result<String, String> {
    let n = normalize_hierarchyid(node)?;
    let old = normalize_hierarchyid(old_root)?;
    let new = normalize_hierarchyid(new_root)?;
    if !n.starts_with(&old) {
        return Err(format!("'{node}' is not a descendant of '{old_root}'."));
    }
    if n == old {
        return Ok(new);
    }
    let suffix = &n[old.len()..];
    Ok(format!("{new}{suffix}"))
}

fn parse_hid_segments(raw: &str) -> Vec<Vec<i64>> {
    let t = raw.trim();
    if t == "/" || t.is_empty() {
        return Vec::new();
    }
    t.trim_matches('/')
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|seg| {
            seg.split('.')
                .map(|p| p.parse::<i64>().unwrap_or(0))
                .collect()
        })
        .collect()
}

pub fn compare_hierarchyid(a: &str, b: &str) -> std::cmp::Ordering {
    parse_hid_segments(a).cmp(&parse_hid_segments(b))
}

pub fn register_hierarchy_udfs(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_collation("TSQL_HIERARCHYID", compare_hierarchyid)?;
    conn.create_scalar_function(
        "tsql_hid_root",
        0,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |_| Ok(Value::Text("/".into())),
    )?;

    conn.create_scalar_function(
        "tsql_hid_parse",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(0);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let s = match raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Err(rusqlite::Error::UserFunctionError("Invalid hierarchyid".into())),
            };
            normalize_hierarchyid(&s)
                .map(Value::Text)
                .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
        },
    )?;

    conn.create_scalar_function(
        "tsql_hid_to_string",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(0);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let s = match raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Null),
            };
            normalize_hierarchyid(&s)
                .map(Value::Text)
                .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
        },
    )?;

    conn.create_scalar_function(
        "tsql_hid_get_level",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            let raw = ctx.get_raw(0);
            if matches!(raw, ValueRef::Null) {
                return Ok(Value::Null);
            }
            let s = match raw {
                ValueRef::Text(t) => String::from_utf8_lossy(t).into_owned(),
                _ => return Ok(Value::Null),
            };
            Ok(Value::Integer(hid_get_level(&s)))
        },
    )?;

    conn.create_scalar_function(
        "tsql_hid_get_ancestor",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let s: String = ctx.get(0)?;
            let n: i64 = ctx.get(1)?;
            Ok(match hid_get_ancestor(&s, n) {
                Some(a) => Value::Text(a),
                None => Value::Null,
            })
        },
    )?;

    conn.create_scalar_function(
        "tsql_hid_is_descendant_of",
        2,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let node: String = ctx.get(0)?;
            let parent: String = ctx.get(1)?;
            Ok(Value::Integer(if hid_is_descendant_of(&node, &parent) { 1 } else { 0 }))
        },
    )?;

    conn.create_scalar_function(
        "tsql_hid_get_descendant",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            if matches!(ctx.get_raw(0), ValueRef::Null) {
                return Ok(Value::Null);
            }
            let parent: String = ctx.get(0)?;
            let c1 = match ctx.get_raw(1) {
                ValueRef::Null => None,
                ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                _ => None,
            };
            let c2 = match ctx.get_raw(2) {
                ValueRef::Null => None,
                ValueRef::Text(t) => Some(String::from_utf8_lossy(t).into_owned()),
                _ => None,
            };
            hid_get_descendant(&parent, c1.as_deref(), c2.as_deref())
                .map(Value::Text)
                .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
        },
    )?;

    conn.create_scalar_function(
        "tsql_hid_get_reparented",
        3,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            if matches!(ctx.get_raw(0), ValueRef::Null)
                || matches!(ctx.get_raw(1), ValueRef::Null)
                || matches!(ctx.get_raw(2), ValueRef::Null)
            {
                return Ok(Value::Null);
            }
            let node: String = ctx.get(0)?;
            let old_root: String = ctx.get(1)?;
            let new_root: String = ctx.get(2)?;
            hid_get_reparented(&node, &old_root, &new_root)
                .map(Value::Text)
                .map_err(|e| rusqlite::Error::UserFunctionError(e.into()))
        },
    )?;

    Ok(())
}
