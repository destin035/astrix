// Integer significands keep guest rounding, exceptions, and fused operations
// independent of the host floating-point environment.
use super::{cpu::Hart, decode::Ins, *};
const NX: u64 = 1;
const UF: u64 = 2;
const OF: u64 = 4;
const DZ: u64 = 8;
const NV: u64 = 16;
#[derive(Clone, Copy)]
struct Format {
    frac: u32,
    eb: u32,
}
const S: Format = Format { frac: 23, eb: 8 };
const D: Format = Format { frac: 52, eb: 11 };
#[derive(Clone, Copy)]
enum Mag {
    Zero,
    Num(u128, i32),
    Inf,
    Nan(bool),
}
#[derive(Clone, Copy)]
struct F {
    neg: bool,
    mag: Mag,
}
impl F {
    fn zero(s: bool) -> Self {
        Self {
            neg: s,
            mag: Mag::Zero,
        }
    }
    fn inf(s: bool) -> Self {
        Self {
            neg: s,
            mag: Mag::Inf,
        }
    }
    fn nan() -> Self {
        Self {
            neg: false,
            mag: Mag::Nan(false),
        }
    }
    fn num(s: bool, m: u128, e: i32) -> Self {
        if m == 0 {
            Self::zero(s)
        } else {
            Self {
                neg: s,
                mag: Mag::Num(m, e),
            }
        }
    }
    fn nanflag(self) -> u64 {
        if matches!(self.mag, Mag::Nan(true)) {
            NV
        } else {
            0
        }
    }
    fn is_nan(self) -> bool {
        matches!(self.mag, Mag::Nan(_))
    }
    fn flip(mut self, b: bool) -> Self {
        self.neg ^= b;
        self
    }
}
impl Format {
    fn sign(self) -> u64 {
        1 << (self.eb + self.frac)
    }
    fn bias(self) -> i32 {
        (1i32 << (self.eb - 1)) - 1
    }
    fn infinity(self) -> u64 {
        ((1u64 << self.eb) - 1) << self.frac
    }
    fn read(self, x: u64) -> F {
        let neg = x & self.sign() != 0;
        let ef = (x & self.infinity()) >> self.frac;
        let m = x & ((1 << self.frac) - 1);
        let mag = if ef == (1 << self.eb) - 1 {
            if m == 0 {
                Mag::Inf
            } else {
                Mag::Nan(m & (1 << (self.frac - 1)) == 0)
            }
        } else if ef == 0 && m == 0 {
            Mag::Zero
        } else {
            Mag::Num(
                (m | if ef == 0 { 0 } else { 1 << self.frac }) as u128,
                ef.max(1) as i32 - self.bias() - self.frac as i32,
            )
        };
        F { neg, mag }
    }
    fn encode(self, x: F, rm: u8, flags: &mut u64) -> u64 {
        let s = if x.neg { self.sign() } else { 0 };
        let (m, e) = match x.mag {
            Mag::Zero => return s,
            Mag::Inf => return s | self.infinity(),
            Mag::Nan(sn) => {
                if sn {
                    *flags |= NV
                }
                return self.infinity() | (1 << (self.frac - 1));
            }
            Mag::Num(m, e) => (m, e),
        };
        let min = 1 - self.bias();
        let mut high = (127 - m.leading_zeros()) as i32 + e;
        let scale = high.max(min) - self.frac as i32;
        let (mut q, ix) = quant(m, scale - e, rm, x.neg);
        if q >= 1u128 << (self.frac + 1) {
            q >>= 1;
            high += 1
        }
        if high > self.bias() {
            *flags |= OF | NX;
            let to_inf = matches!(rm, 0 | 4) || rm == 2 && x.neg || rm == 3 && !x.neg;
            return s | (self.infinity() - u64::from(!to_inf));
        }
        if ix {
            *flags |= NX;
            // IEEE tininess-after-rounding uses full precision with an unbounded
            // exponent, before the second rounding into the subnormal range.
            if high < min
                && (high < min - 1
                    || quant(m, high - self.frac as i32 - e, rm, x.neg).0
                        < (1u128 << (self.frac + 1)))
            {
                *flags |= UF;
            }
        }
        if q < 1 << self.frac {
            return s | (q as u64);
        }
        s | (((high.max(min) + self.bias()) as u64) << self.frac)
            | (q as u64 & ((1 << self.frac) - 1))
    }
}
// Integer part and correctly rounded remainder of m / 2^shift.
fn quant(m: u128, shift: i32, rm: u8, neg: bool) -> (u128, bool) {
    if shift <= 0 {
        return (m.checked_shl((-shift) as u32).unwrap_or(u128::MAX), false);
    }
    let q = if shift < 128 { m >> shift } else { 0 };
    let rem = if shift < 128 {
        m & ((1u128 << shift) - 1)
    } else {
        m
    };
    if rem == 0 {
        return (q, false);
    }
    let (above, tie) = if shift <= 128 {
        let h = 1u128 << (shift - 1);
        (rem > h, rem == h)
    } else {
        (false, false)
    };
    let inc = match rm {
        0 => above || tie && q & 1 != 0,
        1 => false,
        2 => neg,
        3 => !neg,
        4 => above || tie,
        _ => false,
    };
    (q + inc as u128, true)
}
fn sticky(m: u128, n: u32) -> u128 {
    if n == 0 {
        m
    } else if n >= 128 {
        u128::from(m != 0)
    } else {
        (m >> n) | u128::from(m & ((1u128 << n) - 1) != 0)
    }
}
fn norm(m: u128, e: i32, bit: u32) -> (u128, i32) {
    let shift = bit - (127 - m.leading_zeros());
    (m << shift, e - shift as i32)
}
fn add(a: F, b: F, rm: u8, flags: &mut u64) -> F {
    *flags |= a.nanflag() | b.nanflag();
    match (a.mag, b.mag) {
        (Mag::Nan(_), _) | (_, Mag::Nan(_)) => F::nan(),
        (Mag::Inf, Mag::Inf) if a.neg != b.neg => {
            *flags |= NV;
            F::nan()
        }
        (Mag::Inf, _) => a,
        (_, Mag::Inf) => b,
        (Mag::Zero, Mag::Zero) => F::zero(if a.neg == b.neg { a.neg } else { rm == 2 }),
        (Mag::Zero, _) => b,
        (_, Mag::Zero) => a,
        (Mag::Num(x, e), Mag::Num(y, f)) => {
            let (x, e) = norm(x, e, 120);
            let (y, f) = norm(y, f, 120);
            let k = e.max(f);
            let x = sticky(x, (k - e) as u32);
            let y = sticky(y, (k - f) as u32);
            if a.neg == b.neg {
                F::num(a.neg, x + y, k)
            } else if x == y {
                F::zero(rm == 2)
            } else if x > y {
                F::num(a.neg, x - y, k)
            } else {
                F::num(b.neg, y - x, k)
            }
        }
    }
}
fn mul(a: F, b: F, flags: &mut u64) -> F {
    *flags |= a.nanflag() | b.nanflag();
    let s = a.neg ^ b.neg;
    match (a.mag, b.mag) {
        (Mag::Nan(_), _) | (_, Mag::Nan(_)) => F::nan(),
        (Mag::Inf, Mag::Zero) | (Mag::Zero, Mag::Inf) => {
            *flags |= NV;
            F::nan()
        }
        (Mag::Inf, _) | (_, Mag::Inf) => F::inf(s),
        (Mag::Zero, _) | (_, Mag::Zero) => F::zero(s),
        (Mag::Num(x, e), Mag::Num(y, f)) => F::num(s, x * y, e + f),
    }
}
fn div(a: F, b: F, flags: &mut u64) -> F {
    *flags |= a.nanflag() | b.nanflag();
    let s = a.neg ^ b.neg;
    match (a.mag, b.mag) {
        (Mag::Nan(_), _) | (_, Mag::Nan(_)) => F::nan(),
        (Mag::Inf, Mag::Inf) | (Mag::Zero, Mag::Zero) => {
            *flags |= NV;
            F::nan()
        }
        (Mag::Inf, _) => F::inf(s),
        (_, Mag::Inf) | (Mag::Zero, _) => F::zero(s),
        (_, Mag::Zero) => {
            *flags |= DZ;
            F::inf(s)
        }
        (Mag::Num(x, e), Mag::Num(y, f)) => {
            let (x, e) = norm(x, e, 52);
            let (y, f) = norm(y, f, 52);
            let x = x << 70;
            F::num(s, (x / y) | u128::from(x % y != 0), e - f - 70)
        }
    }
}
fn sqrt(a: F, flags: &mut u64) -> F {
    *flags |= a.nanflag();
    match a.mag {
        Mag::Nan(_) => F::nan(),
        Mag::Zero => a,
        _ if a.neg => {
            *flags |= NV;
            F::nan()
        }
        Mag::Inf => a,
        Mag::Num(x, e) => {
            let (mut x, mut e) = norm(x, e, 52);
            if e & 1 != 0 {
                x <<= 1;
                e -= 1
            }
            x <<= 72;
            let y = x.isqrt();
            F::num(false, y | u128::from(y * y != x), e / 2 - 36)
        }
    }
}
fn integer(a: F, kind: u8, rm: u8, flags: &mut u64) -> u64 {
    let width = if kind < 2 { 32 } else { 64 };
    let unsigned = kind & 1 != 0;
    let neg = a.neg && !a.is_nan();
    let limit = if unsigned {
        if neg { 0 } else { (1u128 << width) - 1 }
    } else {
        (1u128 << (width - 1)) - u128::from(!neg)
    };
    let (v, ix) = match a.mag {
        Mag::Zero => (0, false),
        Mag::Num(x, e) if (127 - x.leading_zeros()) as i32 + e <= 64 => quant(x, -e, rm, neg),
        _ => (u128::MAX, false),
    };
    let v = if v > limit {
        *flags |= NV;
        limit
    } else {
        if ix {
            *flags |= NX
        }
        v
    };
    let v = if neg {
        (v as u64).wrapping_neg()
    } else {
        v as u64
    };
    if width == 32 {
        v as i32 as i64 as u64
    } else {
        v
    }
}
fn cmp(a: u64, b: u64, f: Format) -> std::cmp::Ordering {
    if (a | b) & !f.sign() == 0 {
        return std::cmp::Ordering::Equal;
    }
    let key = |x: u64| {
        if x & f.sign() != 0 {
            (!x) & (f.sign() - 1)
        } else {
            x | f.sign()
        }
    };
    key(a).cmp(&key(b))
}
fn class(x: u64, f: Format) -> u64 {
    let a = f.read(x);
    1 << match a.mag {
        Mag::Inf => {
            if a.neg {
                0
            } else {
                7
            }
        }
        Mag::Zero => {
            if a.neg {
                3
            } else {
                4
            }
        }
        Mag::Nan(sn) => {
            if sn {
                8
            } else {
                9
            }
        }
        Mag::Num(_, _) => match (a.neg, x & f.infinity() == 0) {
            (true, false) => 1,
            (true, true) => 2,
            (false, true) => 5,
            (false, false) => 6,
        },
    }
}
impl Hart {
    fn freg(&self, r: u8, f: Format) -> u64 {
        let x = self.fp[r as usize];
        if f.frac == 23 {
            if x >> 32 == u32::MAX as u64 {
                x as u32 as u64
            } else {
                0x7fc00000
            }
        } else {
            x
        }
    }
    fn putf(&mut self, r: u8, x: u64, f: Format) {
        self.fp[r as usize] = x | if f.frac == 23 {
            0xffff_ffff_0000_0000
        } else {
            0
        };
        self.csrs[0x300] |= 3 << 13;
    }
    pub(super) fn float(&mut self, b: &mut impl Bus, i: Ins) -> Res<()> {
        let bad = Fault(2, i.raw as u64);
        if self.csrs[0x300] & (3 << 13) == 0 {
            return Err(bad);
        }
        let w = i.word;
        let addr = self.x[i.a as usize].wrapping_add(i.imm);
        if matches!(i.op, 7 | 0x27) {
            let (n, f) = match i.f {
                2 => (4, S),
                3 => (8, D),
                _ => return Err(bad),
            };
            if i.op == 7 {
                let val = self.load(b, addr, n)?;
                self.putf(i.rd, val, f);
            } else {
                self.store(b, addr, n, self.fp[i.b as usize])?
            }
            return Ok(());
        }
        let f = match (w >> 25) & 3 {
            0 => S,
            1 => D,
            _ => return Err(bad),
        };
        let rm = if i.f == 7 {
            self.csrs[3] as u8 >> 5
        } else {
            i.f
        };
        let need_rm = || if rm <= 4 { Ok(rm) } else { Err(bad) };
        let (x, y) = (self.freg(i.a, f), self.freg(i.b, f));
        let (a, c) = (f.read(x), f.read(y));
        let mut flags = 0;
        let mut is_int = false;
        let val = if i.op != 0x53 {
            let rm = need_rm()?;
            let prod = mul(a, c, &mut flags).flip(matches!(i.op, 0x4b | 0x4f));
            let d = f
                .read(self.freg((w >> 27) as u8, f))
                .flip(matches!(i.op, 0x47 | 0x4f));
            let q = add(prod, d, rm, &mut flags);
            f.encode(q, rm, &mut flags)
        } else {
            match w >> 27 {
                n @ (0 | 1 | 2 | 3 | 11) => {
                    let rm = need_rm()?;
                    let q = match n {
                        0 | 1 => add(a, c.flip(n == 1), rm, &mut flags),
                        2 => mul(a, c, &mut flags),
                        3 => div(a, c, &mut flags),
                        11 if i.b == 0 => sqrt(a, &mut flags),
                        _ => return Err(bad),
                    };
                    f.encode(q, rm, &mut flags)
                }
                4 => {
                    let s = match i.f {
                        0 => y,
                        1 => !y,
                        2 => x ^ y,
                        _ => return Err(bad),
                    };
                    (x & !f.sign()) | (s & f.sign())
                }
                5 if i.f < 2 => {
                    flags |= a.nanflag() | c.nanflag();
                    if a.is_nan() && c.is_nan() {
                        f.infinity() | (1 << (f.frac - 1))
                    } else if a.is_nan() {
                        y
                    } else if c.is_nan() {
                        x
                    } else {
                        let ord = cmp(x, y, f);
                        if ord.is_eq() {
                            if i.f == 0 { x | y } else { x & y }
                        } else if ord.is_lt() == (i.f == 0) {
                            x
                        } else {
                            y
                        }
                    }
                }
                8 if (f.frac == 23 && i.b == 1) || (f.frac == 52 && i.b == 0) => {
                    let rm = need_rm()?;
                    let src = if i.b == 1 { D } else { S };
                    f.encode(src.read(self.freg(i.a, src)), rm, &mut flags)
                }
                20 if i.f <= 2 => {
                    is_int = true;
                    if a.is_nan() || c.is_nan() {
                        if i.f != 2 || a.nanflag() | c.nanflag() != 0 {
                            flags |= NV
                        }
                        0
                    } else {
                        let o = cmp(x, y, f);
                        u64::from(match i.f {
                            0 => o.is_le(),
                            1 => o.is_lt(),
                            _ => o.is_eq(),
                        })
                    }
                }
                24 if i.b < 4 => {
                    is_int = true;
                    integer(a, i.b, need_rm()?, &mut flags)
                }
                26 if i.b < 4 => {
                    let rm = need_rm()?;
                    let val = self.x[i.a as usize];
                    let k = match i.b {
                        0 => val as i32 as i128,
                        1 => val as u32 as i128,
                        2 => val as i64 as i128,
                        _ => val as i128,
                    };
                    f.encode(F::num(k < 0, k.unsigned_abs(), 0), rm, &mut flags)
                }
                28 if i.b == 0 && i.f <= 1 => {
                    is_int = true;
                    if i.f == 1 {
                        class(x, f)
                    } else if f.frac == 23 {
                        self.fp[i.a as usize] as i32 as i64 as u64
                    } else {
                        x
                    }
                }
                30 if i.b == 0 && i.f == 0 => self.x[i.a as usize],
                _ => return Err(bad),
            }
        };
        if is_int {
            if i.rd != 0 {
                self.x[i.rd as usize] = val
            }
        } else {
            self.putf(i.rd, val, f)
        }
        if flags != 0 {
            self.csrs[3] |= flags;
            self.csrs[0x300] |= 3 << 13
        }
        Ok(())
    }
}
