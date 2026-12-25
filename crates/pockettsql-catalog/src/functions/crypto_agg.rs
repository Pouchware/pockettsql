use super::string_convert::compute_soundex;
use super::*;

/// The digest of RFC 1320, which `HASHBYTES` still has.
fn compute_md4(data: &[u8]) -> [u8; 16] {
    let mut message = data.to_vec();
    message.push(0x80);
    message.resize((data.len() + 9).next_multiple_of(64) - 8, 0);
    message.extend((data.len() as u64 * 8).to_le_bytes());
    let mut state = [0x6745_2301_u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    // The constant, the order of the words and the rotations of each round.
    let rounds: [(u32, [usize; 16], [u32; 4]); 3] = [
        (0, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15], [3, 7, 11, 19]),
        (0x5a82_7999, [0, 4, 8, 12, 1, 5, 9, 13, 2, 6, 10, 14, 3, 7, 11, 15], [3, 5, 9, 13]),
        (0x6ed9_eba1, [0, 8, 4, 12, 2, 10, 6, 14, 1, 9, 5, 13, 3, 11, 7, 15], [3, 9, 11, 15]),
    ];
    for block in message.as_chunks::<64>().0 {
        let words: Vec<u32> = block.as_chunks().0.iter().map(|word| u32::from_le_bytes(*word)).collect();
        let [mut a, mut b, mut c, mut d] = state;
        for (round, (constant, order, turns)) in rounds.iter().enumerate() {
            for (step, word) in order.iter().enumerate() {
                let mixed = match round {
                    0 => (b & c) | (!b & d),
                    1 => (b & c) | (b & d) | (c & d),
                    _ => b ^ c ^ d,
                };
                let next = a.wrapping_add(mixed).wrapping_add(words[*word]).wrapping_add(*constant).rotate_left(turns[step % 4]);
                (a, b, c, d) = (d, next, b, c);
            }
        }
        for (total, value) in state.iter_mut().zip([a, b, c, d]) {
            *total = total.wrapping_add(value);
        }
    }
    let mut digest = [0; 16];
    for (bytes, word) in digest.as_chunks_mut().0.iter_mut().zip(state) {
        *bytes = word.to_le_bytes();
    }
    digest
}

pub(super) fn compute_md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    for chunk in msg.as_chunks::<64>().0 {
        let mut m = [0u32; 16];
        for (i, w) in m.iter_mut().enumerate() {
            *w = u32::from_le_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

pub(super) fn compute_sha1(data: &[u8]) -> [u8; 20] {
    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    let mut h = [0x67452301u32, 0xefcdab89, 0x98badcfe, 0x10325476, 0xc3d2e1f0];
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5a827999),
                20..=39 => (b ^ c ^ d, 0x6ed9eba1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8f1bbcdc),
                _ => (b ^ c ^ d, 0xca62c1d6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xedb8_8320 & mask);
        }
    }
    !crc
}

pub(super) fn gzip_compress_stored(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 24);
    // RFC 1952 header: ID1, ID2, CM=8 (DEFLATE), FLG=0, MTIME=0, XFL=0, OS=11 (NTFS)
    out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0x00, 0x0b]);
    if data.is_empty() {
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0xff, 0xff]);
    } else {
        let chunks: Vec<&[u8]> = data.chunks(65535).collect();
        for (idx, chunk) in chunks.iter().enumerate() {
            let is_last = idx + 1 == chunks.len();
            let len = chunk.len() as u16;
            let nlen = !len;
            out.push(if is_last { 0x01 } else { 0x00 });
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&nlen.to_le_bytes());
            out.extend_from_slice(chunk);
        }
    }
    out.extend_from_slice(&crc32_ieee(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    byte_pos: usize,
    bit_pos: u8,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], byte_pos: usize) -> Self {
        Self {
            data,
            byte_pos,
            bit_pos: 0,
        }
    }

    fn read_bit(&mut self) -> Result<u32, String> {
        if self.byte_pos >= self.data.len() {
            return Err("Unexpected EOF in deflate stream".into());
        }
        let bit = ((self.data[self.byte_pos] >> self.bit_pos) & 1) as u32;
        self.bit_pos += 1;
        if self.bit_pos == 8 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
        Ok(bit)
    }

    fn read_bits(&mut self, count: u8) -> Result<u32, String> {
        let mut val = 0u32;
        for i in 0..count {
            val |= self.read_bit()? << i;
        }
        Ok(val)
    }

    fn align_byte(&mut self) {
        if self.bit_pos > 0 {
            self.bit_pos = 0;
            self.byte_pos += 1;
        }
    }

    fn read_u16_aligned(&mut self) -> Result<u16, String> {
        if self.byte_pos + 2 > self.data.len() {
            return Err("Unexpected EOF reading stored block header".into());
        }
        let v = u16::from_le_bytes([self.data[self.byte_pos], self.data[self.byte_pos + 1]]);
        self.byte_pos += 2;
        Ok(v)
    }
}

struct HuffTree {
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl HuffTree {
    fn from_lengths(lengths: &[u8]) -> Self {
        let mut counts = [0u16; 16];
        for &l in lengths {
            if l > 0 && (l as usize) < 16 {
                counts[l as usize] += 1;
            }
        }
        let mut offs = [0u16; 16];
        let mut sum = 0u16;
        for bits in 1..16 {
            offs[bits] = sum;
            sum += counts[bits];
        }
        let mut symbols = vec![0u16; sum as usize];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 && (len as usize) < 16 {
                let idx = offs[len as usize] as usize;
                offs[len as usize] += 1;
                symbols[idx] = sym as u16;
            }
        }
        Self { counts, symbols }
    }

    fn decode(&self, br: &mut BitReader<'_>) -> Result<u16, String> {
        let mut code = 0i32;
        let mut first = 0i32;
        let mut index = 0i32;
        for len in 1..16 {
            code |= br.read_bit()? as i32;
            let count = self.counts[len] as i32;
            if code - count < first {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("Invalid Huffman code in deflate stream".into())
    }
}

fn inflate_deflate(data: &[u8], start_pos: usize) -> Result<Vec<u8>, String> {
    const LEN_BASE: [u16; 29] = [
        3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115,
        131, 163, 195, 227, 258,
    ];
    const LEN_EXTRA: [u8; 29] = [
        0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
    ];
    const DIST_BASE: [u16; 30] = [
        1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
        2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
    ];
    const DIST_EXTRA: [u8; 30] = [
        0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12,
        13, 13,
    ];
    const CL_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

    let mut br = BitReader::new(data, start_pos);
    let mut out = Vec::new();
    loop {
        let bfinal = br.read_bit()?;
        let btype = br.read_bits(2)?;
        if btype == 0 {
            br.align_byte();
            let len = br.read_u16_aligned()? as usize;
            let _nlen = br.read_u16_aligned()?;
            if br.byte_pos + len > data.len() {
                return Err("Truncated stored deflate block".into());
            }
            out.extend_from_slice(&data[br.byte_pos..br.byte_pos + len]);
            br.byte_pos += len;
        } else if btype == 1 || btype == 2 {
            let (lit_tree, dist_tree) = if btype == 1 {
                let mut ll = [0u8; 288];
                ll[0..=143].fill(8);
                ll[144..=255].fill(9);
                ll[256..=279].fill(7);
                ll[280..=287].fill(8);
                let dl = [5u8; 32];
                (HuffTree::from_lengths(&ll), HuffTree::from_lengths(&dl))
            } else {
                let hlit = br.read_bits(5)? as usize + 257;
                let hdist = br.read_bits(5)? as usize + 1;
                let hclen = br.read_bits(4)? as usize + 4;
                let mut cl_lens = [0u8; 19];
                for i in 0..hclen {
                    cl_lens[CL_ORDER[i]] = br.read_bits(3)? as u8;
                }
                let cl_tree = HuffTree::from_lengths(&cl_lens);
                let total = hlit + hdist;
                let mut all_lens = Vec::with_capacity(total);
                while all_lens.len() < total {
                    let sym = cl_tree.decode(&mut br)?;
                    match sym {
                        0..=15 => all_lens.push(sym as u8),
                        16 => {
                            let rep = br.read_bits(2)? as usize + 3;
                            let prev = *all_lens.last().unwrap_or(&0);
                            all_lens.resize(all_lens.len() + rep, prev);
                        }
                        17 => {
                            let rep = br.read_bits(3)? as usize + 3;
                            all_lens.resize(all_lens.len() + rep, 0);
                        }
                        18 => {
                            let rep = br.read_bits(7)? as usize + 11;
                            all_lens.resize(all_lens.len() + rep, 0);
                        }
                        _ => return Err("Invalid code length symbol".into()),
                    }
                }
                (
                    HuffTree::from_lengths(&all_lens[..hlit]),
                    HuffTree::from_lengths(&all_lens[hlit..hlit + hdist]),
                )
            };
            loop {
                let sym = lit_tree.decode(&mut br)?;
                match sym {
                    0..=255 => out.push(sym as u8),
                    256 => break,
                    257..=285 => {
                        let idx = (sym - 257) as usize;
                        let length = LEN_BASE[idx] as usize + br.read_bits(LEN_EXTRA[idx])? as usize;
                        let d_sym = dist_tree.decode(&mut br)? as usize;
                        if d_sym >= 30 {
                            return Err("Invalid distance symbol".into());
                        }
                        let dist = DIST_BASE[d_sym] as usize + br.read_bits(DIST_EXTRA[d_sym])? as usize;
                        if dist == 0 || dist > out.len() {
                            return Err("Invalid back-reference distance".into());
                        }
                        for _ in 0..length {
                            let b = out[out.len() - dist];
                            out.push(b);
                        }
                    }
                    _ => return Err("Invalid literal/length symbol".into()),
                }
            }
        } else {
            return Err("Invalid deflate block type".into());
        }
        if bfinal != 0 {
            break;
        }
    }
    Ok(out)
}

pub(super) fn gzip_decompress(data: &[u8]) -> Result<Vec<u8>, String> {
    if data.len() < 18 || data[0] != 0x1f || data[1] != 0x8b || data[2] != 0x08 {
        return Err("Invalid gzip header".into());
    }
    let flg = data[3];
    let mut pos = 10usize;
    if flg & 0x04 != 0 {
        if pos + 2 > data.len() {
            return Err("Truncated FEXTRA".into());
        }
        let xlen = u16::from_le_bytes([data[pos], data[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    if flg & 0x08 != 0 {
        while pos < data.len() && data[pos] != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flg & 0x10 != 0 {
        while pos < data.len() && data[pos] != 0 {
            pos += 1;
        }
        pos += 1;
    }
    if flg & 0x02 != 0 {
        pos += 2;
    }
    if pos >= data.len() {
        return Err("Truncated gzip header".into());
    }
    inflate_deflate(data, pos)
}

/// The generator of RAND: two multiplicative generators (L'Ecuyer, 1988). A
/// seed sets the first, and the second always starts with the same number.
struct Generator(i64, i64);

impl Generator {
    const FIRST: i64 = 2_147_483_563;
    const SECOND: i64 = 2_147_483_399;

    fn new(seed: i64) -> Self {
        let seed = seed.saturating_abs();
        Self(if (1..Self::FIRST).contains(&seed) { seed } else { 12345 }, 67890)
    }

    fn next(&mut self) -> f64 {
        self.0 = self.0 * 40014 % Self::FIRST;
        self.1 = self.1 * 40692 % Self::SECOND;
        let mut value = self.0 - self.1;
        if value < 1 {
            value += Self::FIRST - 1;
        }
        value as f64 * 4.656613e-10
    }
}

/// The server works with the sums of the values and of their squares.
#[derive(Default)]
struct VarianceState {
    values: VecDeque<f64>,
    sum: f64,
    squares: f64,
    /// A value left the window. Subtraction would keep its rounding error.
    stale: bool,
}

impl VarianceState {
    fn add(&mut self, x: f64) {
        self.sum += x;
        self.squares += x * x;
    }
}

struct VarianceAgg {
    population: bool,
    stddev: bool,
}

impl VarianceAgg {
    fn input(ctx: &FnContext<'_>) -> Option<f64> {
        match ctx.get_raw(0) {
            ValueRef::Integer(i) => Some(i as f64),
            ValueRef::Real(f) => Some(f),
            ValueRef::Text(t) => Some(std::str::from_utf8(t).unwrap_or("").trim().parse().unwrap_or(0.0)),
            _ => None,
        }
    }

    fn result(&self, state: &mut VarianceState) -> rusqlite::Result<Option<f64>> {
        let count = state.values.len();
        if count == 0 {
            return Ok(None);
        }
        if std::mem::take(&mut state.stale) {
            (state.sum, state.squares) = (0.0, 0.0);
            for at in 0..count {
                state.add(state.values[at]);
            }
        }
        if !(state.sum.is_finite() && state.squares.is_finite()) {
            return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type float."));
        }
        if !self.population && count < 2 {
            return Ok(None);
        }
        let divisor = if self.population { count } else { count - 1 };
        let variance = ((state.squares - state.sum * state.sum / count as f64) / divisor as f64).max(0.0);
        Ok(Some(if self.stddev { variance.sqrt() } else { variance }))
    }
}

impl Aggregate<VarianceState, Option<f64>> for VarianceAgg {
    fn init(&self, _ctx: &mut FnContext<'_>) -> rusqlite::Result<VarianceState> {
        Ok(VarianceState::default())
    }

    fn step(&self, ctx: &mut FnContext<'_>, state: &mut VarianceState) -> rusqlite::Result<()> {
        if let Some(x) = Self::input(ctx) {
            state.values.push_back(x);
            state.add(x);
        }
        Ok(())
    }

    fn finalize(&self, _ctx: &mut FnContext<'_>, state: Option<VarianceState>) -> rusqlite::Result<Option<f64>> {
        state.map_or(Ok(None), |mut state| self.result(&mut state))
    }
}

impl WindowAggregate<VarianceState, Option<f64>> for VarianceAgg {
    fn value(&self, state: Option<&mut VarianceState>) -> rusqlite::Result<Option<f64>> {
        state.map_or(Ok(None), |state| self.result(state))
    }

    fn inverse(&self, ctx: &mut FnContext<'_>, state: &mut VarianceState) -> rusqlite::Result<()> {
        if Self::input(ctx).is_some() {
            state.values.pop_front();
            state.stale = true;
        }
        Ok(())
    }
}

struct IgnoreNullsWindow {
    take_first: bool,
}

impl Aggregate<VecDeque<Value>, Value> for IgnoreNullsWindow {
    fn init(&self, _ctx: &mut FnContext<'_>) -> rusqlite::Result<VecDeque<Value>> {
        Ok(VecDeque::new())
    }

    fn step(&self, ctx: &mut FnContext<'_>, acc: &mut VecDeque<Value>) -> rusqlite::Result<()> {
        acc.push_back(value_ref_to_owned(ctx.get_raw(0)));
        Ok(())
    }

    fn finalize(&self, _ctx: &mut FnContext<'_>, acc: Option<VecDeque<Value>>) -> rusqlite::Result<Value> {
        let Some(q) = acc else {
            return Ok(Value::Null);
        };
        if self.take_first {
            Ok(q.into_iter().find(|v| !matches!(v, Value::Null)).unwrap_or(Value::Null))
        } else {
            Ok(q.into_iter().rfind(|v| !matches!(v, Value::Null)).unwrap_or(Value::Null))
        }
    }
}

impl WindowAggregate<VecDeque<Value>, Value> for IgnoreNullsWindow {
    fn value(&self, acc: Option<&mut VecDeque<Value>>) -> rusqlite::Result<Value> {
        let Some(q) = acc else {
            return Ok(Value::Null);
        };
        if self.take_first {
            Ok(q.iter().find(|v| !matches!(v, Value::Null)).cloned().unwrap_or(Value::Null))
        } else {
            Ok(q.iter().rfind(|v| !matches!(v, Value::Null)).cloned().unwrap_or(Value::Null))
        }
    }

    fn inverse(&self, _ctx: &mut FnContext<'_>, acc: &mut VecDeque<Value>) -> rusqlite::Result<()> {
        acc.pop_front();
        Ok(())
    }
}

fn value_as_f64(raw: ValueRef<'_>) -> Option<f64> {
    match raw {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i as f64),
        ValueRef::Real(f) => Some(f),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<f64>().ok(),
        _ => None,
    }
}

/// DEGREES and RADIANS compute a float, and then cut or round it to the type.
#[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
fn angle(value: f64, ty: &SqlType) -> Result<Value, pockettsql_types::SqlError> {
    let overflow = || pockettsql_types::SqlError::new(8115, 16, 2, format!(
        "Arithmetic overflow error converting expression to data type {}.",
        if ty.is_decimal() && !matches!(ty, SqlType::Money) { "numeric" } else { ty.sql_server_name() }));
    match ty {
        SqlType::Int | SqlType::BigInt => {
            let whole = value.trunc();
            let limit = if *ty == SqlType::Int { 2_147_483_648.0 } else { i64::MAX as f64 };
            if whole < -limit || whole >= limit { Err(overflow()) } else { Ok(Value::Integer(whole as i64)) }
        }
        SqlType::Money | SqlType::Decimal { .. } | SqlType::Numeric { .. } => {
            let (scale, limit) = match ty {
                SqlType::Decimal { precision, scale } | SqlType::Numeric { precision, scale } => (*scale, 10f64.powi(i32::from(precision - scale))),
                _ => (4, 922_337_203_685_477.6),
            };
            if value.abs() >= limit { Err(overflow()) } else { Ok(Value::Text(format!("{value:.*}", usize::from(scale)))) }
        }
        _ => Ok(Value::Real(value)),
    }
}

/// The digits of STR. The number has 17 of them and is rounded once more, half
/// away from zero.
fn str_text(number: f64, length: usize, decimals: usize) -> String {
    let stars = || "*".repeat(length);
    let shown = format!("{:.16e}", number.abs());
    let Some((digits, exponent)) = shown.split_once('e') else { return stars() };
    let mut digits: Vec<u8> = digits.bytes().filter(u8::is_ascii_digit).map(|b| b - b'0').collect();
    let mut point = exponent.parse::<i64>().unwrap_or(0) + 1;
    let sign = usize::from(number.is_sign_negative());
    let whole = usize::try_from(point.max(1)).unwrap_or(1) + sign;
    if whole > length {
        return stars();
    }
    let decimals = decimals.min((length - whole).saturating_sub(1));
    // The number of digits that stay, counted from the first one.
    let kept = point + decimals as i64;
    if kept < 0 {
        digits.clear();
    } else if let Some(next) = digits.get(kept as usize).copied() {
        digits.truncate(kept as usize);
        if next >= 5 {
            let mut at = digits.len();
            loop {
                if at == 0 {
                    digits.insert(0, 1);
                    point += 1;
                    break;
                }
                at -= 1;
                digits[at] = (digits[at] + 1) % 10;
                if digits[at] != 0 { break; }
            }
        }
    }
    let digit = |at: i64| usize::try_from(at).ok().and_then(|at| digits.get(at)).map_or('0', |d| char::from(b'0' + d));
    let mut text = String::from(if sign == 1 { "-" } else { "" });
    if point < 1 { text.push('0') } else { text.extend((0..point).map(digit)) }
    if decimals > 0 {
        text.push('.');
        text.extend((0..decimals as i64).map(|i| digit(point + i)));
    }
    if text.len() > length { stars() } else { format!("{text:>length$}") }
}

fn value_as_i64(raw: ValueRef<'_>) -> Option<i64> {
    match raw {
        ValueRef::Null => None,
        ValueRef::Integer(i) => Some(i),
        ValueRef::Real(f) => Some(f as i64),
        ValueRef::Text(t) => std::str::from_utf8(t).ok()?.trim().parse::<i64>().ok(),
        _ => None,
    }
}

pub(super) fn register_batch3_udfs(conn: &Connection, runtime: Arc<RwLock<SessionRuntimeInfo>>) -> rusqlite::Result<()> {
    let det = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;

    conn.create_scalar_function("tsql_str", -1, det, |ctx| {
        let Some(number) = value_as_f64(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        let part = |i: usize, default: i64| match ctx.len() {
            n if n > i => value_as_i64(ctx.get_raw(i)),
            _ => Some(default),
        };
        let Some(length) = part(1, 10) else { return Ok(Value::Null) };
        let decimals = part(2, 0).unwrap_or(0);
        if !(1..=8000).contains(&length) || decimals < 0 {
            return Ok(Value::Null);
        }
        Ok(Value::Text(str_text(number, length as usize, decimals.min(16) as usize)))
    })?;

    conn.create_scalar_function("tsql_difference", 2, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let s1 = compute_soundex(&value_ref_to_string(ctx.get_raw(0)));
        let s2 = compute_soundex(&value_ref_to_string(ctx.get_raw(1)));
        let matches = s1.chars().zip(s2.chars()).filter(|(a, b)| a == b).count() as i64;
        Ok(Value::Integer(matches))
    })?;

    conn.create_scalar_function("tsql_soundex", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        Ok(Value::Text(compute_soundex(&value_ref_to_string(
            ctx.get_raw(0),
        ))))
    })?;

    let state = std::sync::Mutex::new(Generator::new(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(1, |d| d.as_nanos() as i64 % 2_147_483_561 + 1),
    ));
    reg_fn(conn, "tsql_rand", -1, move |ctx| {
        super::note_changing_value();
        let mut state = state.lock().unwrap_or_else(|e| e.into_inner());
        if !ctx.is_empty() {
            let seed = match ctx.get_raw(0) {
                ValueRef::Null => return Ok(Value::Null),
                ValueRef::Integer(seed) => seed,
                ValueRef::Real(seed) => seed as i64,
                other => value_ref_to_string(other).trim().parse::<f64>().map_or(0, |seed| seed as i64),
            };
            if i32::try_from(seed).is_err() {
                return Err(tsql_udf_err(8115, 16, 2, "Arithmetic overflow error converting expression to data type int."));
            }
            *state = Generator::new(seed);
        }
        Ok(Value::Real(state.next()))
    })?;

    conn.create_scalar_function("tsql_pwdencrypt", 1, det, |ctx| {
        if matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let pwd = value_ref_to_string(ctx.get_raw(0));
        let mut hasher = Sha512::new();
        hasher.update(b"\x02\x00");
        for u in pwd.encode_utf16() {
            hasher.update(u.to_le_bytes());
        }
        let digest = hasher.finalize();
        let mut out = Vec::with_capacity(6 + digest.len());
        out.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
        out.extend_from_slice(&digest);
        Ok(Value::Blob(out))
    })?;

    conn.create_scalar_function("tsql_pwdcompare", -1, det, |ctx| {
        if ctx.len() < 2
            || matches!(ctx.get_raw(0), ValueRef::Null)
            || matches!(ctx.get_raw(1), ValueRef::Null)
        {
            return Ok(Value::Integer(0));
        }
        let pwd = value_ref_to_string(ctx.get_raw(0));
        let hash_bytes: Vec<u8> = match ctx.get_raw(1) {
            ValueRef::Blob(b) => b.to_vec(),
            other => value_ref_to_string(other).into_bytes(),
        };
        let mut hasher = Sha512::new();
        hasher.update(b"\x02\x00");
        for u in pwd.encode_utf16() {
            hasher.update(u.to_le_bytes());
        }
        let digest = hasher.finalize();
        let mut expected = Vec::with_capacity(6 + digest.len());
        expected.extend_from_slice(&[0x02, 0x00, 0x00, 0x00, 0x00, 0x00]);
        expected.extend_from_slice(&digest);
        Ok(Value::Integer(i64::from(hash_bytes == expected)))
    })?;

    conn.create_scalar_function("tsql_hashbytes", -1, det, |ctx| {
        if ctx.len() < 2 || matches!(ctx.get_raw(0), ValueRef::Null) || matches!(ctx.get_raw(1), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let algo = value_ref_to_string(ctx.get_raw(0)).trim().to_ascii_uppercase();
        let form = if ctx.len() >= 3 { ctx.get::<u16>(2)? } else { 0 };
        let bytes: Vec<u8> = match ctx.get_raw(1) {
            ValueRef::Blob(b) => b.to_vec(),
            other => {
                text_bytes(value_ref_to_string(other), form)
            }
        };
        let digest: Vec<u8> = match algo.as_str() {
            "SHA2_256" => Sha256::digest(&bytes).to_vec(),
            "SHA2_512" => Sha512::digest(&bytes).to_vec(),
            "SHA1" | "SHA" => compute_sha1(&bytes).to_vec(),
            "MD5" => compute_md5(&bytes).to_vec(),
            "MD4" => compute_md4(&bytes).to_vec(),
            _ => return Ok(Value::Null),
        };
        Ok(Value::Blob(digest))
    })?;

    conn.create_scalar_function("tsql_compress", -1, det, |ctx| {
        if ctx.is_empty() || matches!(ctx.get_raw(0), ValueRef::Null) {
            return Ok(Value::Null);
        }
        let form = if ctx.len() >= 2 { ctx.get::<u16>(1)? } else { 0 };
        let bytes: Vec<u8> = match ctx.get_raw(0) {
            ValueRef::Blob(b) => b.to_vec(),
            other => {
                text_bytes(value_ref_to_string(other), form)
            }
        };
        Ok(Value::Blob(if bytes.is_empty() { bytes } else { gzip_compress_stored(&bytes) }))
    })?;

    conn.create_scalar_function("tsql_decompress", 1, det, |ctx| {
        let raw = ctx.get_raw(0);
        if matches!(raw, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ValueRef::Blob(b) = raw else {
            return Err(tsql_udf_err(529, 16, 2, "Explicit conversion from data type varchar to varbinary(max) is not allowed."));
        };
        if b.is_empty() {
            return Ok(Value::Blob(Vec::new()));
        }
        let out = gzip_decompress(b).map_err(|_| tsql_udf_err(9826, 16, 1,
            "Uncompressed or corrupted data passed as argument to DECOMPRESS builtin."))?;
        Ok(Value::Blob(out))
    })?;

    conn.create_window_function("tsql_varp", 1, det, VarianceAgg { population: true, stddev: false })?;
    conn.create_window_function("tsql_var", 1, det, VarianceAgg { population: false, stddev: false })?;
    conn.create_window_function("tsql_stdevp", 1, det, VarianceAgg { population: true, stddev: true })?;
    conn.create_window_function("tsql_stdev", 1, det, VarianceAgg { population: false, stddev: true })?;

    use super::exact_agg::ExactAggregate;
    for (name, aggregate) in [
        ("tsql_sum_int", ExactAggregate::IntSum),
        ("tsql_sum_bigint", ExactAggregate::BigIntSum),
        ("tsql_sum_money", ExactAggregate::MoneySum),
        ("tsql_sum_decimal", ExactAggregate::DecimalSum),
        ("tsql_avg_money", ExactAggregate::MoneyAverage),
        ("tsql_avg_decimal", ExactAggregate::DecimalAverage),
        ("tsql_avg_int", ExactAggregate::IntAverage),
        ("tsql_avg_bigint", ExactAggregate::BigIntAverage),
    ] {
        conn.create_window_function(name, 1, det, aggregate.with_runtime(Arc::clone(&runtime)))?;
    }
    conn.create_window_function("tsql_first_non_null", 1, det, IgnoreNullsWindow { take_first: true })?;
    conn.create_window_function("tsql_last_non_null", 1, det, IgnoreNullsWindow { take_first: false })?;

    conn.create_scalar_function("tsql_pi", 0, det, |_ctx| Ok(Value::Real(std::f64::consts::PI)))?;
    conn.create_scalar_function("tsql_sin", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.sin())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_cos", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.cos())).unwrap_or(Value::Null)))?;
    conn.create_scalar_function("tsql_tan", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.tan())).unwrap_or(Value::Null)))?;
    reg_math(conn, &runtime, "tsql_cot", 1, |ctx| {
        let Some(x) = value_as_f64(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        let t = x.tan();
        if t == 0.0 || !t.is_finite() {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_3623_16_1:An invalid floating point operation occurred.".into(),
            ));
        }
        Ok(Value::Real(1.0 / t))
    })?;
    reg_math(conn, &runtime, "tsql_acos", 1, |ctx| {
        let Some(x) = value_as_f64(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        if !(-1.0..=1.0).contains(&x) {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_3623_16_1:An invalid floating point operation occurred.".into(),
            ));
        }
        Ok(Value::Real(x.acos()))
    })?;
    reg_math(conn, &runtime, "tsql_asin", 1, |ctx| {
        let Some(x) = value_as_f64(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        if !(-1.0..=1.0).contains(&x) {
            return Err(rusqlite::Error::UserFunctionError(
                "TSQL_ERR_3623_16_1:An invalid floating point operation occurred.".into(),
            ));
        }
        Ok(Value::Real(x.asin()))
    })?;
    conn.create_scalar_function("tsql_atan", 1, det, |ctx| Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.atan())).unwrap_or(Value::Null)))?;
    reg_math(conn, &runtime, "tsql_atn2", 2, |ctx| {
        match (value_as_f64(ctx.get_raw(0)), value_as_f64(ctx.get_raw(1))) {
            (Some(y), Some(x)) => {
                if y == 0.0 && x == 0.0 {
                    return Err(rusqlite::Error::UserFunctionError(
                        "TSQL_ERR_3623_16_1:An invalid floating point operation occurred.".into(),
                    ));
                }
                Ok(Value::Real(y.atan2(x)))
            }
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_degrees", 1, det, |ctx| {
        Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.to_degrees())).unwrap_or(Value::Null))
    })?;
    conn.create_scalar_function("tsql_radians", 1, det, |ctx| {
        Ok(value_as_f64(ctx.get_raw(0)).map(|x| Value::Real(x.to_radians())).unwrap_or(Value::Null))
    })?;

    // The second argument is the type of the result.
    for (name, factor) in [("tsql_degrees", 180.0 / std::f64::consts::PI), ("tsql_radians", std::f64::consts::PI / 180.0)] {
        reg_math(conn, &runtime, name, 2, move |ctx| {
            let Some(number) = value_as_f64(ctx.get_raw(0)) else { return Ok(Value::Null) };
            let ty = SqlType::deserialize_spec(ctx.get_raw(1).as_str()?).unwrap_or(SqlType::Float);
            angle(number * factor, &ty).map_err(|e| tsql_udf_err(e.number, e.severity, e.state, e.message))
        })?;
    }

    // Computed columns of older files still use the forms without a width.
    conn.create_scalar_function("tsql_left_shift", 2, det, |ctx| {
        match (value_as_i64(ctx.get_raw(0)), value_as_i64(ctx.get_raw(1))) {
            (Some(v), Some(n)) => Ok(Value::Integer(if n < 0 { v.wrapping_shr((-n) as u32) } else { v.wrapping_shl(n as u32) })),
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_right_shift", 2, det, |ctx| {
        match (value_as_i64(ctx.get_raw(0)), value_as_i64(ctx.get_raw(1))) {
            (Some(v), Some(n)) => Ok(Value::Integer(if n < 0 { v.wrapping_shl((-n) as u32) } else { v.wrapping_shr(n as u32) })),
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_get_bit", 2, det, |ctx| {
        match (value_as_i64(ctx.get_raw(0)), value_as_i64(ctx.get_raw(1))) {
            (Some(v), Some(off)) if (0..64).contains(&off) => Ok(Value::Integer((v >> off) & 1)),
            _ => Ok(Value::Null),
        }
    })?;
    conn.create_scalar_function("tsql_set_bit", -1, det, |ctx| {
        if ctx.len() < 2 {
            return Ok(Value::Null);
        }
        let Some(v) = value_as_i64(ctx.get_raw(0)) else {
            return Ok(Value::Null);
        };
        let Some(off) = value_as_i64(ctx.get_raw(1)) else {
            return Ok(Value::Null);
        };
        if !(0..64).contains(&off) {
            return Ok(Value::Null);
        }
        let bit_val = if ctx.len() >= 3 {
            value_as_i64(ctx.get_raw(2)).unwrap_or(1)
        } else {
            1
        };
        let res = if bit_val != 0 { v | (1i64 << off) } else { v & !(1i64 << off) };
        Ok(Value::Integer(res))
    })?;
    conn.create_scalar_function("tsql_bit_count", 1, det, |ctx| {
        Ok(value_as_i64(ctx.get_raw(0)).map(|v| Value::Integer(v.count_ones() as i64)).unwrap_or(Value::Null))
    })?;
    conn.create_scalar_function("tsql_identity_at", 5, det, |ctx| {
        let spec = ctx.get::<String>(0)?;
        let range = pockettsql_types::IdentityRange {
            ty: pockettsql_types::SqlType::deserialize_spec(&spec)
                .ok_or_else(|| tsql_udf_err(8115, 16, 1, "Invalid identity type."))?,
            base: ctx.get(1)?,
            increment: ctx.get(2)?,
            started: ctx.get(3)?,
        };
        range.at(ctx.get(4)?).map_err(|e| tsql_udf_err(e.number, e.severity, e.state, e.message))
    })?;
    for (name, arity) in [("tsql_top_limit", 1), ("tsql_top_limit", 2), ("tsql_offset", 1), ("tsql_fetch", 1)] {
        conn.create_scalar_function(name, arity, det, move |ctx| {
            use pockettsql_types::SqlValue;
            let value = match ctx.get_raw(0) {
                ValueRef::Null => SqlValue::Null,
                ValueRef::Integer(n) => SqlValue::BigInt(n),
                ValueRef::Real(f) => SqlValue::Float(f),
                ValueRef::Text(_) => SqlValue::String(ctx.get(0)?),
                ValueRef::Blob(_) => return Err(tsql_udf_err(1060, 15, 1, "Invalid TOP row count.")),
            };
            let total = if arity == 2 { Some(ctx.get(1)?) } else { None };
            let no_rows = || tsql_udf_err(10744, 15, 1, "The number of rows provided for a FETCH clause must be greater then zero.");
            match (name, value.top_count(total)) {
                ("tsql_offset", Err(e)) if e.number == 127 => Err(tsql_udf_err(
                    10742, 15, 1, "The offset specified in a OFFSET clause may not be negative.")),
                ("tsql_offset", Err(e)) if matches!(e.number, 1014 | 1060) => Err(tsql_udf_err(
                    10743, 15, 1, "The number of rows provided for a OFFSET clause must be an integer.")),
                ("tsql_fetch", Ok(0)) => Err(no_rows()),
                ("tsql_fetch", Err(e)) if e.number == 127 => Err(no_rows()),
                (_, result) => result.map_err(|e| tsql_udf_err(e.number, e.severity, e.state, e.message)),
            }
        })?;
    }
    conn.create_scalar_function("tsql_err_512", 0, det, |_ctx| {
        Err::<Value, _>(tsql_udf_err(
            512,
            16,
            1,
            "Subquery returned more than 1 value. This is not permitted when the subquery follows =, !=, <, <= , >, >= or when the subquery is used as an expression.",
        ))
    })?;
    conn.create_scalar_function("tsql_bin_key", 1, det, |ctx| {
        Ok(match ctx.get_raw(0) {
            ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Value::Blob(trim_zeros(bytes).to_vec()),
            _ => Value::Null,
        })
    })?;
    // Equal rows are found by a collation, and SQLite has one only for text.
    conn.create_scalar_function("tsql_bin_text", 1, det, |ctx| {
        Ok(match ctx.get_raw(0) {
            ValueRef::Blob(bytes) | ValueRef::Text(bytes) => Value::Text(super::hex_bytes(bytes)),
            _ => Value::Null,
        })
    })?;
    conn.create_scalar_function("tsql_text_bin", 1, det, |ctx| {
        Ok(match ctx.get_raw(0) {
            ValueRef::Text(text) => Value::Blob(text.as_chunks::<2>().0.iter().map(|pair| {
                let digit = |b: u8| char::from(b).to_digit(16).unwrap_or_default() as u8;
                digit(pair[0]) << 4 | digit(pair[1])
            }).collect()),
            _ => Value::Null,
        })
    })?;
    conn.create_collation("TSQL_BINARY", |a, b| a.trim_end_matches('0').cmp(b.trim_end_matches('0')))?;
    conn.create_scalar_function("tsql_bin_cmp", 2, det, |ctx| {
        let a = ctx.get_raw(0);
        let b = ctx.get_raw(1);
        if matches!(a, ValueRef::Null) || matches!(b, ValueRef::Null) {
            return Ok(Value::Null);
        }
        let ab: &[u8] = match a {
            ValueRef::Blob(bytes) => bytes,
            ValueRef::Text(bytes) => bytes,
            _ => return Ok(Value::Integer(0)),
        };
        let bb: &[u8] = match b {
            ValueRef::Blob(bytes) => bytes,
            ValueRef::Text(bytes) => bytes,
            _ => return Ok(Value::Integer(0)),
        };
        let ord = compare_binary(ab, bb);
        Ok(Value::Integer(match ord {
            std::cmp::Ordering::Less => -1,
            std::cmp::Ordering::Equal => 0,
            std::cmp::Ordering::Greater => 1,
        }))
    })?;

    Ok(())
}

fn trim_zeros(bytes: &[u8]) -> &[u8] {
    &bytes[..bytes.iter().rposition(|b| *b != 0).map_or(0, |last| last + 1)]
}

pub(super) fn compare_binary(a: &[u8], b: &[u8]) -> std::cmp::Ordering {
    trim_zeros(a).cmp(trim_zeros(b))
}

/// The bytes that SQL Server stores for text: 1 is UTF-16, and another number
/// is a code page. Zero, in expressions of earlier versions, is UTF-8.
pub(super) fn text_bytes(text: String, form: u16) -> Vec<u8> {
    if form == 1 {
        return text.encode_utf16().flat_map(u16::to_le_bytes).collect();
    }
    match pockettsql_types::CodePage::find(form) {
        Some(page) => page.encode(&text).into_owned(),
        None => text.into_bytes(),
    }
}
