#![cfg(target_arch = "x86_64")]
use super::{Bus, cpu::Hart, decode::Ins};
mod integer;
mod loops;
mod memory;
mod registers;
use loops::LoopPlan;
use memory::MemoryPlan;
use registers::Region;
use std::{
    collections::HashMap,
    ffi::c_void,
    fs::File,
    os::fd::{AsRawFd, FromRawFd},
    ptr::NonNull,
};
const SIZE: usize = 20 << 20;
const TLB: usize = 1 << 16;
// Per translation context. A real kernel's executable working set includes
// both the networking fast path and its frequently crossed syscall boundaries.
const LOOK: usize = 1 << 15;
#[repr(C)]
#[derive(Clone, Copy)]
pub(super) struct Page {
    tag: u64,
    bias: u64,
}
// A match includes the page and the low alignment bits. A zero tag is
// valid only in slot zero, which always starts with an impossible low bit.
fn page_tag(va: u64) -> u64 {
    va & !4095
}
const EMPTY: Page = Page { tag: 0, bias: 0 };
// Adjacent read and write entries keep independent permission checks but
// share a cache line and a single register for the current SUM bank.
type Slot = [Page; 2];
#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    tag: u64,
    code: u64,
}
const MISS: Entry = Entry {
    tag: u64::MAX,
    code: 0,
};
// Keep the JIT hot state in predictable cache lines, especially LR/SC reservation fields.
#[repr(C, align(64))]
struct Context {
    x: *mut u64,
    ram_bias: u64,
    guest_page: u64,
    ram_base: u64,
    ram_last: u64,
    pages: *const Slot,

    lookup: *const Entry,
    remaining: i64,
    reason: u64,
    monitor: u64,
    reservation: u64,
    reservation_size: u64,
    fp: *mut u64,
    mxcsr: u32,
    saved: u32,
    flags: u32,
    dirty: u32,
    round: u32,
    allowed_status: u32,
    csrs: *mut [u64; 4096],
    bus: *const std::ffi::c_void,
    update_status: unsafe extern "C" fn(*mut Context, u64, u64) -> u64,
    fp_active: u32,
    frm: u32,
    supervisor: bool,
    access_views: [*const Slot; 2],
    can_sum: bool,
    // Written by each loop guard before its first use in generated code.
    loop_bias: std::mem::MaybeUninit<[u64; MAP.len()]>,
    loop_left: std::mem::MaybeUninit<u64>,
}
// The low bit of sstatus is reserved. Return it set when an interrupt
// needs service, or return all ones before committing an unsupported write.
unsafe extern "C" fn update_status<B: Bus>(ctx: *mut Context, op: u64, value: u64) -> u64 {
    let ctx = unsafe { &mut *ctx };
    if !ctx.supervisor || ctx.dirty != 0 {
        return u64::MAX;
    }
    let csrs = unsafe { &mut *ctx.csrs };
    let old = csrs[0x300];
    let new = match op {
        1 => (old & !super::system::SUPMASK) | (value & super::system::SUPMASK),
        2 => old | (value & super::system::SUPMASK),
        _ => old & !(value & super::system::SUPMASK),
    };
    let sum = usize::from(new & (1 << 18) != 0);
    // MXR changes the translation context. SUM chooses a separate bank
    // within it, which may still need allocating outside native execution.
    if (old ^ new) & (1 << 19) != 0 || sum != 0 && !ctx.can_sum {
        return u64::MAX;
    }
    ctx.pages = ctx.access_views[sum];
    ctx.round = if new & (3 << 13) == 0 {
        u32::MAX
    } else {
        ctx.frm
    };
    csrs[0x300] = new;
    // Only supervisor writes reach this point. Evaluate the effective
    // mask here, after the write, rather than twice on every JIT entry.
    let mask = super::system::interrupt_mask(csrs, 1);
    let bus = unsafe { &*ctx.bus.cast::<B>() };
    let irq = mask != 0 && mask & (csrs[0x344] | bus.interrupt_lines()) != 0;
    super::system::sstatus(old) | u64::from(irq)
}
const LOOP_BIAS: i32 = std::mem::offset_of!(Context, loop_bias) as i32;
const LOOP_LEFT: i32 = std::mem::offset_of!(Context, loop_left) as i32;
const UPDATE_STATUS: i32 = std::mem::offset_of!(Context, update_status) as i32;
const FP_ACTIVE: i32 = std::mem::offset_of!(Context, fp_active) as i32;
const X: i32 = std::mem::offset_of!(Context, x) as i32;
const BIAS: i32 = std::mem::offset_of!(Context, ram_bias) as i32;
const GUEST_PAGE: i32 = std::mem::offset_of!(Context, guest_page) as i32;
const BASE: i32 = std::mem::offset_of!(Context, ram_base) as i32;
const LAST: i32 = std::mem::offset_of!(Context, ram_last) as i32;
const PAGES: i32 = std::mem::offset_of!(Context, pages) as i32;
const LOOKUP: i32 = std::mem::offset_of!(Context, lookup) as i32;
const REM: i32 = std::mem::offset_of!(Context, remaining) as i32;
const WHY: i32 = std::mem::offset_of!(Context, reason) as i32;
const RES: i32 = std::mem::offset_of!(Context, reservation) as i32;
const RSZ: i32 = std::mem::offset_of!(Context, reservation_size) as i32;
const FP: i32 = std::mem::offset_of!(Context, fp) as i32;
const MXCSR: i32 = std::mem::offset_of!(Context, mxcsr) as i32;
const SAVED: i32 = std::mem::offset_of!(Context, saved) as i32;
const ALLOWED_STATUS: i32 = std::mem::offset_of!(Context, allowed_status) as i32;
const CSRS: i32 = std::mem::offset_of!(Context, csrs) as i32;
const ROUND: i32 = std::mem::offset_of!(Context, round) as i32;
const FLAGS: i32 = std::mem::offset_of!(Context, flags) as i32;
const DIRTY: i32 = std::mem::offset_of!(Context, dirty) as i32;
unsafe extern "C" {
    fn memfd_create(name: *const std::ffi::c_char, flags: u32) -> i32;
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}
struct Code {
    w: NonNull<u8>,
    x: NonNull<u8>,
    len: usize,
    cold: usize,
}
impl Code {
    fn new() -> Option<Self> {
        let fd = unsafe { memfd_create(c"astrix-native".as_ptr(), 1) };
        if fd < 0 {
            return None;
        }
        let f = unsafe { File::from_raw_fd(fd) };
        f.set_len(SIZE as u64).ok()?;
        let map = |prot| unsafe { mmap(std::ptr::null_mut(), SIZE, prot, 1, f.as_raw_fd(), 0) };
        let w = map(3);
        if w as isize == -1 {
            return None;
        }
        let x = map(5);
        if x as isize == -1 {
            unsafe { munmap(w, SIZE) };
            return None;
        }
        Some(Self {
            w: NonNull::new(w.cast())?,
            x: NonNull::new(x.cast())?,
            len: 0,
            cold: SIZE,
        })
    }
    fn addr(&self, n: usize) -> u64 {
        (unsafe { self.x.as_ptr().add(n) }) as u64
    }
    fn append(&mut self, b: &[u8]) -> usize {
        let at = self.len;
        assert!(at + b.len() <= self.cold);
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), self.w.as_ptr().add(at), b.len()) };
        self.len += b.len();
        at
    }
    fn append_cold(&mut self, b: &[u8]) -> usize {
        assert!(b.len() <= self.cold - self.len);
        self.cold -= b.len();
        unsafe {
            std::ptr::copy_nonoverlapping(b.as_ptr(), self.w.as_ptr().add(self.cold), b.len())
        };
        self.cold
    }
    fn patch(&mut self, at: usize, target: usize) {
        let v = (target as i64 - at as i64 - 4) as i32;
        assert!(at + 4 <= self.len || at >= self.cold && at + 4 <= SIZE);
        unsafe {
            std::ptr::copy_nonoverlapping(v.to_le_bytes().as_ptr(), self.w.as_ptr().add(at), 4)
        }
    }
}
impl Drop for Code {
    fn drop(&mut self) {
        unsafe {
            munmap(self.w.as_ptr().cast(), SIZE);
            munmap(self.x.as_ptr().cast(), SIZE);
        }
    }
}
// Each hart lane owns its JIT. It can migrate, but never executes concurrently.
unsafe impl Send for Code {}
const A: u8 = 0;
const C: u8 = 1;
const D: u8 = 2;
const BX: u8 = 3;
const BP: u8 = 5;
const SI: u8 = 6;
const DI: u8 = 7;
const R8: u8 = 8;
const R9: u8 = 9;
const R10: u8 = 10;
const R11: u8 = 11;
const TLB_BASE: u8 = 12;
const BUD: u8 = 13;
const G: u8 = 14;
const CT: u8 = 15;
// Global register mapping persists across translated blocks, including calls.
const MAP: [(u8, u8); 8] = [
    (2, BX),
    (8, BP),
    (10, R8),
    (11, R9),
    (12, R10),
    (13, R11),
    (14, SI),
    (15, DI),
];
fn lookup_index(pc: u64) -> usize {
    (((pc >> 1) ^ (pc >> 14)) as usize) & (LOOK - 1)
}
// A bounded presence filter for the dispatch table. Collisions only trigger
// the exact tag scan; a real PC is always even, unlike either empty marker.
fn exec_bucket(vpn: u64) -> usize {
    ((vpn ^ (vpn >> 10) ^ (vpn >> 20)) as usize) & 1023
}
// Center the register file so every spill fits a signed byte displacement.
const X_CENTER: usize = 16;
fn x_offset(g: u8) -> i32 {
    (g as i32 - X_CENTER as i32) * 8
}
#[derive(Default)]
struct E {
    region: Region,
    // A spill leaves its source live until another instruction or label.
    spill: Option<(usize, u8, u8)>,
    v: Vec<u8>,
}
impl E {
    fn b(&mut self, x: u8) {
        self.v.push(x)
    }
    fn d(&mut self, x: i32) {
        self.v.extend(x.to_le_bytes())
    }
    fn q(&mut self, x: u64) {
        self.v.extend(x.to_le_bytes())
    }
    fn rex(&mut self, w: bool, r: u8, x: u8, m: u8) {
        let b = 0x40 | ((w as u8) << 3) | ((r >> 3) << 2) | ((x >> 3) << 1) | (m >> 3);
        if b != 0x40 {
            self.b(b)
        }
    }
    fn rr(&mut self, w: bool, op: u8, d: u8, s: u8) {
        self.rex(w, s, 0, d);
        self.b(op);
        self.b(0xc0 | ((s & 7) << 3) | (d & 7));
    }
    fn rr2(&mut self, w: bool, op: u8, d: u8, s: u8) {
        self.rex(w, d, 0, s);
        self.b(0x0f);
        self.b(op);
        self.b(0xc0 | ((d & 7) << 3) | (s & 7));
    }
    fn mem(&mut self, w: bool, op: &[u8], r: u8, b: u8, off: i32) {
        self.rex(w, r, 0, b);
        self.v.extend(op);
        let mode = if off == 0 && b & 7 != 5 {
            0
        } else if i8::try_from(off).is_ok() {
            0x40
        } else {
            0x80
        };
        self.b(mode | ((r & 7) << 3) | (b & 7));
        if b & 7 == 4 {
            self.b(0x24);
        }
        if mode == 0x40 {
            self.b(off as u8)
        } else if mode == 0x80 {
            self.d(off)
        }
    }
    fn indexed(&mut self, w: bool, op: &[u8], r: u8, base: u8, index: u8, off: i32) {
        self.rex(w, r, index, base);
        self.v.extend(op);
        self.sib(r, base, index, 0, off);
    }
    fn sib(&mut self, r: u8, base: u8, index: u8, scale: u8, off: i32) {
        let mode = if off == 0 && base & 7 != 5 {
            0
        } else if i8::try_from(off).is_ok() {
            0x40
        } else {
            0x80
        };
        self.b(mode | ((r & 7) << 3) | 4);
        self.b((scale << 6) | ((index & 7) << 3) | (base & 7));
        if mode == 0x40 {
            self.b(off as u8)
        } else if mode == 0x80 {
            self.d(off)
        }
    }
    fn mov(&mut self, d: u8, s: u8) {
        if d != s {
            self.rr(true, 0x89, d, s)
        }
    }
    fn load(&mut self, d: u8, b: u8, off: i32) {
        self.mem(true, &[0x8b], d, b, off)
    }
    fn save(&mut self, b: u8, off: i32, s: u8) {
        self.mem(true, &[0x89], s, b, off)
    }
    fn imm(&mut self, d: u8, v: u64) {
        if v <= u32::MAX as u64 {
            self.rex(false, 0, 0, d);
            self.b(0xb8 | (d & 7));
            self.d(v as i32)
        } else if v as i64 == v as i32 as i64 {
            self.rex(true, 0, 0, d);
            self.b(0xc7);
            self.b(0xc0 | (d & 7));
            self.d(v as i32)
        } else {
            self.rex(true, 0, 0, d);
            self.b(0xb8 | (d & 7));
            self.q(v)
        }
    }
    fn guest_pc(&mut self, r: u8, pc: u64, relative: bool) {
        if !relative {
            self.imm(r, pc);
        } else if pc as i32 as i64 as u64 == pc {
            self.load(r, CT, GUEST_PAGE);
            self.alu_i(true, r, 0, pc as i32);
        } else {
            self.imm(r, pc);
            self.mem(true, &[0x03], r, CT, GUEST_PAGE);
        }
    }
    fn alu_i(&mut self, w: bool, r: u8, k: u8, v: i32) {
        if v == 0 && matches!(k, 0 | 5 | 6) {
            return;
        }
        self.rex(w, 0, 0, r);
        if i8::try_from(v).is_ok() {
            self.b(0x83);
            self.b(0xc0 | (k << 3) | (r & 7));
            self.b(v as u8)
        } else {
            if r == A {
                self.b(5 + (k << 3));
            } else {
                self.b(0x81);
                self.b(0xc0 | (k << 3) | (r & 7));
            }
            self.d(v)
        }
    }
    fn shift(&mut self, w: bool, r: u8, k: u8, n: u8) {
        if n == 0 {
            return;
        }
        self.rex(w, 0, 0, r);
        self.b(if n == 1 { 0xd1 } else { 0xc1 });
        self.b(0xc0 | (k << 3) | (r & 7));
        if n != 1 {
            self.b(n)
        }
    }
    fn shift_cl(&mut self, w: bool, r: u8, k: u8) {
        self.rex(w, 0, 0, r);
        self.b(0xd3);
        self.b(0xc0 | (k << 3) | (r & 7))
    }
    fn shift_reg(&mut self, w: bool, r: u8, src: u8, count: u8, k: u8) {
        if std::is_x86_feature_detected!("bmi2") {
            // SHLX, SHRX and SARX read the count without clobbering RCX.
            let pp = match k {
                4 => 1,
                5 => 3,
                _ => 2,
            };
            self.v.extend([
                0xc4,
                0xe2 ^ ((r & 8) << 4) ^ ((src & 8) << 2),
                ((w as u8) << 7) | ((!count & 15) << 3) | pp,
                0xf7,
                0xc0 | ((r & 7) << 3) | (src & 7),
            ]);
        } else {
            self.mov(C, count);
            self.mov(r, src);
            self.shift_cl(w, r, k);
        }
    }
    fn set(&mut self, r: u8, c: u8) {
        self.b(0x40 | (r >> 3));
        self.v.extend([0x0f, 0x90 | c, 0xc0 | (r & 7)]);
        self.b(0x40 | ((r >> 3) << 2) | (r >> 3));
        self.v.extend([0x0f, 0xb6, 0xc0 | ((r & 7) << 3) | (r & 7)])
    }
    fn j(&mut self, cond: Option<u8>) -> usize {
        match cond {
            Some(c) => self.v.extend([0x0f, 0x80 | c]),
            None => self.b(0xe9),
        }
        let at = self.v.len();
        self.d(0);
        at
    }
    fn patch(&mut self, at: usize, to: usize) {
        self.v[at..at + 4].copy_from_slice(&((to as i64 - at as i64 - 4) as i32).to_le_bytes())
    }
    fn here(&mut self, at: usize) {
        self.spill = None;
        self.patch(at, self.v.len())
    }
    fn forwarded(&self, g: u8) -> Option<u8> {
        self.spill
            .filter(|&(pc, rd, _)| pc == self.v.len() && rd == g)
            .map(|(_, _, r)| r)
    }
    fn get(&mut self, g: u8, tmp: u8) -> u8 {
        if g == 0 {
            self.rr(false, 0x31, tmp, tmp);
            tmp
        } else if let Some(r) = self.mapped(g) {
            r
        } else {
            if let Some(r) = self.forwarded(g) {
                self.mov(tmp, r);
            } else {
                self.load(tmp, G, x_offset(g));
            }
            tmp
        }
    }
    fn put(&mut self, g: u8, r: u8) {
        if g != 0 {
            if let Some(d) = self.mapped(g) {
                self.mov(d, r)
            } else {
                self.save(G, x_offset(g), r);
                self.spill = Some((self.v.len(), g, r));
            }
        }
    }
    fn memory_value(&mut self, i: Ins, base: u8, index: Option<u8>, disp: i32) {
        let f = i.f;
        let n = 1 << (f & 3);
        let write = i.op == 0x23;
        let access = |e: &mut E, w: bool, op: &[u8], r: u8| {
            if let Some(index) = index {
                e.indexed(w, op, r, base, index, disp);
            } else {
                e.mem(w, op, r, base, disp);
            }
        };
        if write {
            let r = self.get(i.b, C);
            if n == 2 {
                self.b(0x66)
            }
            if n == 1 && (4..8).contains(&r) {
                self.b(0x40)
            }
            access(self, n == 8, &[if n == 1 { 0x88 } else { 0x89 }], r);
        } else {
            let r = self.mapped(i.rd).unwrap_or(C);
            if n == 4 && f == 2 {
                access(self, true, &[0x63], r)
            } else if n <= 2 {
                access(
                    self,
                    f < 4,
                    &[
                        0x0f,
                        match (n, f < 4) {
                            (1, true) => 0xbe,
                            (2, true) => 0xbf,
                            (1, false) => 0xb6,
                            _ => 0xb7,
                        },
                    ],
                    r,
                )
            } else {
                access(self, n == 8, &[0x8b], r)
            }
            self.put(i.rd, r);
        }
    }
    fn update_status(&mut self, op: u8) {
        // The entry trampoline keeps six guest registers in SysV caller-save
        // registers. Preserve those across the board callback and align RSP.
        for r in [SI, DI, R8, R9, R10, R11, D] {
            self.push(r);
        }
        self.mov(DI, CT);
        self.imm(SI, op as u64);
        self.mov(D, A);
        self.mem(false, &[0xff], 2, CT, UPDATE_STATUS);
        for r in [D, R11, R10, R9, R8, DI, SI] {
            self.pop(r);
        }
    }
    fn finish(&mut self, ops: i32) {
        self.alu_i(true, BUD, 5, ops)
    }
    fn push(&mut self, r: u8) {
        if r >= 8 {
            self.b(0x41)
        }
        self.b(0x50 | (r & 7))
    }
    fn pop(&mut self, r: u8) {
        if r >= 8 {
            self.b(0x41)
        }
        self.b(0x58 | (r & 7))
    }
}
#[derive(Clone, Copy)]
enum Dispatch {
    Direct,
    Indirect,
    Return,
}
struct Trampoline {
    enter: usize,
    exit: usize,
    dispatch: [usize; 3],
    slow: usize,
    interpret: usize,
    page_exits: usize,
    end: usize,
    relative_fault: [usize; super::cpu::BLOCK_LEN],
}
fn trampoline(code: &mut Code) -> Trampoline {
    let mut e = E::default();
    for r in [BX, BP, TLB_BASE, BUD, G, CT] {
        e.push(r)
    }
    e.mov(CT, DI);
    e.mov(A, SI);
    e.load(G, CT, X);
    e.load(BUD, CT, REM);
    e.load(TLB_BASE, CT, PAGES);
    for (g, r) in MAP {
        e.load(r, G, x_offset(g))
    }
    e.v.extend([0xff, 0xe0]); // jmp rax
    let exit = e.v.len();
    e.mem(false, &[0x83], 7, CT, FP_ACTIVE);
    e.b(0);
    let integer_exit = e.j(Some(4));
    e.mem(false, &[0x0f, 0xae], 3, CT, FLAGS);
    e.mem(false, &[0x0f, 0xae], 2, CT, SAVED);
    e.here(integer_exit);
    for (g, r) in MAP {
        e.save(G, x_offset(g), r)
    }
    e.save(CT, REM, BUD);
    for r in [CT, G, BUD, TLB_BASE, BP, BX] {
        e.pop(r)
    }
    e.b(0xc3);
    let interpret = e.v.len();
    e.imm(D, 1);
    e.save(CT, WHY, D);
    let leave = e.j(None);
    e.patch(leave, exit);
    // Share the debit and PC relocation across all precise fault sites
    // with the same number of retired instructions.
    let relative_fault = std::array::from_fn(|n| {
        let at = e.v.len();
        e.finish(n as i32);
        e.mem(true, &[0x03], A, CT, GUEST_PAGE);
        let fault = e.j(None);
        e.patch(fault, interpret);
        at
    });
    let relative_exit = e.v.len();
    e.mem(true, &[0x03], A, CT, GUEST_PAGE);
    let leave = e.j(None);
    e.patch(leave, exit);

    // Lookup hits consume RAX for the page base. Recover the exact PC
    // from the validated entry only when it names an interpreted block.
    let slow = e.v.len();
    e.v.extend([0x48, 0x8b, 0x04, 0xca]); // mov rax,[rdx+rcx*8]
    let leave = e.j(None);
    e.patch(leave, interpret);
    // Distinguish direct, indirect and return targets for the host branch
    // predictor, without replicating the lookup inside translated blocks.
    let dispatch = std::array::from_fn(|_| {
        let start = e.v.len();
        // Keep the low zero bit of the aligned PC for scaled addressing.
        // The masked index never includes the wrapped bits of RORX.
        if std::is_x86_feature_detected!("bmi2") {
            e.v.extend([0xc4, 0xe3, 0x7b, 0xf0, 0xc8, 13]);
        } else {
            e.rr(false, 0x89, C, A);
            e.shift(false, C, 5, 13);
        }
        e.rr(false, 0x31, C, A);
        e.alu_i(false, C, 4, ((LOOK - 1) * 2) as i32);
        e.load(D, CT, LOOKUP);
        e.v.extend([0x48, 0x3b, 0x04, 0xca]); // cmp rax,[rdx+rcx*8]
        let alternate = e.j(Some(5));
        let hit = e.v.len();
        e.alu_i(true, A, 4, -4096);
        e.save(CT, GUEST_PAGE, A);
        e.v.extend([0xff, 0x64, 0xca, 8]); // jmp [rdx+rcx*8+8]
        e.here(alternate);
        e.alu_i(false, C, 6, 2);
        e.v.extend([0x48, 0x3b, 0x04, 0xca]);
        let other = e.j(Some(4));
        e.patch(other, hit);
        let miss = e.j(None);
        e.patch(miss, exit);
        start
    });
    // A direct relocatable edge can exit only to an aligned offset in
    // its own guest page. Emit these ten-byte landing sites just once.
    let page_exits = e.v.len();
    for pc in (0..4096).step_by(2) {
        debug_assert_eq!(e.v.len(), page_exits + pc * 5);
        e.imm(A, pc as u64);
        let leave = e.j(None);
        e.patch(leave, relative_exit);
    }
    let base = code.append(&e.v);
    Trampoline {
        enter: base,
        exit: base + exit,
        dispatch: dispatch.map(|d| base + d),
        slow: base + slow,
        interpret: base + interpret,
        page_exits: base + page_exits,
        end: code.len,
        relative_fault: relative_fault.map(|pos| base + pos),
    }
}
#[derive(Clone, Copy)]
enum BlockState {
    Slow,
    Code(usize),
}
// A direct chain stays on one executable guest page. Its emitted code depends
// on that physical backing, its guest PC and instruction semantics, not on satp.
#[derive(Clone, Copy, Hash, PartialEq, Eq)]
struct CodeKey {
    pc: u64,
    revision: u64,
    features: u8,
    // Only the final halfword of a page can need a second mapping.
    continuation: u16,
}
#[derive(Clone, Copy)]
enum Edge {
    Taken(u8),
    Fallthrough,
    Guarded,
}
#[derive(Clone, Copy)]
struct Link {
    at: u32,
    skip: u16,
    kind: Edge,
}
impl Link {
    fn falls_into(self, end: usize) -> bool {
        self.skip == 0
            && match self.kind {
                Edge::Taken(_) => false,
                Edge::Fallthrough => self.at as usize + 4 == end,
                Edge::Guarded => self.at as usize + 9 == end,
            }
    }
    fn patch(self, code: &mut Code, entry: usize) {
        // A single edge starts as JLE exit; JMP exit. If the jump can't
        // be removed by layout, turn the pair into JG target; JMP exit.
        let at = self.at as usize;
        code.patch(at, entry + self.skip as usize);
        if matches!(self.kind, Edge::Guarded) {
            // Each guard starts with a two-byte Jcc before the checked
            // displacement. Only the owning hart patches its code.
            unsafe { code.w.as_ptr().add(at - 1).write(0x8f) };
        }
    }
}
struct InstructionPage {
    regions: Vec<Region>,
    image: Box<[u8; 4096]>,
    checked_at: u64,
    revision: u64,
}
struct Translations {
    code: Code,
    stub: Trampoline,
    compiler: Compiler,
    blocks: HashMap<CodeKey, BlockState>,
    pending: HashMap<CodeKey, (Link, Vec<Link>)>,
    pages: HashMap<u64, InstructionPage>,
    seen: Box<[u64]>,
    serial: u64,
}
#[derive(Default)]
struct AccessBank {
    slots: Box<[Slot]>,
    touched: Vec<usize>,
}
impl AccessBank {
    fn ensure(&mut self) {
        if self.slots.is_empty() {
            // All-zero tags cannot match outside slot zero. Leave unused
            // pages physically unbacked until the first access.
            self.slots = unsafe { Box::<[Slot]>::new_zeroed_slice(TLB).assume_init() };
            self.slots[0] = [Page {
                tag: u64::MAX,
                bias: 0,
            }; 2];
        }
    }
    fn clear(&mut self) {
        for i in self.touched.drain(..) {
            self.slots[i] = [EMPTY; 2];
        }
        if let Some(z) = self.slots.first_mut() {
            *z = [Page {
                tag: u64::MAX,
                bias: 0,
            }; 2];
        }
    }
}
struct Native {
    serial: u64,
    code_epoch: u64,
    touched_lookup: Vec<usize>,
    executable_buckets: Box<[u16]>,
    lookup: Box<[Entry]>,
    banks: [AccessBank; 2],
    epoch: u64,
}
pub(super) enum Resume {
    Dispatch,
    Interpret,
    Interrupt,
    Ecall,
    Sret,
}
pub(super) struct Outcome {
    pub pc: u64,
    pub done: usize,
    pub resume: Resume,
}
impl Native {
    fn new(translated: bool) -> Self {
        let mut banks = [AccessBank::default(), AccessBank::default()];
        if translated {
            banks[0].ensure();
        }
        Self {
            lookup: {
                // Empty executable slots may be untouched zero pages. Only
                // PC zero can match a zero tag, in either slot of its pair.
                let mut slots = unsafe { Box::<[Entry]>::new_zeroed_slice(LOOK).assume_init() };
                slots[lookup_index(0)] = MISS;
                slots[lookup_index(0) ^ 1] = MISS;
                slots
            },
            banks,
            epoch: u64::MAX,
            serial: 0,
            code_epoch: u64::MAX,
            touched_lookup: Vec::new(),
            executable_buckets: vec![0; 1024].into_boxed_slice(),
        }
    }
    fn reset_lookup(&mut self) {
        self.executable_buckets.fill(0);
        for i in self.touched_lookup.drain(..) {
            self.lookup[i] = MISS;
        }
    }
    fn reset_data(&mut self, epoch: u64) {
        for bank in &mut self.banks {
            bank.clear();
        }
        self.epoch = epoch;
    }
    fn fence_address(&mut self, va: u64) {
        let vpn = va >> 12;
        let tag = page_tag(va);
        let i = (va >> 12) as usize & (TLB - 1);
        for bank in &mut self.banks {
            if let Some(slot) = bank.slots.get_mut(i) {
                for e in slot {
                    if e.tag == tag {
                        e.tag = u64::MAX;
                    }
                }
            }
        }
        // The previous page's last instruction may also fetch from this
        // mapping. No direct link is ever patched to that instruction.
        let previous = tag.wrapping_sub(2);
        let index = lookup_index(previous);
        for i in [index, index ^ 1] {
            let entry = &mut self.lookup[i];
            if entry.tag == previous {
                entry.tag = u64::MAX - 2;
                self.executable_buckets[exec_bucket(previous >> 12)] -= 1;
            }
        }
        let used = &mut self.executable_buckets[exec_bucket(vpn)];
        if *used != 0 {
            // Each aligned pair of PCs hashes to both adjacent slots.
            for off in (0..4096).step_by(2) {
                let e = &mut self.lookup[lookup_index((vpn << 12) | off)];
                if e.code != 0 && e.tag & 1 == 0 && e.tag >> 12 == vpn {
                    e.tag = u64::MAX - 2;
                    *used -= 1;
                }
            }
        }
    }
    pub(super) fn remember(&mut self, epoch: u64, kind: usize, va: u64, ptr: u64, sum: usize) {
        if self.epoch != epoch || kind == 0 {
            return;
        }
        let tag = page_tag(va);
        let bank = &mut self.banks[sum];
        let i = (va >> 12) as usize & (TLB - 1);
        let Some(slot) = bank.slots.get_mut(i) else {
            return;
        };
        if i != 0 && slot[0].tag == 0 && slot[1].tag == 0 {
            bank.touched.push(i);
        }
        slot[kind - 1] = Page {
            tag,
            bias: ptr.wrapping_sub(va),
        };
    }
    fn run<B: Bus>(
        &mut self,
        translations: &mut Translations,
        h: &mut Hart,
        b: &mut B,
        decoded: &mut [super::cpu::Block],
        budget: usize,
    ) -> Option<Outcome> {
        let pc = h.pc;
        if pc & 1 != 0 {
            return None;
        }
        if translations.code.cold - translations.code.len < 65536
            || translations.pages.len() > 3072
            || translations.blocks.len() >= 131072
        {
            translations.clear();
        }
        let mapped_fetch = h.mode != 3 && h.csrs[0x180] >> 60 != 0;
        let code_epoch = if mapped_fetch {
            h.mapping_fence
        } else {
            h.instruction_fence
        };
        if self.code_epoch != code_epoch || self.serial != translations.serial {
            self.reset_lookup();
            self.code_epoch = code_epoch;
            self.serial = translations.serial;
        }
        if self.epoch != h.mapping_fence {
            self.reset_data(h.mapping_fence);
            // Refill a freshly invalidated data TLB by executing one block
            // through the ordinary checked interpreter rather than entering
            // native code to fault back out on its first load.
            if h.data_translation() {
                return None;
            }
        }
        let index = lookup_index(pc);
        let entry = self.lookup[index];
        let entrypoint = if entry.tag == pc {
            entry.code
        } else if self.lookup[index ^ 1].tag == pc {
            self.lookup[index ^ 1].code
        } else {
            let physical = h.translate(b, pc, 0).ok()?;
            let ppn = physical >> 12;
            let revision = if let Some(page) = translations.pages.get_mut(&ppn) {
                if page.checked_at != h.instruction_fence {
                    let mut snapshot = [0; 4096];
                    if b.code_page(physical & !4095, &mut snapshot)
                        && page.image.as_ref() != &snapshot
                    {
                        page.image.copy_from_slice(&snapshot);
                        page.regions = Region::find(&snapshot);
                        page.revision = page.revision.wrapping_add(1);
                    }
                    page.checked_at = h.instruction_fence;
                }
                page.revision
            } else {
                let mut image = Box::new([0u8; 4096]);
                if b.code_page(physical & !4095, &mut image) {
                    translations.pages.insert(
                        ppn,
                        InstructionPage {
                            regions: Region::find(&image),
                            image,
                            checked_at: h.instruction_fence,
                            revision: 0,
                        },
                    );
                    0
                } else {
                    h.instruction_fence
                }
            };
            // Relocatable code from a shared physical text page is independent
            // of where each process maps it. Materialize the true VA on exits,
            // traps, AUIPC and link-register writes.
            let relative = pc != physical;
            // Decode both halves through the normal fetch path before
            // reusing code, even when the physical first page is shared.
            let continuation = if pc & 4095 == 4094 {
                (super::cpu::Blocks::get(decoded, h, b).ok()?[0].raw >> 16) as u16
            } else {
                0
            };
            let key = CodeKey {
                continuation,
                pc: physical,
                revision,
                features: h.data_translation() as u8 | ((relative as u8) << 1),
            };
            let block = match translations.blocks.get(&key) {
                Some(&BlockState::Code(at)) => Some(at),
                Some(&BlockState::Slow) => None,
                None => {
                    // Cold one-shot paths need not fill the executable cache. A
                    // collision only admits code sooner; it can never select code.
                    let hash = (key.pc ^ (key.pc >> 19) ^ physical.rotate_left(23))
                        .wrapping_mul(0x9e3779b97f4a7c15);
                    let bit = 1u64 << (hash >> 58);
                    let seen = &mut translations.seen[((hash >> 38) as usize) & 8191];
                    if *seen & bit == 0 {
                        *seen |= bit;
                        return None;
                    }
                    let ops = super::cpu::Blocks::get(decoded, h, b).ok()?;
                    if let Some(page) = translations.pages.get(&ppn) {
                        // No newly emitted instructions may be attributed to a
                        // snapshot they differ from (a guest store before FENCE.I).
                        let mut off = (pc & 4095) as usize;
                        if !ops.iter().all(|op| {
                            let n = (op.len as usize).min(4096 - off);
                            let matches =
                                page.image.get(off..off + n) == Some(&op.raw.to_le_bytes()[..n]);
                            off += n;
                            matches
                        }) {
                            return None;
                        }
                    }
                    let mut extended = [Ins::default(); 48];
                    let mut len = ops.len();
                    extended[..len].copy_from_slice(ops);
                    if len == super::cpu::BLOCK_LEN
                        && !matches!(ops[len - 1].op, 0 | 0x63 | 0x67 | 0x6f | 0x73 | 0x0f)
                        && let Some(page) = translations.pages.get(&ppn)
                    {
                        let mut off = (pc & 4095) as usize
                            + ops.iter().map(|i| i.len as usize).sum::<usize>();
                        while len < extended.len() && off + 4 <= 4096 {
                            let raw =
                                u32::from_le_bytes(page.image[off..off + 4].try_into().unwrap());
                            let i = Ins::new(if raw & 3 == 3 { raw } else { raw & 0xffff });
                            if !h.isa.permits(i)
                                || !matches!(
                                    i.op,
                                    3 | 0x23
                                        | 7
                                        | 0x27
                                        | 0x43
                                        | 0x47
                                        | 0x4b
                                        | 0x4f
                                        | 0x53
                                        | 0x13
                                        | 0x1b
                                        | 0x33
                                        | 0x3b
                                        | 0x63
                                )
                            {
                                break;
                            }
                            extended[len] = i;
                            len += 1;
                            off += i.len as usize;
                            if i.op == 0x63 {
                                break;
                            }
                        }
                    }
                    translations.compile(key, h, ops, &extended[..len])
                }
            };
            let addr = translations
                .code
                .addr(block.unwrap_or(translations.stub.slow));
            // Keep the displaced target reachable. Alternating indirect
            // branches must not repeatedly translate each other out of line.
            if entry.code != 0 && entry.tag & 1 == 0 {
                let old = std::mem::replace(&mut self.lookup[index ^ 1], entry);
                if old.code != 0 && old.tag & 1 == 0 {
                    self.executable_buckets[exec_bucket(old.tag >> 12)] -= 1;
                }
                if old.code == 0 {
                    self.touched_lookup.push(index ^ 1);
                }
            }
            self.executable_buckets[exec_bucket(pc >> 12)] += 1;
            if entry.code == 0 {
                self.touched_lookup.push(index);
            }
            self.lookup[index] = Entry {
                tag: pc,
                code: addr,
            };
            addr
        };
        if entrypoint == translations.code.addr(translations.stub.slow) {
            return None;
        }
        let (ptr, base, len) = b.native_ram()?;

        let supervisor = h.mode == 1 && h.data_translation();
        let sum = usize::from(supervisor && h.csrs[0x300] & (1 << 18) != 0);
        if sum != 0 {
            self.banks[1].ensure();
        }
        // An unused SUM=1 bank need not be mapped into the host process.
        // The first native attempt exits to the normal CSR path and returns
        // here with SUM set; only then can translated code select either bank.
        let can_sum = supervisor && !self.banks[1].slots.is_empty();
        let views = self.banks.each_ref().map(|b| b.slots.as_ptr());
        let mut cx = Context {
            x: h.x.as_mut_ptr().wrapping_add(X_CENTER),
            ram_base: base,
            guest_page: pc & !4095,
            ram_bias: ptr.wrapping_sub(base),
            ram_last: len,
            pages: views[sum],
            access_views: views,
            can_sum,
            loop_bias: std::mem::MaybeUninit::uninit(),
            loop_left: std::mem::MaybeUninit::uninit(),
            lookup: self.lookup.as_ptr(),
            remaining: budget as i64,
            reason: 0,
            monitor: b.monitor().map_or(0, |m| m as *const _ as u64),
            reservation: h.reservation.map_or(u64::MAX, |x| x.0),
            reservation_size: h.reservation.map_or(0, |x| u64::from(x.1)),
            fp: h.fp.as_mut_ptr(),
            mxcsr: 0x1f80 | ([0, 3, 1, 2, 0, 0, 0, 0][(h.csrs[3] >> 5) as usize & 7] << 13),
            saved: 0,
            flags: 0,
            dirty: 0,
            bus: (b as *const B).cast(),
            update_status: update_status::<B>,
            supervisor: h.mode == 1,
            fp_active: 0,
            frm: (h.csrs[3] >> 5) as u32,
            allowed_status: u32::from(h.mode >= 1),
            round: if h.csrs[0x300] & (3 << 13) == 0 {
                u32::MAX
            } else {
                (h.csrs[3] >> 5) as u32
            },
            csrs: h.csrs.as_mut(),
        };
        // The module emits only our own fixed instruction encodings into an RX
        // mapping, with guest addresses checked before generating host RAM accesses.
        let func: unsafe extern "C" fn(*mut Context, u64) -> u64 =
            unsafe { std::mem::transmute(translations.code.addr(translations.stub.enter)) };
        let pc = unsafe { func(&mut cx, entrypoint) };
        if cx.dirty != 0 {
            h.csrs[0x300] |= 3 << 13;
        }
        // MXCSR and fflags agree on rounding, but encode exceptions
        // differently. Invalid operations still go to the exact FP path.
        if cx.flags & 0x3c != 0 {
            // MXCSR bits 2..5 are DZ, OF, UF, NX, in reverse order.
            h.csrs[3] |= u64::from((cx.flags as u8 & 0x3c).reverse_bits() >> 2);
            h.csrs[0x300] |= 3 << 13;
        }
        let done = (budget as i64 - cx.remaining) as usize;
        h.reservation = if cx.reservation_size == 0 {
            None
        } else {
            Some((cx.reservation, cx.reservation_size as u8))
        };

        Some(Outcome {
            pc,
            done,
            resume: match cx.reason {
                0 => Resume::Dispatch,
                1 => Resume::Interpret,
                2 => Resume::Interrupt,
                0x73 => Resume::Ecall,
                0x10200073 => Resume::Sret,
                _ => unreachable!(),
            },
        })
    }
}
impl Translations {
    fn new() -> Option<Self> {
        let mut code = Code::new()?;
        let stub = trampoline(&mut code);
        Some(Self {
            code,
            stub,
            compiler: Compiler::default(),
            blocks: HashMap::new(),
            pending: HashMap::new(),
            pages: HashMap::new(),
            seen: vec![0; 8192].into_boxed_slice(),
            serial: 1,
        })
    }
    fn clear(&mut self) {
        self.blocks.clear();
        self.pending.clear();
        self.code.len = self.stub.end;
        self.code.cold = SIZE;
        self.pages.clear();
        self.seen.fill(0);
        self.serial = self.serial.wrapping_add(1);
    }
    fn compile(&mut self, key: CodeKey, h: &Hart, ops: &[Ins], extended: &[Ins]) -> Option<usize> {
        let start = if key.features & 2 != 0 {
            key.pc & 4095
        } else {
            key.pc
        };
        let c = &mut self.compiler;
        c.e.region = self
            .pages
            .get(&(key.pc >> 12))
            .and_then(|p| p.regions.iter().find(|r| r.contains(start)))
            .copied()
            .unwrap_or_default();
        c.begin(
            start,
            h.data_translation(),
            h.isa.has(super::Isa::C),
            key.features & 2 != 0,
        );
        if let Some(plan) =
            LoopPlan::analyze(start, extended, c.translated, c.compressed, c.e.region)
        {
            let long = extended.len() > ops.len();
            if plan.can_elide() {
                c.loop_elided_version(plan, extended, long);
            }
            c.loop_version(plan, extended, long);
        }
        c.emit_block(ops);
        if c.done == 0 {
            self.pending.remove(&key);
            self.blocks.insert(key, BlockState::Slow);
            return None;
        }
        let hot = c.end();
        let pending = self.pending.remove(&key);
        // With no intervening block, a terminal jump to this entry can
        // disappear entirely. No published entry points into its operand.
        let end = self.code.len;
        if let Some((first, more)) = &pending
            && (first.falls_into(end) || more.iter().any(|link| link.falls_into(end)))
        {
            self.code.len -= 5;
        }
        let at = self.code.append(&c.e.v[..hot]);
        let split = self.code.append_cold(&c.e.v[hot..]);
        let cold = self.code.append_cold(&c.cold.v);
        let offset = |pos: usize| {
            if pos < hot {
                at + pos
            } else {
                split + (pos - hot)
            }
        };
        for &(pos, target) in &c.fixups {
            let (src, dest) = match target {
                Target::Exit => (offset(pos), self.stub.exit),
                Target::Dispatch(kind) => (offset(pos), self.stub.dispatch[kind as usize]),
                Target::Cold(off) => (offset(pos), cold + off),
                Target::Split(off) => (offset(pos), offset(off)),
                Target::Budget => (cold + pos, self.stub.exit),
                Target::Page(pc) => (offset(pos), self.stub.page_exits + pc as usize * 5),
                Target::ColdPage(pc) => (cold + pos, self.stub.page_exits + pc as usize * 5),
                Target::Fault(prefix) => (
                    cold + pos,
                    if c.relative {
                        self.stub.relative_fault[prefix as usize]
                    } else {
                        self.stub.interpret
                    },
                ),
            };
            self.code.patch(src, dest);
        }
        self.blocks.insert(key, BlockState::Code(at));
        if let Some((first, more)) = pending {
            for link in std::iter::once(first).chain(more) {
                if !link.falls_into(end) {
                    link.patch(&mut self.code, at);
                }
            }
        }
        for &(target, loc) in &c.links {
            let loc = Link {
                at: offset(loc.at as usize) as u32,
                ..loc
            };
            let target = CodeKey {
                pc: (key.pc & !4095) | (target & 4095),
                continuation: 0,
                ..key
            };
            match self.blocks.get(&target) {
                Some(BlockState::Code(dest)) => loc.patch(&mut self.code, *dest),
                Some(BlockState::Slow) => {}
                None => match self.pending.entry(target) {
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        entry.insert((loc, Vec::new()));
                    }
                    std::collections::hash_map::Entry::Occupied(mut entry) => {
                        entry.get_mut().1.push(loc)
                    }
                },
            }
        }
        Some(at)
    }
}
// Hot code branches to the trampoline or a block-local cold stub.
// Cold stubs restore the precise PC before leaving native code.
#[derive(Clone, Copy)]
enum Target {
    Exit,
    Dispatch(Dispatch),
    Cold(usize),
    Split(usize),
    Budget,
    Page(u16),
    ColdPage(u16),
    Fault(u8),
}
#[derive(Default)]
struct Compiler {
    e: E,
    // Keep precise fault exits and budget exhaustion paths out of the
    // instruction stream followed by successfully chained blocks.
    cold: E,
    fixups: Vec<(usize, Target)>,
    pc: u64,
    start_page: u64,
    relative: bool,
    done: i32,
    terminated: bool,
    translated: bool,
    compressed: bool,
    fma: bool,
    fp_written: bool,
    doubles: [Option<u8>; 8],
    reservation_cleared: bool,
    fp_enabled: bool,
    fp_round: Option<u8>,
    body: u16,
    links: Vec<(u64, Link)>,
    splits: Vec<(usize, u64, i32, Option<Ins>)>,
    faults: Vec<(usize, u64, i32)>,
    fast_loop: Option<LoopPlan>,
}
impl Compiler {
    // One emitter belongs to the translation cache. A block is never compiled
    // recursively, so machine bytes and fixups can reuse their high-water marks.
    fn begin(&mut self, pc: u64, translated: bool, compressed: bool, relative: bool) {
        self.e.v.clear();
        self.e.spill = None;
        self.e.enter_region();
        self.body = self.e.v.len() as u16;
        self.cold.region = self.e.region;
        self.cold.v.clear();
        self.fixups.clear();
        self.links.clear();
        self.faults.clear();
        self.splits.clear();
        self.pc = pc;
        self.start_page = pc >> 12;
        self.relative = relative;
        self.translated = translated;
        self.compressed = compressed;
        self.fma = std::is_x86_feature_detected!("fma");
        self.done = 0;
        self.terminated = false;
        self.fp_written = false;
        self.doubles.fill(None);
        self.reservation_cleared = false;
        self.fp_enabled = false;
        self.fp_round = None;
        self.fast_loop = None;
    }
    fn check(&mut self, cc: u8) {
        self.faults.push((self.e.j(Some(cc)), self.pc, self.done));
    }
    fn slow(&mut self) {
        let j = self.e.j(None);
        self.faults.push((j, self.pc, self.done));
        self.terminated = true;
    }
    fn tail(&mut self, target: u64) {
        let Some(accounted) = self.loop_tail(target) else {
            return;
        };
        if !self.direct(target) {
            self.e.guest_pc(A, target, self.relative);
            if accounted {
                self.e.leave_region();
                self.e.rr(true, 0x85, BUD, BUD);
                self.fixups.push((self.e.j(Some(14)), Target::Exit));
                self.fixups
                    .push((self.e.j(None), Target::Dispatch(Dispatch::Direct)));
            } else {
                self.dynamic(Dispatch::Direct);
            }
            return;
        }
        if !accounted {
            self.e.finish(self.done);
        }
        // An intra-region jump bypasses the canonical entry. Its unlinked
        // and out-of-budget paths must still restore the trampoline ABI.
        let local = self.e.region.contains(target);
        if !local {
            self.e.leave_region();
        }
        self.edge(target, Edge::Guarded, local);
    }
    fn direct(&self, target: u64) -> bool {
        target >> 12 == self.start_page && target & 4095 != 4094
    }
    // Before linking, an outgoing edge returns its own target PC. The
    // same stub services an expired budget after the edge is linked.
    fn edge(&mut self, target: u64, kind: Edge, local: bool) {
        let at = self.e.j(match kind {
            Edge::Taken(cc) => Some(cc),
            Edge::Fallthrough => None,
            Edge::Guarded => Some(14),
        });
        let exit = if self.relative && !local {
            Target::Page(target as u16)
        } else {
            Target::Cold(self.cold.v.len())
        };
        if matches!(kind, Edge::Guarded) {
            self.fixups.push((self.e.j(None), exit));
        }
        self.links.push((
            target,
            Link {
                at: at as u32,
                skip: if local { self.body } else { 0 },
                kind,
            },
        ));
        self.fixups.push((at, exit));
        if local {
            self.cold.leave_region();
        }
        if !self.relative {
            self.cold.imm(A, target);
            self.fixups.push((self.cold.j(None), Target::Budget));
        } else if local {
            self.fixups
                .push((self.cold.j(None), Target::ColdPage(target as u16)));
        }
    }
    fn branch(&mut self, i: Ins, target: u64, next: u64) {
        let cc = match i.f {
            0 => 4,
            1 => 5,
            4 => 12,
            5 => 13,
            6 => 2,
            7 => 3,
            _ => unreachable!(),
        };
        self.done += 1;
        self.counted_backedge();
        let local = self.e.region.contains(target) && self.e.region.contains(next);
        let direct = self.fast_loop.is_none()
            && self.direct(target)
            && self.direct(next)
            && (self.body == 0 || local);
        let e = &mut self.e;
        let a = e.get(i.a, C);
        let b = e.mapped(i.b).or_else(|| e.forwarded(i.b));
        if direct {
            e.finish(self.done);
            self.fixups
                .push((e.j(Some(14)), Target::Cold(self.cold.v.len())));
        }
        let compare = e.v.len();
        if i.b == 0 {
            e.rr(true, 0x85, a, a);
        } else if let Some(b) = b {
            e.rr(true, 0x39, a, b);
        } else {
            e.mem(true, &[0x3b], a, G, x_offset(i.b));
        }
        if direct {
            // Debit both successors once. Re-evaluate only the comparison
            // on expiry, so even the last branch retires at its true PC.
            self.cold.v.extend_from_slice(&e.v[compare..]);
            if self.relative && !local {
                self.fixups
                    .push((self.cold.j(Some(cc)), Target::ColdPage(target as u16)));
                self.fixups
                    .push((self.cold.j(None), Target::ColdPage(next as u16)));
                self.edge(target, Edge::Taken(cc), false);
            } else {
                self.cold.v.extend([0x70 | (cc ^ 1), 0]);
                let at = self.cold.v.len();
                self.edge(target, Edge::Taken(cc), local);
                self.cold.v[at - 1] = i8::try_from(self.cold.v.len() - at).unwrap() as u8;
            }
            self.edge(next, Edge::Fallthrough, local);
        } else {
            let other = self.e.j(Some(cc ^ 1));
            self.tail(target);
            self.e.here(other);
            self.tail(next);
        }
        self.terminated = true;
    }
    fn dynamic(&mut self, kind: Dispatch) {
        self.e.leave_region();
        self.e.finish(self.done);
        self.fixups.push((self.e.j(Some(14)), Target::Exit));
        self.fixups.push((self.e.j(None), Target::Dispatch(kind)));
    }
    fn end(&mut self) -> usize {
        if !self.terminated {
            self.tail(self.pc)
        }
        // A span can cross a page even though each individual instruction
        // is valid. Check its first access natively and link to the suffix.
        // No register spill, interpreter round trip or repeated side effect.
        let hot = self.e.v.len();
        while let Some((at, pc, done, i)) = self.splits.pop() {
            self.fixups.push((at, Target::Split(self.e.v.len())));
            self.e.spill = None;
            self.pc = pc;
            self.done = done;
            if let Some(i) = i {
                self.reservation_cleared = false;
                self.memory(i);
                self.done += 1;
                self.pc = pc.wrapping_add(i.len as u64);
            }
            self.tail(self.pc);
        }
        let mut previous = None;
        for &(at, pc, done) in &self.faults {
            let stub = match previous {
                Some((old_pc, old_done, stub)) if pc == old_pc && done == old_done => stub,
                _ => {
                    let stub = self.cold.v.len();
                    self.cold.leave_region();
                    if !self.relative {
                        self.cold.finish(done);
                    }
                    self.cold.imm(A, pc);
                    self.fixups
                        .push((self.cold.j(None), Target::Fault(done as u8)));
                    previous = Some((pc, done, stub));
                    stub
                }
            };
            self.fixups.push((at, Target::Cold(stub)));
        }
        hot
    }
    // The second instruction overwrites the intermediate without a
    // possible exception or slice boundary between the two instructions.
    fn fuse(&mut self, a: Ins, b: Ins) -> bool {
        if a.rd == 0 || a.rd != b.rd {
            return false;
        }
        let r = self.e.mapped(b.rd).unwrap_or(A);
        let e = &mut self.e;
        match (a.op, b.op) {
            // The scaled index and base are both read before LEA writes
            // the destination, including when it aliases the index.
            (0x13, 0x33 | 0x3b)
                if a.f == 1
                    && a.imm <= 3
                    && b.word >> 25 == 0
                    && b.f == 0
                    && (a.rd == b.a) != (a.rd == b.b) =>
            {
                let index = e.get(a.a, A);
                let base = e.get(if a.rd == b.a { b.b } else { b.a }, C);
                let word = b.op == 0x3b;
                e.rex(!word, r, index, base);
                e.b(0x8d);
                e.sib(r, base, index, a.imm as u8, 0);
                if word {
                    e.rr(true, 0x63, r, r);
                }
            }
            _ if a.rd != b.a => return false,
            (0x13, 0x13) if a.f == 1 && a.imm == 32 && b.f == 5 && (1..32).contains(&b.imm) => {
                let src = e.get(a.a, A);
                e.rr(false, 0x89, r, src);
                e.shift(true, r, 4, 32 - b.imm as u8);
            }
            (0x37, 0x13 | 0x1b) if b.f == 0 => {
                let v = a.imm.wrapping_add(b.imm);
                e.imm(r, if b.op == 0x1b { v as i32 as u64 } else { v });
            }
            (0x17, 0x13) if b.f == 0 => {
                e.guest_pc(
                    r,
                    self.pc.wrapping_add(a.imm).wrapping_add(b.imm),
                    self.relative,
                );
            }
            (0x17, 0x67) if b.f == 0 && self.compressed => {
                let target = self.pc.wrapping_add(a.imm).wrapping_add(b.imm) & !1;
                let next = self.pc.wrapping_add((a.len + b.len) as u64);
                e.guest_pc(r, next, self.relative);
                e.put(b.rd, r);
                self.done += 2;
                self.tail(target);
                self.terminated = true;
                return true;
            }
            (0x13, 0x13)
                if a.f == 1
                    && b.f == 5
                    && a.word >> 26 == 0
                    && matches!(b.word >> 26, 0 | 16)
                    && a.imm == b.imm & 63
                    && matches!(a.imm, 32 | 48 | 56) =>
            {
                let src = e.get(a.a, A);
                let signed = b.word >> 26 == 16;
                if a.imm == 32 {
                    if signed {
                        e.rr(true, 0x63, src, r);
                    } else {
                        e.rr(false, 0x89, r, src);
                    }
                } else {
                    if !signed && a.imm == 56 && (4..8).contains(&src) && r < 8 {
                        e.b(0x40);
                    }
                    e.rr2(
                        signed,
                        0xb6 | (u8::from(signed) << 3) | u8::from(a.imm == 48),
                        r,
                        src,
                    );
                }
            }
            _ => return false,
        }
        e.put(b.rd, r);
        self.pc = self.pc.wrapping_add((a.len + b.len) as u64);
        self.done += 2;
        true
    }
    fn mul_div(&mut self, i: Ins) -> bool {
        let word = i.op == 0x3b;
        let f = i.f;
        if word && f < 4 {
            return false;
        }
        if i.rd == 0 {
            return true;
        }
        let e = &mut self.e;
        let a = e.get(i.a, A);
        e.mov(A, a);
        let b = e.get(i.b, C);
        e.mov(C, b);
        if f < 4 {
            let mul = |e: &mut E, signed| {
                e.rex(true, 0, 0, C);
                e.b(0xf7);
                e.b(0xc0 | ((if signed { 5 } else { 4 }) << 3) | C)
            };
            match f {
                1 => mul(e, true),
                3 => mul(e, false),
                2 => {
                    e.rr(true, 0x85, A, A);
                    let positive = e.j(Some(9));
                    mul(e, false);
                    e.rr(true, 0x29, D, C);
                    let done = e.j(None);
                    e.here(positive);
                    mul(e, false);
                    e.here(done)
                }
                _ => return false,
            }
            e.put(i.rd, D);
            return true;
        }
        let signed = f & 1 == 0;
        let rem = f >= 6;
        let result = if rem { D } else { A };
        e.rr(!word, 0x85, C, C);
        let zero = e.j(Some(4));
        let mut minus_one = None;
        if signed {
            e.alu_i(!word, C, 7, -1);
            let regular = e.j(Some(5));
            if rem {
                e.rr(false, 0x31, D, D)
            } else {
                e.rex(!word, 0, 0, A);
                e.v.extend([0xf7, 0xd8]);
            }
            minus_one = Some(e.j(None));
            e.here(regular);
            if !word {
                e.b(0x48)
            }
            e.b(0x99); // cqo/cdq, avoids host division overflow
        } else {
            e.rr(false, 0x31, D, D)
        }
        e.rex(!word, 0, 0, C);
        e.b(0xf7);
        e.b((if signed { 0xf8 } else { 0xf0 }) | C);
        let done = e.j(None);
        e.here(zero);
        if rem {
            e.mov(D, A)
        } else {
            e.imm(A, u64::MAX)
        }
        e.here(done);
        if let Some(j) = minus_one {
            e.here(j)
        }
        if word {
            e.rex(true, result, 0, result);
            e.b(0x63);
            e.b(0xc0 | ((result & 7) << 3) | (result & 7));
        }
        e.put(i.rd, result);
        true
    }
    fn effective_address(&mut self, base: u8, off: i32) {
        let r = self.e.get(base, A);
        if off == 0 {
            self.e.mov(A, r);
        } else {
            self.e.mem(true, &[0x8d], A, r, off);
        }
    }
    // Produces checked host pointer in rax. Neither the bias nor RAM is
    // consumed before alignment, physical range and permission checks pass.
    fn address(&mut self, base: u8, off: i64, n: u8, write: bool) {
        self.effective_address(base, off as i32);
        if !self.translated && n != 1 {
            self.e.v.extend([0xa8, n - 1]); // test al,alignment mask
            self.check(5)
        }
        if !self.translated {
            self.e.mov(D, A);
            self.e.mem(true, &[0x2b], D, CT, BASE);
            self.e.mem(true, &[0x3b], D, CT, LAST);
            self.check(3);
            // offset + RAM host pointer (= bias + base)
            self.e.mem(true, &[0x03], A, CT, BIAS);
        } else {
            self.translated_address(n, write);
        }
    }
    fn translated_address(&mut self, n: u8, write: bool) {
        let bias = self.translated_bias(A, n, write);
        self.e.indexed(true, &[0x03], A, TLB_BASE, D, bias);
    }
    // Check the full tag and alignment before consuming either RAM bias.
    fn translated_bias(&mut self, va: u8, n: u8, write: bool) -> i32 {
        // Scale the VPN to a byte offset while dropping the page offset.
        const SHIFT: u8 = size_of::<Slot>().trailing_zeros() as u8;
        let offset = if write { size_of::<Page>() as i32 } else { 0 };
        // The mask also removes the rotated low bits, so RORX can do
        // the shift into a different register without a preceding copy.
        if std::is_x86_feature_detected!("bmi2") {
            self.e.v.extend([
                0xc4,
                0xe3 ^ ((va & 8) << 2),
                0x7b,
                0xf0,
                0xc0 | D << 3 | (va & 7),
                12 - SHIFT,
            ]);
        } else {
            self.e.rr(false, 0x89, D, va);
            self.e.shift(false, D, 5, 12 - SHIFT);
        }
        self.e.alu_i(false, D, 4, ((TLB - 1) << SHIFT) as i32);
        self.e.mov(C, va);
        // Only page-offset bits change. Preserve the full virtual tag
        // and the low alignment bits with a 16-bit mask.
        self.e.v.extend([0x66, 0x81, 0xe1, n - 1, 0xf0]);
        self.e.indexed(true, &[0x3b], C, TLB_BASE, D, offset);
        self.check(5);
        offset + std::mem::offset_of!(Page, bias) as i32
    }
    fn ordinary_memory(i: Ins) -> bool {
        matches!((i.op, i.f), (3, 0..=6) | (0x23, 0..=3))
    }
    fn memory(&mut self, i: Ins) -> bool {
        let write = i.op == 0x23;
        let f = i.f;
        if !Self::ordinary_memory(i) {
            return false;
        }
        let n = 1 << (f & 3);
        if self.loop_memory(i) {
            return true;
        }
        if self.translated {
            let mut va = self.e.get(i.a, A);
            if i.imm != 0 {
                self.e.mem(true, &[0x8d], A, va, i.imm as i32);
                va = A;
            }
            let bias = self.translated_bias(va, n, write);
            // The bias load is independent of the tag comparison. Let the
            // host address generator add it to the VA in the load/store.
            self.e.indexed(true, &[0x8b], D, TLB_BASE, D, bias);
            self.e.memory_value(i, D, Some(va), 0);
        } else {
            self.address(i.a, i.imm as i64, n, write);
            self.e.memory_value(i, A, None, 0);
        }
        if write {
            self.cancel_reservation();
        }
        true
    }
    // Within a straight-line block only LR can create a new reservation.
    fn cancel_reservation(&mut self) {
        if !self.reservation_cleared {
            self.e.mem(true, &[0xc7], 0, CT, RSZ);
            self.e.d(0);
            self.reservation_cleared = true;
        }
    }
    fn atomic(&mut self, i: Ins) -> bool {
        let op = i.word >> 27;
        let lr = op == 2;
        let sc = op == 3;
        if !matches!(i.f, 2 | 3)
            || !matches!(op, 0 | 1 | 2 | 3 | 4 | 8 | 12 | 16 | 20 | 24 | 28)
            || lr && i.b != 0
        {
            return false;
        }
        let n = 1 << i.f;
        self.address(i.a, 0, n, !lr);
        let e = &mut self.e;
        const MON: i32 = std::mem::offset_of!(Context, monitor) as i32;
        const TAG: i32 = std::mem::offset_of!(super::super::reservation::Monitor, tag) as i32;
        // Guest address checks precede the guard: no translated side exit is
        // possible between acquire and release. A=host address throughout.
        let maybe = |e: &mut E| {
            e.load(D, CT, MON);
            e.rr(true, 0x85, D, D);
            e.j(Some(4))
        };
        let locate_gate = |e: &mut E| {
            e.mov(C, A);
            e.shift(true, C, 5, 6);
            e.alu_i(
                false,
                C,
                4,
                ((super::super::reservation::STRIPES - 1) << 6) as i32,
            );
            e.rr(true, 0x01, D, C);
        };
        // With no live LR a plain SC must fail, independently of DMA.
        // Check the address first, but don't acquire the shared RAM gate
        // or touch the bus monitor when there is no reservation to test.
        let empty = if sc && i.word & (3 << 25) == 0 {
            e.mem(true, &[0x83], 7, CT, RSZ);
            e.b(0);
            Some(e.j(Some(4)))
        } else {
            None
        };
        let skip = maybe(e);
        locate_gate(e);
        let again = e.v.len();
        e.imm(C, 1);
        e.mem(false, &[0x87], C, D, 0);
        e.rr(false, 0x85, C, C);
        let acquired = e.j(Some(4));
        e.v.extend([0xf3, 0x90]);
        let retry = e.j(None);
        e.patch(retry, again);
        e.here(acquired);
        e.here(skip);
        let release = |e: &mut E| {
            let no = maybe(e);
            locate_gate(e);
            e.rr(false, 0x31, C, C);
            e.mem(false, &[0x89], C, D, 0);
            e.here(no);
        };
        self.reservation_cleared = !lr;
        if lr {
            e.mov(D, A);
            e.mem(true, &[0x2b], D, CT, BIAS);
            e.save(CT, RES, D);
            e.imm(D, n as u64);
            e.save(CT, RSZ, D);
            let no = maybe(e);
            e.load(C, CT, RES);
            if n == 8 {
                e.alu_i(true, C, 1, 1)
            }
            e.save(D, TAG, C);
            e.here(no);
            e.mem(true, &[if n == 4 { 0x63 } else { 0x8b }], C, A, 0);
            e.put(i.rd, C);
            release(e);
            return true;
        }
        if sc {
            e.mov(D, A);
            e.mem(true, &[0x2b], D, CT, BIAS);
            e.mem(true, &[0x3b], D, CT, RES);
            let failed1 = e.j(Some(5));
            e.load(D, CT, RSZ);
            e.alu_i(true, D, 7, n as i32);
            let failed2 = e.j(Some(5));
            let no = maybe(e);
            e.load(C, CT, RES);
            if n == 8 {
                e.alu_i(true, C, 1, 1)
            }
            e.mem(true, &[0x3b], C, D, TAG);
            let failed3 = e.j(Some(5));
            e.here(no);
            let v = e.get(i.b, C);
            e.mem(n == 8, &[0x89], v, A, 0);
            e.rr(false, 0x31, D, D);
            let done = e.j(None);
            e.here(failed1);
            e.here(failed2);
            e.here(failed3);
            e.imm(D, 1);
            e.here(done);
            e.rr(false, 0x31, C, C);
            e.save(CT, RSZ, C);
            e.put(i.rd, D);
            let no = maybe(e);
            e.imm(C, u64::MAX);
            e.save(D, TAG, C);
            e.here(no);
            release(e);
            if let Some(at) = empty {
                if i.rd == 0 {
                    e.here(at);
                } else {
                    let end = e.j(None);
                    e.here(at);
                    let r = e.mapped(i.rd).unwrap_or(A);
                    e.imm(r, 1);
                    e.put(i.rd, r);
                    e.here(end);
                }
            }
            return true;
        }
        e.mem(true, &[if n == 4 { 0x63 } else { 0x8b }], C, A, 0);
        let value = e.get(i.b, D);
        e.mov(D, value);
        match op {
            0 => e.rr(n == 8, 0x01, D, C),
            1 => {}
            4 => e.rr(n == 8, 0x31, D, C),
            8 => e.rr(n == 8, 0x09, D, C),
            12 => e.rr(n == 8, 0x21, D, C),
            16 | 20 | 24 | 28 => {
                e.rr(n == 8, 0x39, C, D);
                e.rr2(
                    n == 8,
                    0x40 | match op {
                        16 => 12,
                        20 => 15,
                        24 => 2,
                        _ => 7,
                    },
                    D,
                    C,
                )
            }
            _ => unreachable!(),
        }
        e.mem(n == 8, &[0x89], D, A, 0);
        e.put(i.rd, C);
        e.rr(false, 0x31, D, D);
        e.save(CT, RSZ, D);
        release(e);
        true
    }
    // No instruction in this block can disable FS or change frm. A successful
    // guard therefore covers all later operations in this straight-line block.
    fn enable_fp(&mut self) {
        if !self.fp_enabled {
            self.e.mem(false, &[0x83], 7, CT, ROUND);
            self.e.b(255); // cmp dword [round], -1 (FS=Off)
            self.check(4);
            self.fp_enabled = true;
        }
    }
    // XMM0..2 are arithmetic temporaries. XMM0..7 may also carry
    // integer memory spans. Ordinary blocks write through to the hart.
    // Guarded loops have no spans and spill on each precise exit instead.
    fn live_double(&self, g: u8) -> Option<u8> {
        if let Some(p) = &self.fast_loop {
            return Some(p.xmm(g));
        }
        let slot = g & 7;
        (self.doubles[slot as usize] == Some(g)).then_some(8 + slot)
    }
    fn bind_double(&mut self, g: u8) -> u8 {
        if let Some(p) = &self.fast_loop {
            return p.xmm(g);
        }
        let slot = g as usize & 7;
        self.doubles[slot] = Some(g);
        8 + slot as u8
    }
    fn fp_memory(&mut self, i: Ins) {
        self.enable_fp();
        let store = i.op == 0x27;
        let double = i.f == 3;
        let address = if let Some(bias) = self.loop_bias() {
            Some((bias, self.e.get(i.a, A)))
        } else {
            self.address(i.a, i.imm as i64, 1 << i.f, store);
            None
        };
        let access = |e: &mut E, w, op: &[u8], r| {
            if let Some((base, index)) = address {
                e.indexed(w, op, r, base, index, i.imm as i32);
            } else {
                e.mem(w, op, r, A, 0);
            }
        };
        if store {
            if double && let Some(r) = self.live_double(i.b) {
                self.e.b(0xf2);
                access(&mut self.e, false, &[0x0f, 0x11], r);
            } else {
                self.e.load(D, CT, FP);
                self.e.load(C, D, i.b as i32 * 8);
                access(&mut self.e, double, &[0x89], C);
            }
            self.cancel_reservation();
        } else if double {
            let r = self.bind_double(i.rd);
            self.e.b(0xf2);
            access(&mut self.e, false, &[0x0f, 0x10], r);
            if self.fast_loop.is_none() {
                self.e.load(D, CT, FP);
                self.e.b(0xf2);
                self.e.mem(false, &[0x0f, 0x11], r, D, i.rd as i32 * 8);
            }
            self.dirty_fp();
        } else {
            self.e.load(D, CT, FP);
            access(&mut self.e, false, &[0x8b], C);
            self.put_fp(i.rd, false);
        }
    }
    fn put_fp(&mut self, rd: u8, double: bool) {
        self.doubles[rd as usize & 7] = None;
        if !double {
            // NaN-box the low word, including raw loads and FMV.W.X.
            self.e.imm(A, 0xffff_ffff_0000_0000);
            self.e.rr(true, 0x09, C, A);
        }
        self.e.save(D, rd as i32 * 8, C);
        self.dirty_fp();
    }
    fn check_round(&mut self, rm: u8) {
        if self.fp_round != Some(rm) {
            self.e.mem(false, &[0x83], 7, CT, ROUND);
            self.e.b(if rm == 7 { 3 } else { rm });
            self.check(if rm == 7 { 7 } else { 5 });
            // Integer-only chains leave the host FP environment untouched,
            // even when the guest has enabled FS.
            if self.fp_round.is_none() {
                let e = &mut self.e;
                e.mem(false, &[0x83], 7, CT, FP_ACTIVE);
                e.b(0);
                let active = e.j(Some(5));
                e.mem(false, &[0x0f, 0xae], 3, CT, SAVED);
                e.mem(false, &[0x0f, 0xae], 2, CT, MXCSR);
                e.mem(false, &[0xff], 0, CT, FP_ACTIVE);
                e.here(active);
            }
            self.fp_round = Some(rm);
            self.fp_enabled = true;
        }
    }
    // Double operands are unboxed. Arithmetic runs with all exceptions
    // masked and gradual underflow enabled. Singles additionally need
    // NaN-box validation before an instruction may consume them.
    fn fp_operand(&mut self, g: u8, xmm: u8, double: bool) {
        if double && let Some(r) = self.live_double(g) {
            self.e.b(0x66);
            self.e.rr2(false, 0x28, xmm, r);
            return;
        }
        if !double {
            self.e.mem(false, &[0x83], 7, D, g as i32 * 8 + 4);
            self.e.b(255);
            self.check(5);
        }
        self.e.b(if double { 0xf2 } else { 0xf3 });
        self.e.mem(false, &[0x0f, 0x10], xmm, D, g as i32 * 8);
    }
    fn dirty_fp(&mut self) {
        if !self.fp_written {
            self.e.rex(false, 0, 0, CT);
            self.e.b(0xc6);
            self.e.b(0x80 | (CT & 7));
            self.e.d(DIRTY);
            self.e.b(1);
            self.fp_written = true
        }
    }
    fn floating(&mut self, i: Ins) -> bool {
        let w = i.word;
        let double = (w >> 25) & 3 == 1;
        if (w >> 25) & 3 > 1 {
            return false;
        }
        let fma = i.op != 0x53;
        let fun = w >> 27;
        if !fma {
            match fun {
                28 if i.b == 0 && i.f == 0 => {
                    self.enable_fp();
                    self.e.load(D, CT, FP);
                    self.e.mem(
                        true,
                        &[if double { 0x8b } else { 0x63 }],
                        C,
                        D,
                        i.a as i32 * 8,
                    );
                    self.e.put(i.rd, C);
                    return true;
                }
                30 if i.b == 0 && i.f == 0 => {
                    self.enable_fp();
                    self.e.load(D, CT, FP);
                    let r = self.e.get(i.a, C);
                    self.e.mov(C, r);
                    self.put_fp(i.rd, double);
                    return true;
                }
                4 if double && i.a == i.b && i.f <= 2 => {
                    self.enable_fp();
                    self.e.load(D, CT, FP);
                    self.e.load(C, D, i.a as i32 * 8);
                    if i.f != 0 {
                        // FNEG.D / FABS.D toggle / clear just the sign bit.
                        self.e
                            .v
                            .extend([0x48, 0x0f, 0xba, if i.f == 1 { 0xf9 } else { 0xf1 }, 63]);
                    }
                    self.put_fp(i.rd, true);
                    return true;
                }
                20 if double && i.f <= 2 => {
                    // Only execute UCOMISD under the masked guest MXCSR.
                    self.check_round(7);
                    let e = &mut self.e;
                    e.load(D, CT, FP);
                    e.b(0xf2);
                    e.mem(false, &[0x0f, 0x10], 0, D, i.b as i32 * 8);
                    e.b(0x66);
                    e.mem(false, &[0x0f, 0x2e], 0, D, i.a as i32 * 8);
                    self.check(10); // unordered: let the guest handle NV
                    self.e.set(C, [3, 7, 4][i.f as usize]);
                    self.e.put(i.rd, C);
                    return true;
                }
                _ => {}
            }
        }
        if (i.f != 7 && i.f > 3) || fma && !self.fma || !fma && !matches!(fun, 0..=3) {
            return false;
        }
        self.check_round(i.f);
        if self.fast_loop.is_none() {
            self.e.load(D, CT, FP);
        }
        self.fp_operand(i.a, 0, double);
        let mut input = |g, tmp| {
            if double && let Some(r) = self.live_double(g) {
                r
            } else {
                self.fp_operand(g, tmp, double);
                tmp
            }
        };
        let b = input(i.b, 1);
        if fma {
            let addend = input((w >> 27) as u8, 2);
            let code = match i.op {
                0x43 => 0xa9,
                0x47 => 0xab,
                0x4b => 0xad,
                0x4f => 0xaf,
                _ => unreachable!(),
            };
            self.e.v.extend([
                0xc4,
                0xe2 ^ ((addend & 8) << 2),
                ((double as u8) << 7) | ((!b & 15) << 3) | 1,
                code,
                0xc0 | (addend & 7),
            ]);
        } else {
            self.e.b(if double { 0xf2 } else { 0xf3 });
            self.e.rr2(
                false,
                match fun {
                    0 => 0x58,
                    1 => 0x5c,
                    2 => 0x59,
                    _ => 0x5e,
                },
                0,
                b,
            );
        }
        // Unordered results need RISC-V canonical NaNs and the guest
        // invalid-operation rules (including infinity * zero + qNaN).
        // A NaN-producing operation raises none of DZ, OF, UF or NX.
        if double {
            self.e.b(0x66);
        }
        self.e.v.extend([0x0f, 0x2e, 0xc0]);
        self.check(10);
        if double {
            let value = self.bind_double(i.rd);
            self.e.b(0x66);
            self.e.rr2(false, 0x28, value, 0);
            if self.fast_loop.is_none() {
                self.e.b(0xf2);
                self.e.mem(false, &[0x0f, 0x11], 0, D, i.rd as i32 * 8);
            }
            self.dirty_fp();
        } else {
            self.e.v.extend([0x66, 0x0f, 0x7e, 0xc0 | C]);
            self.put_fp(i.rd, false);
        }
        true
    }
    fn status(&mut self, i: Ins) -> bool {
        if !matches!(i.f, 1 | 2 | 3 | 5 | 6 | 7) {
            return false;
        }
        let writes = i.f & 3 == 1 || i.a != 0;
        if writes {
            if i.f >= 4 {
                self.e.imm(A, i.a as u64);
            } else {
                let v = self.e.get(i.a, A);
                self.e.mov(A, v);
            }
            self.e.update_status(i.f & 3);
            self.e.alu_i(true, A, 7, -1);
            self.check(4);
            let e = &mut self.e;
            e.load(TLB_BASE, CT, PAGES);
            if i.rd != 0 {
                e.mov(C, A);
                e.alu_i(true, C, 4, -2);
                e.put(i.rd, C);
            }
            e.v.extend([0xa8, 1]); // test al, 1
            let quiet = e.j(Some(4));
            e.finish(self.done + 1);
            e.imm(A, 2);
            e.save(CT, WHY, A);
            e.guest_pc(A, self.pc.wrapping_add(i.len as u64), self.relative);
            e.leave_region();
            self.fixups.push((e.j(None), Target::Exit));
            e.here(quiet);
        } else {
            self.e.mem(false, &[0x83], 7, CT, ALLOWED_STATUS);
            self.e.b(0);
            self.check(4);
            if i.rd != 0 {
                self.e.mem(false, &[0x83], 7, CT, DIRTY);
                self.e.b(0);
                self.check(5);
                let e = &mut self.e;
                e.load(D, CT, CSRS);
                e.load(C, D, 0x300 * 8);
                e.mov(A, C);
                e.alu_i(true, A, 4, 3 << 13);
                e.alu_i(true, A, 7, 3 << 13);
                e.set(A, 4);
                e.shift(true, A, 4, 63);
                e.imm(D, super::system::SUPMASK | (3 << 32));
                e.rr(true, 0x21, C, D);
                e.rr(true, 0x09, C, A);
                e.put(i.rd, C);
            }
        }
        true
    }

    fn emit(&mut self, i: Ins) -> bool {
        if self.terminated {
            return false;
        }
        let next = self.pc.wrapping_add(i.len as u64);
        let target = self.pc.wrapping_add(i.imm);
        let e = &mut self.e;
        match i.op {
            // These instructions occupy an isolated block. Pass the
            // validated opcode to the hart, which handles privilege and
            // accounting. Do not decrement the native budget for it.
            0x73 if matches!(i.word, 0x73 | 0x10200073) => {
                e.imm(D, i.word as u64);
                e.save(CT, WHY, D);
                e.guest_pc(A, self.pc, self.relative);
                e.leave_region();
                self.fixups.push((e.j(None), Target::Exit));
                self.terminated = true;
            }
            // x86 already orders loads and ordered stores. A guest write-to-read
            // fence must also drain the host store buffer; FENCE.I stays separate.
            0x0f if i.f == 0 => {
                if i.word & (5 << 24) != 0 && i.word & (10 << 20) != 0 {
                    self.e.v.extend([0x0f, 0xae, 0xf0]);
                }
            }
            0x73 if (0x140..=0x143).contains(&(i.word >> 20))
                && matches!(i.f, 1 | 2 | 3 | 5 | 6 | 7) =>
            {
                self.e.mem(false, &[0x83], 7, CT, ALLOWED_STATUS);
                self.e.b(0);
                self.check(4);
                let e = &mut self.e;
                let csr = (i.word >> 20) as i32;
                let off = csr * 8;
                e.load(D, CT, CSRS);
                if i.rd != 0 {
                    e.load(C, D, off);
                }
                if i.f & 3 == 1 || i.a != 0 {
                    if i.f >= 4 {
                        e.imm(A, i.a as u64);
                    } else {
                        let v = e.get(i.a, A);
                        e.mov(A, v);
                    }
                    match i.f & 3 {
                        1 => {
                            if csr == 0x141 {
                                e.alu_i(true, A, 4, -2);
                            }
                            e.save(D, off, A);
                        }
                        2 => {
                            if csr == 0x141 {
                                e.alu_i(true, A, 4, -2);
                            }
                            e.mem(true, &[0x09], A, D, off);
                        }
                        _ => {
                            e.v.extend([0x48, 0xf7, 0xd0]);
                            e.mem(true, &[0x21], A, D, off);
                        }
                    }
                }
                if i.rd != 0 {
                    e.put(i.rd, C);
                }
            }
            0x73 if i.word >> 20 == 0x100 => {
                if !self.status(i) {
                    self.slow();
                    return false;
                }
                if self.terminated {
                    return false;
                }
            }
            0x37 | 0x17 => {
                let r = e.mapped(i.rd).unwrap_or(A);
                if i.rd != 0 {
                    if i.op == 0x37 {
                        e.imm(r, i.imm);
                    } else {
                        e.guest_pc(r, target, self.relative);
                    }
                    e.put(i.rd, r)
                }
            }
            0x33 | 0x3b if i.word >> 25 == 1 && i.f != 0 => {
                if !self.mul_div(i) {
                    self.slow();
                    return false;
                }
            }
            0x13 | 0x1b | 0x33 | 0x3b => {
                if !self.arith(i) {
                    self.slow();
                    return false;
                }
            }
            7 | 0x27 if matches!(i.f, 2 | 3) => self.fp_memory(i),
            0x43 | 0x47 | 0x4b | 0x4f | 0x53 => {
                if !self.floating(i) {
                    self.slow();
                    return false;
                }
            }
            0x2f => {
                if !self.atomic(i) {
                    self.slow();
                    return false;
                }
            }
            3 | 0x23 => {
                if !self.memory(i) {
                    self.slow();
                    return false;
                }
            }
            0x63 if matches!(i.f, 0 | 1 | 4 | 5 | 6 | 7) => {
                if !self.compressed && target & 3 != 0 {
                    self.slow();
                    return false;
                }
                self.branch(i, target, next);
                return false;
            }
            0x6f => {
                if !self.compressed && target & 3 != 0 {
                    self.slow();
                    return false;
                }
                if i.rd != 0 {
                    e.guest_pc(A, next, self.relative);
                    e.put(i.rd, A)
                }
                self.done += 1;
                self.tail(target);
                self.terminated = true;
                return false;
            }
            0x67 if i.f == 0 && self.compressed => {
                let a = e.get(i.a, A);
                e.mov(A, a);
                e.alu_i(true, A, 0, i.imm as i32);
                e.alu_i(true, A, 4, -2);
                if i.rd != 0 {
                    e.guest_pc(C, next, self.relative);
                    e.put(i.rd, C)
                }
                self.done += 1;
                self.dynamic(if i.rd == 0 && matches!(i.a, 1 | 5) {
                    Dispatch::Return
                } else {
                    Dispatch::Indirect
                });
                self.terminated = true;
                return false;
            }
            _ => {
                self.slow();
                return false;
            }
        }
        self.pc = next;
        self.done += 1;
        true
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Key {
    satp: u64,
    status: u64,
    mode: u8,
}
impl Key {
    fn of(h: &Hart) -> Self {
        let s = h.csrs[0x300];
        let mprv = h.mode == 3 && s & (1 << 17) != 0;
        let data = if mprv { ((s >> 11) & 3) as u8 } else { h.mode };
        let satp = if h.mode != 3 || data != 3 {
            h.csrs[0x180]
        } else {
            0
        };
        Self {
            satp,
            status: ((data as u64) << 11)
                | if data != 3 && satp >> 60 != 0 {
                    // Supervisor fetch is unchanged by SUM. Its two data permission
                    // domains stay strictly separate inside this context.
                    s & (if h.mode == 1 { 1 << 19 } else { 3 << 18 })
                } else {
                    0
                },
            mode: h.mode,
        }
    }
}

struct CachedContext {
    key: Key,
    use_count: u64,
    engine: Native,
}
pub(super) struct Pool {
    contexts: Vec<CachedContext>,
    active: usize,
    active_epoch: u64,
    clock: u64,
    translations: Option<Translations>,
}
impl Pool {
    pub fn new() -> Self {
        Self {
            contexts: Vec::new(),
            active: 0,
            active_epoch: u64::MAX,
            clock: 0,
            translations: Translations::new(),
        }
    }
    pub fn run(
        &mut self,
        h: &mut Hart,
        b: &mut impl Bus,
        decoded: &mut [super::cpu::Block],
        budget: usize,
    ) -> Option<Outcome> {
        let translations = self.translations.as_mut()?;
        if self.active_epoch == h.epoch {
            return self.contexts[self.active]
                .engine
                .run(translations, h, b, decoded, budget);
        }
        let key = Key::of(h);
        self.clock = self.clock.wrapping_add(1);
        let i = if let Some(i) = self.contexts.iter().position(|x| x.key == key) {
            i
        } else if self.contexts.len() < 4 {
            let engine = Native::new(h.data_translation());
            self.contexts.push(CachedContext {
                key,
                use_count: self.clock,
                engine,
            });
            self.contexts.len() - 1
        } else {
            let i = self
                .contexts
                .iter()
                .enumerate()
                .min_by_key(|(_, x)| x.use_count)
                .unwrap()
                .0;
            let x = &mut self.contexts[i];
            x.key = key;
            x.engine.reset_lookup();
            x.engine.reset_data(h.mapping_fence);
            if h.data_translation() {
                x.engine.banks[0].ensure();
            }
            i
        };
        let x = &mut self.contexts[i];
        x.use_count = self.clock;
        self.active = i;
        self.active_epoch = h.epoch;
        x.engine.run(translations, h, b, decoded, budget)
    }
    pub fn fence_address(&mut self, va: u64) {
        for x in &mut self.contexts {
            x.engine.fence_address(va);
        }
    }
    pub fn remember(&mut self, h: &Hart, kind: usize, va: u64, ptr: u64) {
        let sum =
            usize::from(h.mode == 1 && h.csrs[0x300] & (1 << 18) != 0 && h.data_translation());
        if self.active_epoch == h.epoch {
            self.contexts[self.active]
                .engine
                .remember(h.mapping_fence, kind, va, ptr, sum);
            return;
        }
        let key = Key::of(h);
        if let Some(x) = self.contexts.iter_mut().find(|x| x.key == key) {
            x.engine.remember(h.mapping_fence, kind, va, ptr, sum)
        }
    }
}
