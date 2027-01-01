//! The order of characters, measured on SQL Server. `sort_orders.tsv` has the
//! order of three generations of Windows collations, the letters that a
//! language moves, and the order of `varchar` text in the SQL collations.
//!
//! An order is a list of characters with the level that separates each one from
//! the character before it: `<` letter, `~` accent, `^` case, `_` width or kana,
//! `=` nothing. `@` names the character after which a language puts the next ones.
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, OnceLock, RwLock};

const DATA: &str = include_str!("sort_orders.tsv");
const LEVELS: &str = "=_^~<";
const BMP_LEN: usize = 0x1_0000;
const BITSET_LEN: usize = BMP_LEN / 64;

const SS: [char; 2] = ['s', 's'];
const AE_LOWER: [char; 2] = ['a', 'e'];
const AE_UPPER: [char; 2] = ['A', 'E'];

/// The place of a character: letter, accent, case, width.
type Weight = [u16; 4];

/// Up to 3 characters stored inline (every sequence and expansion in `sort_orders.tsv` has len <= 3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SmallChars {
    chars: [char; 3],
    len: u8,
}

impl SmallChars {
    #[inline]
    fn from_pair(a: char, b: char) -> Self {
        Self { chars: [a, b, '\0'], len: 2 }
    }

    fn from_codes(text: &str) -> Self {
        let mut chars = ['\0'; 3];
        let mut len = 0usize;
        for part in text.split('+') {
            assert!(len < chars.len(), "sort_orders.tsv sequence exceeds 3 chars: {text}");
            chars[len] = code(part);
            len += 1;
        }
        Self { chars, len: len as u8 }
    }

    #[inline]
    fn as_slice(&self) -> &[char] {
        &self.chars[..usize::from(self.len)]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unit {
    Weight(Weight),
    Ignored,
    /// A combining mark changes the accent of the letter before it.
    Mark(u16),
    /// A hyphen or an apostrophe counts only when all else is equal.
    Deferred(u16),
    /// The letters that the character stands for, and its place among their accents.
    Letters(SmallChars, u16),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Special {
    Weight(Weight),
    Mark(u16),
    Deferred(u16),
    Letters(SmallChars, u16),
}

impl Special {
    #[inline]
    fn into_unit(self) -> Unit {
        match self {
            Self::Weight(w) => Unit::Weight(w),
            Self::Mark(m) => Unit::Mark(m),
            Self::Deferred(d) => Unit::Deferred(d),
            Self::Letters(letters, accent) => Unit::Letters(letters, accent),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Sequence {
    text: SmallChars,
    weight: Weight,
}

/// Compact BMP table mapping each character to its equivalence-class ordinal.
/// Zero means the character is not in the collation table and maps to itself.
#[derive(Debug)]
pub(crate) struct Places {
    bmp: Box<[u16]>,
}

impl Places {
    #[inline]
    pub(crate) fn get(&self, c: char) -> char {
        let cp = c as usize;
        if cp < self.bmp.len() {
            let place = self.bmp[cp];
            if place != 0 {
                let p = u32::from(place);
                return char::from_u32(if p < 0xD800 { p } else { p + 0x800 }).unwrap_or(c);
            }
        }
        c
    }
}

#[derive(Debug)]
pub(crate) struct WindowsOrder {
    /// The weight of each BMP character that never joins its neighbours.
    /// Zero (`[0; 4]`) means ignored, special, sequence-starter, or unassigned.
    alone: Box<[Weight; BMP_LEN]>,
    /// BMP ignored-character bitset (8 KiB).
    ignored: Box<[u64; BITSET_LEN]>,
    /// Sorted `(char, Special)` for marks, deferred, expanded letters, and sequence starters.
    specials: Box<[(char, Special)]>,
    /// Multi-character sequences sorted by `(first_char, Reverse(len))`.
    sequences: Box<[Sequence]>,
    /// Sorted `((letter, mark), composed)` pairs.
    composed: Box<[((char, char), char)]>,
}

#[derive(Debug)]
pub(crate) struct SqlOrder {
    /// Weights of code points `< 256` defined by the SQL sort order (2 KiB L1-resident).
    /// Zero (`[0; 4]`) means either expanded (`expanded_mask`) or deferred to `base`.
    latin1: [Weight; 256],
    /// Sorted `(char, Weight)` for SQL sort order code points `>= 256`.
    extra: Box<[(char, Weight)]>,
    /// Bit 0: `'ß' -> "ss"`, bit 1: `'æ' -> "ae"`, bit 2: `'Æ' -> "AE"` (accent 1).
    expanded_mask: u8,
    /// SQL collations compare a shorter text as if spaces followed it.
    padding: Option<u16>,
    /// Max primary weight in the SQL table, saturating-added to `base` fallback weights.
    last: u16,
    /// Lazy fallback to `Latin1_General` for characters outside this SQL code page.
    base: OnceLock<&'static WindowsOrder>,
}

#[derive(Debug)]
pub(crate) enum Order {
    Windows(WindowsOrder),
    Sql(Box<SqlOrder>),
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
        [self.accent, self.case, self.kana, self.width]
            .into_iter()
            .fold(0, |bits, on| bits << 1 | u8::from(on))
    }

    /// Whether the fourth part of a weight counts: Hiragana or Katakana, or the width.
    #[inline]
    fn counts_form(self, c: char) -> bool {
        if ('\u{3041}'..='\u{30FF}').contains(&c) { self.kana } else { self.width }
    }
}

#[inline]
fn code(text: &str) -> char {
    u32::from_str_radix(text, 16)
        .ok()
        .and_then(char::from_u32)
        .expect("a code point in sort_orders.tsv")
}

#[inline]
fn range(text: &str) -> impl Iterator<Item = char> {
    let (first, last) = text.split_once('-').unwrap_or((text, text));
    code(first)..=code(last)
}

fn line(name: &str, kind: &str) -> &'static str {
    DATA.lines()
        .find_map(|line| {
            line.strip_prefix(name)?
                .strip_prefix('\t')?
                .strip_prefix(kind)?
                .strip_prefix('\t')
        })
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

#[derive(Clone, Copy)]
struct Entry {
    chars: [char; 3],
    len: u8,
    level: u8,
}

impl Entry {
    #[inline]
    fn single(c: char, level: u8) -> Self {
        Self { chars: [c, '\0', '\0'], len: 1, level }
    }

    #[inline]
    fn from_small(sc: SmallChars, level: u8) -> Self {
        Self { chars: sc.chars, len: sc.len, level }
    }

    #[inline]
    fn as_small(self) -> SmallChars {
        SmallChars { chars: self.chars, len: self.len }
    }
}

fn entries_into(text: &str, out: &mut Vec<Entry>) {
    for (sep, body) in tokens(text) {
        let level = LEVELS.find(sep).unwrap_or(0) as u8;
        if body.contains('+') {
            out.push(Entry::from_small(SmallChars::from_codes(body), level));
        } else {
            for c in range(body) {
                out.push(Entry::single(c, level));
            }
        }
    }
}

fn entries(text: &str) -> Vec<Entry> {
    let mut out = Vec::new();
    entries_into(text, &mut out);
    out
}

/// Take the moved letters out of the base order and put them into their new places.
fn tailored(mut base: Vec<Entry>, changes: &str) -> Vec<Entry> {
    if changes.is_empty() {
        return base;
    }
    let mut groups: Vec<(Option<char>, Vec<Entry>)> = Vec::new();
    let mut from = 0;
    for (start, _) in changes.match_indices('@').chain([(changes.len(), "")]).skip(1) {
        let group = &changes[from..start];
        from = start;
        let end = group.find(|c| LEVELS.contains(c)).unwrap_or(group.len());
        groups.push(((end > 1).then(|| code(&group[1..end])), entries(&group[end..])));
    }
    let moved: HashSet<char> = groups
        .iter()
        .flat_map(|(_, list)| list)
        .filter_map(|e| (e.len == 1).then_some(e.chars[0]))
        .collect();
    let mut level = 0u8;
    base.retain_mut(|entry| {
        level = level.max(entry.level);
        if moved.contains(&entry.chars[0]) {
            return false;
        }
        entry.level = std::mem::take(&mut level);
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
        let added = (entry.len == 1).then(|| places.remove(&entry.chars[0])).flatten();
        result.push(entry);
        result.extend(added.into_iter().flatten());
    }
    result
}

fn for_each_weight(entries: impl IntoIterator<Item = Entry>, mut f: impl FnMut(Entry, Weight)) {
    let mut weight: Weight = [0, 1, 1, 1];
    for entry in entries {
        if let Some(part) = 4usize.checked_sub(usize::from(entry.level)).filter(|part| *part < 4) {
            weight[part] += 1;
            weight[part + 1..].fill(1);
        }
        f(entry, weight);
    }
}

#[inline]
fn set_bit(bits: &mut [u64; BITSET_LEN], c: char) {
    let cp = c as usize;
    if cp < BMP_LEN {
        bits[cp >> 6] |= 1u64 << (cp & 63);
    }
}

#[inline]
fn clear_bit(bits: &mut [u64; BITSET_LEN], c: char) {
    let cp = c as usize;
    if cp < BMP_LEN {
        bits[cp >> 6] &= !(1u64 << (cp & 63));
    }
}

#[inline]
fn test_bit(bits: &[u64; BITSET_LEN], c: char) -> bool {
    let cp = c as usize;
    cp < BMP_LEN && (bits[cp >> 6] >> (cp & 63)) & 1 != 0
}

#[inline]
fn fallback_unit(c: char) -> Unit {
    let n = c as u32;
    Unit::Weight([u16::MAX, (n >> 16) as u16 + 1, n as u16, 1])
}

#[inline]
fn place_key_for_weight(weight: Weight, c: char, levels: Levels) -> [u16; 5] {
    [
        1,
        weight[0],
        if levels.accent { weight[1] } else { 0 },
        if levels.case { weight[2] } else { 0 },
        if (levels.kana || levels.width) && levels.counts_form(c) { weight[3] } else { 0 },
    ]
}

fn build_places(mut all: Vec<([u16; 5], char)>) -> Places {
    all.sort_unstable();
    let mut bmp = vec![0u16; BMP_LEN].into_boxed_slice();
    let mut place = 0u32;
    let mut last = None;
    for (key, c) in all {
        if last != Some(key) {
            place += 1;
            last = Some(key);
        }
        let cp = c as usize;
        debug_assert!(cp < BMP_LEN, "non-BMP char in places: U+{cp:X}");
        debug_assert!(place <= u32::from(u16::MAX), "place overflow: {place}");
        if cp < BMP_LEN {
            bmp[cp] = place as u16;
        }
    }
    Places { bmp }
}

impl WindowsOrder {
    fn read(family: &str) -> Self {
        // The phone book writes an umlaut as two letters.
        let own_letters = list(family, "expanded").filter(|_| family.parse::<u8>().is_err());
        let own = DATA
            .lines()
            .find_map(|line| line.strip_prefix(family)?.strip_prefix('\t')?.split_once('\t'));
        let (base, changes) = own.unwrap_or(("80", ""));

        let mut alone: Box<[Weight; BMP_LEN]> = vec![[0u16; 4]; BMP_LEN]
            .into_boxed_slice()
            .try_into()
            .expect("BMP weight table length");
        let mut ignored: Box<[u64; BITSET_LEN]> = vec![0u64; BITSET_LEN]
            .into_boxed_slice()
            .try_into()
            .expect("BMP ignored bitset length");
        let mut specials_map: HashMap<char, Special> = HashMap::new();
        let mut sequences_vec: Vec<Sequence> = Vec::new();

        let mut base_entries = Vec::with_capacity(60_000);
        entries_into(line(base, "order"), &mut base_entries);
        let ordered = tailored(base_entries, changes);
        for_each_weight(ordered, |entry, weight| {
            if entry.len == 1 {
                let c = entry.chars[0];
                let cp = c as usize;
                if cp < BMP_LEN {
                    alone[cp] = weight;
                } else {
                    specials_map.insert(c, Special::Weight(weight));
                }
            } else {
                sequences_vec.push(Sequence { text: entry.as_small(), weight });
            }
        });

        let has_unit = |alone: &[Weight; BMP_LEN],
                        ignored: &[u64; BITSET_LEN],
                        specials: &HashMap<char, Special>,
                        c: char|
         -> bool {
            let cp = c as usize;
            (cp < BMP_LEN && alone[cp][0] != 0)
                || test_bit(ignored, c)
                || specials.contains_key(&c)
        };

        for c in list(base, "ignored").flat_map(range) {
            let cp = c as usize;
            if cp < BMP_LEN {
                alone[cp] = [0; 4];
            }
            specials_map.remove(&c);
            set_bit(&mut ignored, c);
        }
        if !has_unit(&alone, &ignored, &specials_map, '\0') {
            set_bit(&mut ignored, '\0');
        }
        for (i, entry) in entries(line(base, "marks")).into_iter().enumerate() {
            let c = entry.chars[0];
            if !has_unit(&alone, &ignored, &specials_map, c) {
                specials_map.insert(c, Special::Mark(i as u16 + 0x1000));
            }
        }
        for (i, c) in list(base, "deferred").map(code).enumerate() {
            if !has_unit(&alone, &ignored, &specials_map, c) {
                specials_map.insert(c, Special::Deferred(i as u16));
            }
        }
        let expanded = |item: &str| {
            let (c, letters) = item.split_once('=')?;
            let (letters, accent) = letters.split_once(':').unwrap_or((letters, "0"));
            Some((
                code(c),
                Special::Letters(SmallChars::from_codes(letters), accent.parse().unwrap_or(0)),
            ))
        };
        for (c, spec) in own_letters.filter_map(expanded) {
            let cp = c as usize;
            if cp < BMP_LEN {
                alone[cp] = [0; 4];
            }
            clear_bit(&mut ignored, c);
            specials_map.insert(c, spec);
        }
        for (c, spec) in list(base, "expanded").filter_map(expanded) {
            if !has_unit(&alone, &ignored, &specials_map, c) {
                specials_map.insert(c, spec);
            }
        }

        let mut composed_vec: Vec<((char, char), char)> = list(base, "composed")
            .filter_map(|item| {
                let (c, parts) = item.split_once('=')?;
                let sc = SmallChars::from_codes(parts);
                (sc.len == 2).then(|| ((sc.chars[0], sc.chars[1]), code(c)))
            })
            .collect();
        // Stable sort + keep last value per key to preserve HashMap::insert semantics.
        composed_vec.sort_by_key(|&(pair, _)| pair);
        let mut write = 0usize;
        for read in 0..composed_vec.len() {
            if write > 0 && composed_vec[write - 1].0 == composed_vec[read].0 {
                composed_vec[write - 1] = composed_vec[read];
            } else {
                composed_vec[write] = composed_vec[read];
                write += 1;
            }
        }
        composed_vec.truncate(write);

        // Sort sequences by (first_char, Reverse(len)) stably so longest match wins.
        sequences_vec.sort_by_key(|s| (s.text.chars[0], std::cmp::Reverse(s.text.len)));
        for seq in &sequences_vec {
            let c = seq.text.chars[0];
            let cp = c as usize;
            if cp < BMP_LEN && alone[cp][0] != 0 {
                let w = alone[cp];
                alone[cp] = [0; 4];
                specials_map.insert(c, Special::Weight(w));
            }
        }

        let mut specials: Vec<(char, Special)> = specials_map.into_iter().collect();
        specials.sort_unstable_by_key(|&(c, _)| c);

        Self {
            alone,
            ignored,
            specials: specials.into_boxed_slice(),
            sequences: sequences_vec.into_boxed_slice(),
            composed: composed_vec.into_boxed_slice(),
        }
    }

    #[inline]
    fn alone_weight(&self, c: char) -> Option<Weight> {
        let cp = c as usize;
        if cp < BMP_LEN {
            let w = self.alone[cp];
            if w[0] != 0 {
                return Some(w);
            }
        }
        None
    }

    #[inline]
    fn existing_weight(&self, c: char) -> Option<Weight> {
        if let Some(w) = self.alone_weight(c) {
            return Some(w);
        }
        self.specials
            .binary_search_by_key(&c, |&(k, _)| k)
            .ok()
            .and_then(|idx| match self.specials[idx].1 {
                Special::Weight(w) => Some(w),
                _ => None,
            })
    }

    #[inline]
    fn unit(&self, c: char) -> Unit {
        let cp = c as usize;
        if cp < BMP_LEN {
            let w = self.alone[cp];
            if w[0] != 0 {
                return Unit::Weight(w);
            }
            if (self.ignored[cp >> 6] >> (cp & 63)) & 1 != 0 {
                return Unit::Ignored;
            }
        }
        match self.specials.binary_search_by_key(&c, |&(k, _)| k) {
            Ok(idx) => self.specials[idx].1.into_unit(),
            Err(_) => fallback_unit(c),
        }
    }

    #[inline]
    fn match_sequence(&self, chars: &[char]) -> Option<(usize, Weight)> {
        if self.sequences.is_empty() {
            return None;
        }
        let first = chars[0];
        let start = self.sequences.partition_point(|s| s.text.chars[0] < first);
        for seq in &self.sequences[start..] {
            if seq.text.chars[0] != first {
                break;
            }
            let slice = seq.text.as_slice();
            if chars.starts_with(slice) {
                return Some((slice.len(), seq.weight));
            }
        }
        None
    }

    #[inline]
    fn composed_of(&self, letter: char, mark: char) -> Option<char> {
        self.composed
            .binary_search_by_key(&(letter, mark), |&(pair, _)| pair)
            .ok()
            .map(|idx| self.composed[idx].1)
    }

    fn keys(&self, text: &str, levels: Levels) -> Keys {
        let chars: Vec<char> = text.chars().collect();
        let mut keys = Keys::default();
        let mut i = 0;
        while let Some(&first) = chars.get(i) {
            if let Some((len, weight)) = self.match_sequence(&chars[i..]) {
                keys.push(weight, first, levels);
                i += len;
                continue;
            }
            let mut c = first;
            while let Some(&mark) = chars.get(i + 1)
                && let Some(whole) = self.composed_of(c, mark)
            {
                c = whole;
                i += 1;
            }
            match self.unit(c) {
                Unit::Weight(weight) => keys.push(weight, c, levels),
                Unit::Ignored => {}
                Unit::Mark(mark) => {
                    if levels.accent {
                        keys.accents.push(mark);
                    }
                }
                Unit::Deferred(mark) => keys.deferred.extend([(i >> 16) as u16, i as u16, mark]),
                Unit::Letters(letters, accent) => {
                    for &letter in letters.as_slice() {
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
        keys
    }

    /// `None` when a character near the first difference joins its neighbours.
    /// [`Self::compare_alone`] for ASCII.
    fn compare_ascii(&self, a: &[u8], b: &[u8], levels: Levels) -> Option<Ordering> {
        let weight = |c: u8| Some(self.alone[usize::from(c)]).filter(|w| w[0] != 0);
        let (mut accent, mut case) = (Ordering::Equal, Ordering::Equal);
        for (at, (&x, &y)) in a.iter().zip(b).enumerate() {
            let p = weight(x)?;
            if x == y {
                continue;
            }
            let q = weight(y)?;
            if p[0] != q[0] {
                for &next in [a.get(at + 1), b.get(at + 1)].into_iter().flatten() {
                    weight(next)?;
                }
                return Some(p[0].cmp(&q[0]));
            }
            if levels.accent {
                accent = accent.then(p[1].cmp(&q[1]));
            }
            if levels.case {
                case = case.then(p[2].cmp(&q[2]));
            }
        }
        if let Some(&next) = a.get(b.len()).or_else(|| b.get(a.len())) {
            weight(next)?;
        }
        Some(a.len().cmp(&b.len()).then(accent).then(case))
    }

    fn compare_alone(&self, a: &str, b: &str, levels: Levels) -> Option<Ordering> {
        let (mut left, mut right) = (a.chars(), b.chars());
        let (mut accent, mut case, mut width) = (Ordering::Equal, Ordering::Equal, Ordering::Equal);
        loop {
            let (x, y) = match (left.next(), right.next()) {
                (None, None) => return Some(accent.then(case).then(width)),
                (Some(c), None) => {
                    self.alone_weight(c)?;
                    return Some(Ordering::Greater);
                }
                (None, Some(c)) => {
                    self.alone_weight(c)?;
                    return Some(Ordering::Less);
                }
                (Some(x), Some(y)) => (x, y),
            };
            let (p, q) = (self.alone_weight(x)?, self.alone_weight(y)?);
            if p[0] != q[0] {
                // A mark after the letter can make another letter of it.
                for next in [left.next(), right.next()].into_iter().flatten() {
                    self.alone_weight(next)?;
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

    #[inline]
    fn letters(&self, c: char, levels: Levels) -> Option<&[char]> {
        let cp = c as usize;
        if cp < BMP_LEN && self.alone[cp][0] != 0 {
            return None;
        }
        let idx = self.specials.binary_search_by_key(&c, |&(k, _)| k).ok()?;
        match &self.specials[idx].1 {
            Special::Letters(letters, accent) if *accent == 0 || !levels.accent => {
                Some(letters.as_slice())
            }
            _ => None,
        }
    }

    fn places(&self, levels: Levels) -> Places {
        let mut all: Vec<([u16; 5], char)> = Vec::with_capacity(64_000);
        for cp in 0..BMP_LEN {
            let w = self.alone[cp];
            if w[0] != 0 {
                if let Some(c) = char::from_u32(cp as u32) {
                    all.push((place_key_for_weight(w, c, levels), c));
                }
            } else if (self.ignored[cp >> 6] >> (cp & 63)) & 1 != 0
                && let Some(c) = char::from_u32(cp as u32)
            {
                all.push(([0, cp as u16, 0, 0, 0], c));
            }
        }
        for &(c, spec) in &self.specials {
            let key = match spec {
                Special::Weight(w) => place_key_for_weight(w, c, levels),
                Special::Letters(letters, accent) => {
                    let first = self.existing_weight(letters.chars[0]).unwrap_or([0; 4]);
                    [1, first[0], u16::MAX, c as u16, accent]
                }
                Special::Mark(_) | Special::Deferred(_) => [0, c as u16, 0, 0, 0],
            };
            all.push((key, c));
        }
        build_places(all)
    }
}

impl SqlOrder {
    /// The table has the characters of one code page. The others follow in the
    /// order of Windows collations (`Latin1_General`), loaded lazily on demand.
    fn of_sql_collation(text: &str) -> Self {
        let mut latin1 = [[0u16; 4]; 256];
        let mut extra_vec: Vec<(char, Weight)> = Vec::new();
        let mut last = 0u16;
        for_each_weight(entries(text), |entry, weight| {
            debug_assert_eq!(entry.len, 1, "SQL sort orders only contain single chars");
            let c = entry.chars[0];
            last = last.max(weight[0]);
            let cp = c as usize;
            if cp < 256 {
                latin1[cp] = weight;
            } else {
                extra_vec.push((c, weight));
            }
        });
        extra_vec.sort_by_key(|&(c, _)| c);
        let mut write = 0usize;
        for read in 0..extra_vec.len() {
            if write > 0 && extra_vec[write - 1].0 == extra_vec[read].0 {
                extra_vec[write - 1] = extra_vec[read];
            } else {
                extra_vec[write] = extra_vec[read];
                write += 1;
            }
        }
        extra_vec.truncate(write);

        let padding = (latin1[' ' as usize][0] != 0).then_some(latin1[' ' as usize][0]);
        let mut expanded_mask = 0u8;
        for (bit, c, first) in [(1u8, 'ß', 's'), (2u8, 'æ', 'a'), (4u8, 'Æ', 'A')] {
            let wc = latin1[c as usize][0];
            let wf = latin1[first as usize][0];
            if wc != 0 && wc == wf {
                latin1[c as usize] = [0; 4];
                expanded_mask |= bit;
            }
        }

        Self {
            latin1,
            extra: extra_vec.into_boxed_slice(),
            expanded_mask,
            padding,
            last,
            base: OnceLock::new(),
        }
    }

    #[inline]
    fn base(&self) -> &'static WindowsOrder {
        self.base.get_or_init(|| match Order::shared("Latin1_General") {
            Order::Windows(w) => w,
            Order::Sql(_) => unreachable!("Latin1_General is a Windows collation"),
        })
    }

    #[inline]
    fn expanded_of(&self, c: char) -> Option<&'static [char]> {
        match c {
            'ß' if self.expanded_mask & 1 != 0 => Some(&SS[..]),
            'æ' if self.expanded_mask & 2 != 0 => Some(&AE_LOWER[..]),
            'Æ' if self.expanded_mask & 4 != 0 => Some(&AE_UPPER[..]),
            _ => None,
        }
    }

    #[inline]
    fn owns_char(&self, c: char) -> bool {
        let cp = c as usize;
        if cp < 256 {
            self.latin1[cp][0] != 0 || self.expanded_of(c).is_some()
        } else {
            self.extra.binary_search_by_key(&c, |&(k, _)| k).is_ok()
        }
    }

    #[inline]
    fn shift(&self, mut w: Weight) -> Weight {
        w[0] = w[0].saturating_add(self.last);
        w
    }

    #[inline]
    fn alone_weight(&self, c: char) -> Option<Weight> {
        let cp = c as usize;
        if cp < 256 {
            let w = self.latin1[cp];
            if w[0] != 0 {
                return Some(w);
            }
            if self.expanded_of(c).is_some() {
                return None;
            }
        } else if let Ok(idx) = self.extra.binary_search_by_key(&c, |&(k, _)| k) {
            return Some(self.extra[idx].1);
        }
        self.base().alone_weight(c).map(|bw| self.shift(bw))
    }

    #[inline]
    fn existing_weight(&self, c: char) -> Option<Weight> {
        let cp = c as usize;
        if cp < 256 {
            let w = self.latin1[cp];
            if w[0] != 0 {
                return Some(w);
            }
            if self.expanded_of(c).is_some() {
                return None;
            }
        } else if let Ok(idx) = self.extra.binary_search_by_key(&c, |&(k, _)| k) {
            return Some(self.extra[idx].1);
        }
        self.base().existing_weight(c).map(|bw| self.shift(bw))
    }

    #[inline]
    fn unit(&self, c: char) -> Unit {
        let cp = c as usize;
        if cp < 256 {
            let w = self.latin1[cp];
            if w[0] != 0 {
                return Unit::Weight(w);
            }
            if let Some(letters) = self.expanded_of(c) {
                return Unit::Letters(SmallChars::from_pair(letters[0], letters[1]), 1);
            }
        } else if let Ok(idx) = self.extra.binary_search_by_key(&c, |&(k, _)| k) {
            return Unit::Weight(self.extra[idx].1);
        }
        match self.base().unit(c) {
            Unit::Weight(w) => Unit::Weight(self.shift(w)),
            other => other,
        }
    }

    /// The order of a text that goes on with this letter where the other one ends.
    #[inline]
    fn follows_end(&self, weight: Weight) -> Ordering {
        self.padding.map_or(Ordering::Greater, |space| weight[0].cmp(&space).then(Ordering::Greater))
    }

    /// Fast L1-resident ASCII comparison over the 2 KiB `latin1` table.
    #[inline]
    fn compare_ascii(&self, a: &str, b: &str, levels: Levels) -> Option<Ordering> {
        let (mut left, mut right) = (a.bytes(), b.bytes());
        let (mut accent, mut case, mut width) = (Ordering::Equal, Ordering::Equal, Ordering::Equal);
        loop {
            let (x, y) = match (left.next(), right.next()) {
                (None, None) => return Some(accent.then(case).then(width)),
                (Some(c), None) => {
                    let w = self.latin1[usize::from(c)];
                    return (w[0] != 0).then(|| self.follows_end(w));
                }
                (None, Some(c)) => {
                    let w = self.latin1[usize::from(c)];
                    return (w[0] != 0).then(|| self.follows_end(w).reverse());
                }
                (Some(x), Some(y)) => (x, y),
            };
            let p = self.latin1[usize::from(x)];
            let q = self.latin1[usize::from(y)];
            if p[0] == 0 || q[0] == 0 {
                return None;
            }
            if p[0] != q[0] {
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
            if levels.width {
                width = width.then(p[3].cmp(&q[3]));
            }
        }
    }

    fn compare_alone(&self, a: &str, b: &str, levels: Levels) -> Option<Ordering> {
        let (mut left, mut right) = (a.chars(), b.chars());
        let (mut accent, mut case, mut width) = (Ordering::Equal, Ordering::Equal, Ordering::Equal);
        loop {
            let (x, y) = match (left.next(), right.next()) {
                (None, None) => return Some(accent.then(case).then(width)),
                (Some(c), None) => return Some(self.follows_end(self.alone_weight(c)?)),
                (None, Some(c)) => return Some(self.follows_end(self.alone_weight(c)?).reverse()),
                (Some(x), Some(y)) => (x, y),
            };
            let (p, q) = (self.alone_weight(x)?, self.alone_weight(y)?);
            if p[0] != q[0] {
                // SQL collations have no sequences or composed marks.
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

    fn keys(&self, text: &str, levels: Levels) -> Keys {
        let mut keys = Keys::default();
        for (i, c) in text.chars().enumerate() {
            match self.unit(c) {
                Unit::Weight(weight) => keys.push(weight, c, levels),
                Unit::Ignored => {}
                Unit::Mark(mark) => {
                    if levels.accent {
                        keys.accents.push(mark);
                    }
                }
                Unit::Deferred(mark) => keys.deferred.extend([(i >> 16) as u16, i as u16, mark]),
                Unit::Letters(letters, accent) => {
                    for &letter in letters.as_slice() {
                        if let Unit::Weight(weight) = self.unit(letter) {
                            keys.push(weight, letter, levels);
                        }
                    }
                    if accent != 0 && levels.accent {
                        keys.accents.push(accent + 0x800);
                    }
                }
            }
        }
        keys.letters.extend(self.padding);
        keys
    }

    #[inline]
    fn letters(&self, c: char, levels: Levels) -> Option<&'static [char]> {
        let cp = c as usize;
        if cp < 256 {
            if self.latin1[cp][0] != 0 {
                return None;
            }
            if let Some(letters) = self.expanded_of(c) {
                return (!levels.accent).then_some(letters);
            }
        } else if self.extra.binary_search_by_key(&c, |&(k, _)| k).is_ok() {
            return None;
        }
        self.base().letters(c, levels)
    }

    fn places(&self, levels: Levels) -> Places {
        let mut all: Vec<([u16; 5], char)> = Vec::with_capacity(64_000);
        for cp in 0..256usize {
            let c = char::from(cp as u8);
            let w = self.latin1[cp];
            if w[0] != 0 {
                all.push((place_key_for_weight(w, c, levels), c));
            } else if let Some(letters) = self.expanded_of(c) {
                let first = self.existing_weight(letters[0]).unwrap_or([0; 4]);
                all.push(([1, first[0], u16::MAX, cp as u16, 1], c));
            }
        }
        for &(c, w) in &self.extra {
            all.push((place_key_for_weight(w, c, levels), c));
        }
        let base = self.base();
        for cp in 0..BMP_LEN {
            let w = base.alone[cp];
            if w[0] != 0 {
                if let Some(c) = char::from_u32(cp as u32)
                    && !self.owns_char(c)
                {
                    all.push((place_key_for_weight(self.shift(w), c, levels), c));
                }
            } else if (base.ignored[cp >> 6] >> (cp & 63)) & 1 != 0
                && let Some(c) = char::from_u32(cp as u32)
                && !self.owns_char(c)
            {
                all.push(([0, cp as u16, 0, 0, 0], c));
            }
        }
        for &(c, spec) in &base.specials {
            if self.owns_char(c) {
                continue;
            }
            let key = match spec {
                Special::Weight(w) => place_key_for_weight(self.shift(w), c, levels),
                Special::Letters(letters, accent) => {
                    let first = self.existing_weight(letters.chars[0]).unwrap_or([0; 4]);
                    [1, first[0], u16::MAX, c as u16, accent]
                }
                Special::Mark(_) | Special::Deferred(_) => [0, c as u16, 0, 0, 0],
            };
            all.push((key, c));
        }
        build_places(all)
    }
}

impl Order {
    fn read(family: &str) -> Self {
        if family.starts_with("SQL_") {
            Self::Sql(Box::new(SqlOrder::of_sql_collation(line(family, "sql"))))
        } else {
            Self::Windows(WindowsOrder::read(family))
        }
    }

    /// The order of a family of collations, such as `Turkish_100`.
    pub(crate) fn shared(family: &str) -> &'static Self {
        static KNOWN: LazyLock<RwLock<HashMap<String, &'static Order>>> =
            LazyLock::new(RwLock::default);
        if let Some(order) = KNOWN.read().ok().and_then(|known| known.get(family).copied()) {
            return order;
        }
        let order: &'static Self = Box::leak(Box::new(Self::read(family)));
        match KNOWN.write() {
            Ok(mut known) => known.entry(family.to_owned()).or_insert(order),
            Err(_) => order,
        }
    }

    fn keys(&self, text: &str, levels: Levels) -> Keys {
        match self {
            Self::Windows(win) => win.keys(text, levels),
            Self::Sql(sql) => sql.keys(text, levels),
        }
    }

    pub(crate) fn compare(&self, a: &str, b: &str, levels: Levels) -> Ordering {
        match self {
            Self::Sql(sql) => {
                if a.is_ascii()
                    && b.is_ascii()
                    && let Some(ord) = sql.compare_ascii(a, b, levels)
                {
                    return ord;
                }
                sql.compare_alone(a, b, levels)
                    .unwrap_or_else(|| sql.keys(a, levels).cmp(&sql.keys(b, levels)))
            }
            // No ASCII character has a second form of another width.
            Self::Windows(win) if a.is_ascii() && b.is_ascii() => win
                .compare_ascii(a.as_bytes(), b.as_bytes(), levels)
                .unwrap_or_else(|| win.keys(a, levels).cmp(&win.keys(b, levels))),
            Self::Windows(win) => win
                .compare_alone(a, b, levels)
                .unwrap_or_else(|| win.keys(a, levels).cmp(&win.keys(b, levels))),
        }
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

    pub(crate) fn letters(&'static self, c: char, levels: Levels) -> Option<&'static [char]> {
        match self {
            Self::Windows(win) => win.letters(c, levels),
            Self::Sql(sql) => sql.letters(c, levels),
        }
    }

    /// One character for all characters that are equal, in their order.
    pub(crate) fn places(&self, levels: Levels) -> Places {
        match self {
            Self::Windows(win) => win.places(levels),
            Self::Sql(sql) => sql.places(levels),
        }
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
    #[inline]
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
        let letters: Vec<char> = "aAbcChHsSzZyYéÉäæßşŞıİ -'_1\t\u{301}ǆǉþカか€😀".chars().collect();
        let mut seed = 7u32;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) as usize % n
        };
        let families = [
            "Latin1_General",
            "Turkish",
            "Turkish_100",
            "Czech",
            "Hungarian_100",
            "Danish_Norwegian",
            "German_PhoneBook",
            "German_PhoneBook_100",
            "Japanese_90",
            "SQL_Latin1_General_CP1",
            "SQL_Latin1_General_CP1_CI_AS",
            "SQL_Latin1_General_CP1_CS_AS",
            "SQL_Danish_Pref_CP1_CI_AS",
            "SQL_Croatian_CP1250_CI_AS",
        ];
        for family in families {
            let order = Order::shared(family);
            let mut quick = 0;
            for round in 0..20_000 {
                let on = |bit: usize| round >> bit & 1 == 1;
                let levels = Levels { accent: on(0), case: on(1), kana: on(2), width: on(3) };
                let mut word = || (0..next(5)).map(|_| letters[next(letters.len())]).collect::<String>();
                let (a, b) = (word(), word());
                let quick_res = match order {
                    Order::Windows(w) => w.compare_alone(&a, &b, levels),
                    Order::Sql(s) => {
                        if a.is_ascii() && b.is_ascii()
                            && let Some(r) = s.compare_ascii(&a, &b, levels)
                        {
                            Some(r)
                        } else {
                            s.compare_alone(&a, &b, levels)
                        }
                    }
                };
                if let Some(result) = quick_res {
                    quick += 1;
                    assert_eq!(result, order.keys(&a, levels).cmp(&order.keys(&b, levels)), "{family} {a:?} {b:?}");
                }
            }
            assert!(quick > 1_000, "{family} {quick}");
        }
    }

    #[test]
    fn sql_collation_does_not_eagerly_load_windows_base() {
        let sql = SqlOrder::of_sql_collation(line("SQL_Latin1_General_CP1_CI_AS", "sql"));
        assert!(sql.base.get().is_none(), "base must remain lazy at construction");
        let ci_as = Levels { accent: true, case: false, kana: false, width: false };
        assert_eq!(sql.compare_ascii("hello", "HELLO", ci_as), Some(Ordering::Equal));
        assert_eq!(sql.compare_alone("café", "CAFÉ", ci_as), Some(Ordering::Equal));
        assert_eq!(sql.compare_alone("€10", "€20", ci_as), Some(Ordering::Less));
        let ci_ai = Levels { accent: false, case: false, kana: false, width: false };
        assert_eq!(sql.keys("straße", ci_as).cmp(&sql.keys("STRASSE", ci_as)), Ordering::Greater);
        assert_eq!(sql.keys("straße", ci_ai).cmp(&sql.keys("STRASSE", ci_ai)), Ordering::Equal);
        assert!(sql.base.get().is_none(), "ASCII, Latin-1, CP1252 extra, and ß/æ/Æ must not force base load");
        // A character outside CP1252 triggers lazy load of Latin1_General.
        assert_eq!(sql.compare_alone("İlyas", "ilyas", ci_as), Some(Ordering::Greater));
        assert!(sql.base.get().is_some(), "non-CP1252 char should lazily load Latin1_General");
    }
}
