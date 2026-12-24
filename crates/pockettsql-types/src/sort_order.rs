//! The order of characters, measured on SQL Server. `sort_orders.tsv` has the
//! order of three generations of Windows collations, the letters that a
//! language moves, and the order of `varchar` text in the SQL collations.
//!
//! An order is a list of characters with the level that separates each one from
//! the character before it: `<` letter, `~` accent, `^` case, `_` width or kana,
//! `=` nothing. `@` names the character after which a language puts the next ones.
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::{LazyLock, RwLock};

const DATA: &str = include_str!("sort_orders.tsv");
const LEVELS: &str = "=_^~<";

/// The place of a character: letter, accent, case, width.
type Weight = [u16; 4];

#[derive(Debug, Clone, PartialEq)]
enum Unit {
    Weight(Weight),
    Ignored,
    /// A combining mark changes the accent of the letter before it.
    Mark(u16),
    /// A hyphen or an apostrophe counts only when all else is equal.
    Deferred(u16),
    /// The letters that the character stands for, and its place among their accents.
    Letters(Box<[char]>, u16),
}

type Sequence = (Box<[char]>, Weight);

#[derive(Debug, Default)]
pub(crate) struct Order {
    units: HashMap<char, Unit>,
    /// The weight of each character that never joins its neighbours, for speed.
    /// The others have zeros.
    alone: Box<[Weight]>,
    /// Several characters that sort as one letter, by the first one.
    sequences: HashMap<char, Vec<Sequence>>,
    composed: HashMap<(char, char), char>,
    /// SQL collations compare a shorter text as if spaces followed it.
    padding: Option<u16>,
}

/// The parts of the order that a collation compares.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Levels {
    pub accent: bool,
    pub case: bool,
    pub kana: bool,
    pub width: bool,
}

impl Levels {
    pub(crate) fn bits(self) -> u8 {
        [self.accent, self.case, self.kana, self.width].into_iter().fold(0, |bits, on| bits << 1 | u8::from(on))
    }

    /// Whether the fourth part of a weight counts: Hiragana or Katakana, or the width.
    fn counts_form(self, c: char) -> bool {
        if ('\u{3041}'..='\u{30FF}').contains(&c) { self.kana } else { self.width }
    }
}

fn code(text: &str) -> char {
    u32::from_str_radix(text, 16).ok().and_then(char::from_u32).expect("a code point in sort_orders.tsv")
}

fn codes(text: &str) -> Box<[char]> {
    text.split('+').map(code).collect()
}

fn range(text: &str) -> impl Iterator<Item = char> {
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    code(first)..=code(last)
}

fn line(name: &str, kind: &str) -> &'static str {
    DATA.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix('\t')?.strip_prefix(kind)?.strip_prefix('\t'))
        .unwrap_or_default()
}

fn list(name: &str, kind: &str) -> impl Iterator<Item = &'static str> {
    line(name, kind).split(',').filter(|item| !item.is_empty())
}

/// Each part of an order with its separator.
fn tokens(text: &str) -> impl Iterator<Item = (char, &str)> {
    let separator = |c: char| LEVELS.contains(c) || c == '@';
    let mut rest = text;
    std::iter::from_fn(move || {
        let first = rest.chars().next()?;
        let body = &rest[1..];
        let end = body.find(separator).unwrap_or(body.len());
        rest = &body[end..];
        Some((first, &body[..end]))
    })
}

type Entry = (Box<[char]>, usize);

fn entries(text: &str) -> Vec<Entry> {
    tokens(text).flat_map(|(level, body)| {
        let level = LEVELS.find(level).unwrap_or(0);
        let several: Vec<Box<[char]>> = if body.contains('+') {
            vec![codes(body)]
        } else {
            range(body).map(|c| [c].into()).collect()
        };
        several.into_iter().map(move |text| (text, level))
    }).collect()
}

/// Take the moved letters out of the base order and put them into their new places.
fn tailored(mut base: Vec<Entry>, changes: &str) -> Vec<Entry> {
    let mut groups: Vec<(Option<char>, Vec<Entry>)> = Vec::new();
    let mut from = 0;
    for (start, _) in changes.match_indices('@').chain([(changes.len(), "")]).skip(1) {
        let group = &changes[from..start];
        from = start;
        let end = group.find(|c| LEVELS.contains(c)).unwrap_or(group.len());
        groups.push(((end > 1).then(|| code(&group[1..end])), entries(&group[end..])));
    }
    let moved: std::collections::HashSet<char> = groups.iter().flat_map(|(_, list)| list)
        .filter_map(|(text, _)| if let [c] = **text { Some(c) } else { None }).collect();
    let mut level = 0;
    base.retain_mut(|(text, own)| {
        level = level.max(*own);
        if moved.contains(&text[0]) {
            return false;
        }
        *own = std::mem::take(&mut level);
        true
    });
    let mut places: HashMap<char, Vec<Entry>> = HashMap::new();
    let mut result = Vec::with_capacity(base.len() + moved.len());
    for (anchor, list) in groups {
        match anchor {
            Some(anchor) => places.entry(anchor).or_default().extend(list),
            None => result.extend(list),
        }
    }
    for entry in base {
        let added = if let [c] = *entry.0 { places.remove(&c) } else { None };
        result.push(entry);
        result.extend(added.into_iter().flatten());
    }
    result
}

fn weights(entries: Vec<Entry>) -> impl Iterator<Item = (Box<[char]>, Weight)> {
    let mut weight: Weight = [0, 1, 1, 1];
    entries.into_iter().map(move |(text, level)| {
        if let Some(part) = 4usize.checked_sub(level).filter(|part| *part < 4) {
            weight[part] += 1;
            weight[part + 1..].fill(1);
        }
        (text, weight)
    })
}

impl Order {
    fn read(family: &str) -> Self {
        if family.starts_with("SQL_") {
            return Self::of_sql_collation(line(family, "sql"));
        }
        // The phone book writes an umlaut as two letters.
        let own_letters = list(family, "expanded").filter(|_| family.parse::<u8>().is_err());
        let own = DATA.lines().find_map(|line| line.strip_prefix(family)?.strip_prefix('\t')?.split_once('\t'));
        let (base, changes) = own.unwrap_or(("80", ""));
        let mut order = Self::default();
        order.add(tailored(entries(line(base, "order")), changes));
        for c in list(base, "ignored").flat_map(range) {
            order.units.insert(c, Unit::Ignored);
        }
        order.units.entry('\0').or_insert(Unit::Ignored);
        for (i, (text, _)) in entries(line(base, "marks")).into_iter().enumerate() {
            order.units.entry(text[0]).or_insert(Unit::Mark(i as u16 + 0x1000));
        }
        for (i, c) in list(base, "deferred").map(code).enumerate() {
            order.units.entry(c).or_insert(Unit::Deferred(i as u16));
        }
        let expanded = |item: &str| {
            let (c, letters) = item.split_once('=')?;
            let (letters, accent) = letters.split_once(':').unwrap_or((letters, "0"));
            Some((code(c), Unit::Letters(codes(letters), accent.parse().unwrap_or(0))))
        };
        order.units.extend(own_letters.filter_map(expanded));
        for (c, unit) in list(base, "expanded").filter_map(expanded) {
            order.units.entry(c).or_insert(unit);
        }
        for item in list(base, "composed") {
            if let Some((c, parts)) = item.split_once('=') && let [letter, mark] = *codes(parts) {
                order.composed.insert((letter, mark), code(c));
            }
        }
        order.finish()
    }

    /// The table has the characters of one code page. The others follow in the
    /// order of Windows collations.
    fn of_sql_collation(text: &str) -> Self {
        let mut order = Self::default();
        order.add(entries(text));
        order.padding = match order.units.get(&' ') { Some(Unit::Weight(space)) => Some(space[0]), _ => None };
        let last = order.units.values().filter_map(|unit| match unit { Unit::Weight(w) => Some(w[0]), _ => None }).max();
        for (c, letters) in [('ß', ['s', 's']), ('æ', ['a', 'e']), ('Æ', ['A', 'E'])] {
            let same = |c: char| match order.units.get(&c) { Some(Unit::Weight(w)) => Some(w[0]), _ => None };
            if same(c).is_some_and(|w| same(letters[0]) == Some(w)) {
                order.units.insert(c, Unit::Letters(letters.into(), 1));
            }
        }
        let windows = Self::shared("Latin1_General");
        for (c, unit) in &windows.units {
            let mut unit = unit.clone();
            if let Unit::Weight(weight) = &mut unit {
                weight[0] = weight[0].saturating_add(last.unwrap_or(0));
            }
            order.units.entry(*c).or_insert(unit);
        }
        order.finish()
    }

    fn add(&mut self, entries: Vec<Entry>) {
        for (text, weight) in weights(entries) {
            if let [c] = *text {
                self.units.insert(c, Unit::Weight(weight));
            } else {
                self.sequences.entry(text[0]).or_default().push((text, weight));
            }
        }
    }

    fn finish(mut self) -> Self {
        for list in self.sequences.values_mut() {
            list.sort_by_key(|(text, _)| std::cmp::Reverse(text.len()));
        }
        let mut alone = vec![[0; 4]; 0x1_0000].into_boxed_slice();
        for (c, unit) in &self.units {
            if let Unit::Weight(weight) = unit
                && let Some(slot) = alone.get_mut(*c as usize)
                && !self.sequences.contains_key(c)
            {
                *slot = *weight;
            }
        }
        self.alone = alone;
        self
    }

    /// The order of a family of collations, such as `Turkish_100`.
    pub(crate) fn shared(family: &str) -> &'static Self {
        static KNOWN: LazyLock<RwLock<HashMap<String, &'static Order>>> = LazyLock::new(RwLock::default);
        if let Some(order) = KNOWN.read().ok().and_then(|known| known.get(family).copied()) {
            return order;
        }
        let order: &'static Self = Box::leak(Box::new(Self::read(family)));
        match KNOWN.write() {
            Ok(mut known) => known.entry(family.to_owned()).or_insert(order),
            Err(_) => order,
        }
    }

    fn unit(&self, c: char) -> Unit {
        // A character without an entry follows all others.
        self.units.get(&c).cloned().unwrap_or_else(|| {
            let n = c as u32;
            Unit::Weight([u16::MAX, (n >> 16) as u16 + 1, n as u16, 1])
        })
    }

    fn keys(&self, text: &str, levels: Levels) -> Keys {
        let chars: Vec<char> = text.chars().collect();
        let mut keys = Keys::default();
        let mut i = 0;
        while let Some(&first) = chars.get(i) {
            let sequence = self.sequences.get(&first).and_then(|list| {
                list.iter().find(|(text, _)| chars[i..].starts_with(text))
            });
            if let Some((text, weight)) = sequence {
                keys.push(*weight, first, levels);
                i += text.len();
                continue;
            }
            let mut c = first;
            while let Some(&whole) = chars.get(i + 1).and_then(|mark| self.composed.get(&(c, *mark))) {
                c = whole;
                i += 1;
            }
            match self.unit(c) {
                Unit::Weight(weight) => keys.push(weight, c, levels),
                Unit::Ignored => {}
                Unit::Mark(mark) => if levels.accent { keys.accents.push(mark) },
                Unit::Deferred(mark) => keys.deferred.extend([(i >> 16) as u16, i as u16, mark]),
                Unit::Letters(letters, accent) => {
                    for letter in letters {
                        if let Unit::Weight(weight) = self.unit(letter) {
                            keys.push(weight, letter, levels);
                        }
                    }
                    if accent != 0 && levels.accent {
                        keys.accents.push(accent + 0x800);
                    }
                }
            }
            i += 1;
        }
        keys.letters.extend(self.padding);
        keys
    }

    pub(crate) fn compare(&self, a: &str, b: &str, levels: Levels) -> Ordering {
        self.compare_alone(a, b, levels).unwrap_or_else(|| self.keys(a, levels).cmp(&self.keys(b, levels)))
    }

    /// `None` when a character near the first difference joins its neighbours.
    fn compare_alone(&self, a: &str, b: &str, levels: Levels) -> Option<Ordering> {
        let weight = |c: char| self.alone.get(c as usize).copied().filter(|weight| weight[0] != 0);
        let (mut left, mut right) = (a.chars(), b.chars());
        let (mut accent, mut case, mut width) = (Ordering::Equal, Ordering::Equal, Ordering::Equal);
        loop {
            let (x, y) = match (left.next(), right.next()) {
                (None, None) => return Some(accent.then(case).then(width)),
                (Some(c), None) => return Some(self.follows_end(weight(c)?)),
                (None, Some(c)) => return Some(self.follows_end(weight(c)?).reverse()),
                (Some(x), Some(y)) => (x, y),
            };
            let (p, q) = (weight(x)?, weight(y)?);
            if p[0] != q[0] {
                // A mark after the letter can make another letter of it.
                for next in [left.next(), right.next()].into_iter().flatten() {
                    weight(next)?;
                }
                return Some(p[0].cmp(&q[0]));
            }
            if x == y {
                continue;
            }
            if levels.accent {
                accent = accent.then(p[1].cmp(&q[1]));
            }
            if levels.case {
                case = case.then(p[2].cmp(&q[2]));
            }
            if levels.kana || levels.width {
                let counted = |c, weight: Weight| if levels.counts_form(c) { weight[3] } else { 0 };
                width = width.then(counted(x, p).cmp(&counted(y, q)));
            }
        }
    }

    /// The order of a text that goes on with this letter where the other one ends.
    fn follows_end(&self, weight: Weight) -> Ordering {
        self.padding.map_or(Ordering::Greater, |space| weight[0].cmp(&space).then(Ordering::Greater))
    }

    pub(crate) fn key(&self, text: &str, levels: Levels) -> String {
        let keys = self.keys(text, levels);
        // UTF-8 keeps the order of code points, which have a gap.
        let character = |n: u16| {
            let n = u32::from(n) + 1;
            char::from_u32(if n < 0xD800 { n } else { n + 0x800 }).unwrap_or(char::MAX)
        };
        let mut result = String::with_capacity(text.len() * 2);
        for level in [keys.letters, keys.accents, keys.cases, keys.widths, keys.deferred] {
            result.extend(level.into_iter().map(character));
            result.push('\0');
        }
        result
    }

    pub(crate) fn letters(&self, c: char, levels: Levels) -> Option<&[char]> {
        match self.units.get(&c) {
            Some(Unit::Letters(letters, accent)) if *accent == 0 || !levels.accent => Some(letters),
            _ => None,
        }
    }

    /// One character for all characters that are equal, in their order.
    pub(crate) fn places(&self, levels: Levels) -> HashMap<char, char> {
        let mut all: Vec<([u16; 5], char)> = self.units.iter().map(|(c, unit)| {
            let key = match unit {
                Unit::Weight(weight) => {
                    let mut keys = Keys::default();
                    keys.push(*weight, *c, levels);
                    [1, weight[0], keys.accents.first().copied().unwrap_or(0),
                        keys.cases.first().copied().unwrap_or(0), keys.widths.first().copied().unwrap_or(0)]
                }
                Unit::Letters(letters, accent) => {
                    let first = match self.units.get(&letters[0]) { Some(Unit::Weight(w)) => *w, _ => [0; 4] };
                    [1, first[0], u16::MAX, *c as u16, *accent]
                }
                _ => [0, *c as u16, 0, 0, 0],
            };
            (key, *c)
        }).collect();
        all.sort_unstable();
        let mut place = 0;
        let mut last = None;
        all.into_iter().map(|(key, c)| {
            if last != Some(key) {
                place += 1;
                last = Some(key);
            }
            (c, char::from_u32(if place < 0xD800 { place } else { place + 0x800 }).unwrap_or(c))
        }).collect()
    }
}

#[derive(Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Keys {
    letters: Vec<u16>,
    accents: Vec<u16>,
    cases: Vec<u16>,
    widths: Vec<u16>,
    deferred: Vec<u16>,
}

impl Keys {
    fn push(&mut self, weight: Weight, c: char, levels: Levels) {
        self.letters.push(weight[0]);
        if levels.accent {
            self.accents.push(weight[1]);
        }
        if levels.case {
            self.cases.push(weight[2]);
        }
        if levels.kana || levels.width {
            self.widths.push(if levels.counts_form(c) { weight[3] } else { 0 });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_quick_comparison_agrees_with_the_keys() {
        let letters: Vec<char> = "aAbcChHsSzZyYéÉäæßşŞıİ -'_1\t\u{301}ǆǉþカか".chars().collect();
        let mut seed = 7u32;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % n
        };
        let families = ["Latin1_General", "Turkish", "Czech", "Hungarian_100", "Danish_Norwegian", "SQL_Latin1_General_CP1"];
        for family in families {
            let order = Order::shared(family);
            let mut quick = 0;
            for round in 0..20_000 {
                let on = |bit: usize| round >> bit & 1 == 1;
                let levels = Levels { accent: on(0), case: on(1), kana: on(2), width: on(3) };
                let mut word = || (0..next(5)).map(|_| letters[next(letters.len())]).collect::<String>();
                let (a, b) = (word(), word());
                if let Some(result) = order.compare_alone(&a, &b, levels) {
                    quick += 1;
                    assert_eq!(result, order.keys(&a, levels).cmp(&order.keys(&b, levels)), "{family} {a:?} {b:?}");
                }
            }
            assert!(quick > 1_000, "{family} {quick}");
        }
    }
}
