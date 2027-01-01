// Compressed instructions expand into the same operations as their 32-bit forms.
#[derive(Clone, Copy, Default)]
pub(super) struct Ins {
    pub raw: u32,
    pub word: u32,
    pub op: u8,
    pub len: u8,
    pub rd: u8,
    pub a: u8,
    pub b: u8,
    pub f: u8,
    pub imm: u64,
}
#[inline]
pub(super) fn sx(v: u32, n: u32) -> u64 {
    (((v << (32 - n)) as i32) >> (32 - n)) as i64 as u64
}
impl Ins {
    pub fn new(raw: u32) -> Self {
        let len = if raw & 3 == 3 { 4 } else { 2 };
        let w = if len == 2 {
            expand(raw).unwrap_or(0)
        } else {
            raw
        };
        let op = (w & 127) as u8;
        let imm = match op {
            0x03 | 0x07 | 0x13 | 0x1b | 0x67 => sx(w >> 20, 12),
            0x23 | 0x27 => sx(((w >> 25) << 5) | ((w >> 7) & 31), 12),
            0x63 => sx(
                (w >> 31) << 12
                    | ((w >> 7) & 1) << 11
                    | ((w >> 25) & 63) << 5
                    | ((w >> 8) & 15) << 1,
                13,
            ),
            0x17 | 0x37 => sx(w & 0xfffff000, 32),
            0x6f => sx(
                (w >> 31) << 20 | (w & 0xff000) | ((w >> 20) & 1) << 11 | ((w >> 21) & 1023) << 1,
                21,
            ),
            _ => 0,
        };
        Self {
            raw,
            word: w,
            len,
            op,
            rd: ((w >> 7) & 31) as u8,
            a: ((w >> 15) & 31) as u8,
            b: ((w >> 20) & 31) as u8,
            f: ((w >> 12) & 7) as u8,
            imm,
        }
    }
}
fn i(op: u32, d: u32, f: u32, a: u32, k: u32) -> u32 {
    op | d << 7 | f << 12 | a << 15 | (k & 4095) << 20
}
fn r(op: u32, d: u32, f: u32, a: u32, b: u32, fun: u32) -> u32 {
    op | d << 7 | f << 12 | a << 15 | b << 20 | fun << 25
}
fn s(op: u32, f: u32, a: u32, b: u32, k: u32) -> u32 {
    op | (k & 31) << 7 | f << 12 | a << 15 | b << 20 | (k >> 5) << 25
}
fn expand(w: u32) -> Option<u32> {
    let bit = |n: u32| (w >> n) & 1;
    let field = |n: u32, width: u32| (w >> n) & ((1 << width) - 1);
    let d = field(7, 5);
    let b = field(2, 5);
    let p = 8 + field(7, 3);
    let q = 8 + field(2, 3);
    let k = field(2, 5) | bit(12) << 5;
    let sk = sx(k, 6) as u32;
    let z = 0x33;
    let u = 0x13;
    let ld = 0x03;
    let st = 0x23;
    Some(match (w & 3, w >> 13) {
        (0, 0) => {
            let k = field(7, 4) << 6 | field(11, 2) << 4 | bit(5) << 3 | bit(6) << 2;
            if k == 0 {
                return None;
            }
            i(u, q, 0, 2, k)
        }
        (0, f @ (1 | 2 | 3 | 5 | 6 | 7)) => {
            let word = f == 2 || f == 6;
            let off = field(10, 3) << 3
                | if word {
                    bit(6) << 2 | bit(5) << 6
                } else {
                    field(5, 2) << 6
                };
            if f <= 3 {
                i(
                    if f == 1 { 7 } else { ld },
                    q,
                    if word { 2 } else { 3 },
                    p,
                    off,
                )
            } else {
                s(
                    if f == 5 { 0x27 } else { st },
                    if word { 2 } else { 3 },
                    p,
                    q,
                    off,
                )
            }
        }
        (1, 0) => i(u, d, 0, d, sk),
        (1, 1) if d != 0 => i(0x1b, d, 0, d, sk),
        (1, 2) => i(u, d, 0, 0, sk),
        (1, 3) if d == 2 => {
            let n = bit(12) << 9 | field(3, 2) << 7 | bit(5) << 6 | bit(2) << 5 | bit(6) << 4;
            if n == 0 {
                return None;
            }
            i(u, 2, 0, 2, sx(n, 10) as u32)
        }
        (1, 3) if k != 0 => 0x37 | d << 7 | (sk << 12),
        (1, 4) => match field(10, 2) {
            0 => i(u, p, 5, p, k),
            1 => i(u, p, 5, p, k | 0x400),
            2 => i(u, p, 7, p, sk),
            _ => match (bit(12), field(5, 2)) {
                (0, 0) => r(z, p, 0, p, q, 32),
                (0, f) => r(z, p, [0, 4, 6, 7][f as usize], p, q, 0),
                (1, 0) => r(0x3b, p, 0, p, q, 32),
                (1, 1) => r(0x3b, p, 0, p, q, 0),
                _ => return None,
            },
        },
        (1, 5) => {
            let n = bit(12) << 11
                | bit(8) << 10
                | field(9, 2) << 8
                | bit(6) << 7
                | bit(7) << 6
                | bit(2) << 5
                | bit(11) << 4
                | field(3, 3) << 1;
            let n = sx(n, 12) as u32;
            0x6f | (n & 0x100000) << 11 | (n & 0x7fe) << 20 | (n & 0x800) << 9 | (n & 0xff000)
        }
        (1, f @ (6 | 7)) => {
            let n = bit(12) << 8
                | field(5, 2) << 6
                | bit(2) << 5
                | field(10, 2) << 3
                | field(3, 2) << 1;
            let n = sx(n, 9) as u32;
            0x63 | (f - 6) << 12
                | p << 15
                | (n & 0x1000) << 19
                | (n & 0x7e0) << 20
                | (n & 0x1e) << 7
                | (n & 0x800) >> 4
        }
        (2, 0) => i(u, d, 1, d, k),
        (2, f @ 1..=3) if f == 1 || d != 0 => {
            let n = if f == 2 {
                field(2, 2) << 6 | bit(12) << 5 | field(4, 3) << 2
            } else {
                field(2, 3) << 6 | bit(12) << 5 | field(5, 2) << 3
            };
            i(
                if f == 1 { 7 } else { ld },
                d,
                if f == 2 { 2 } else { 3 },
                2,
                n,
            )
        }
        (2, 4) => match (bit(12), d, b) {
            (0, 0, 0) => return None,
            (0, _, 0) => i(0x67, 0, 0, d, 0),
            (0, _, _) => r(z, d, 0, 0, b, 0),
            (1, 0, 0) => 0x100073,
            (1, _, 0) => i(0x67, 1, 0, d, 0),
            _ => r(z, d, 0, d, b, 0),
        },
        (2, f @ 5..=7) => {
            let n = if f == 6 {
                field(7, 2) << 6 | field(9, 4) << 2
            } else {
                field(7, 3) << 6 | field(10, 3) << 3
            };
            s(
                if f == 5 { 0x27 } else { st },
                if f == 6 { 2 } else { 3 },
                2,
                b,
                n,
            )
        }
        _ => return None,
    })
}
