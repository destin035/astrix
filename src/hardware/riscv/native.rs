#![cfg(target_arch = "x86_64")]
use super::{Bus, cpu::Hart, decode::Ins};
mod loops;
use loops::LoopPlan;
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
fn pages(translated: bool) -> Box<[Page]> {
    let len = if translated { TLB } else { 0 };
    // Page consists exclusively of integer fields. All-zero is the invalid
    // sentinel; the allocator may leave untouched pages physically unbacked.
    let mut slots = unsafe { Box::<[Page]>::new_zeroed_slice(len).assume_init() };
    if let Some(z) = slots.first_mut() {
        z.tag = u64::MAX;
    }
    slots
}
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
    read: *const Page,
    write: *const Page,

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
    status_ptr: *mut u64,
    irq_mask: [u64; 2],
    soft_irq: u64,
    bus: *const std::ffi::c_void,
    irq: unsafe extern "C" fn(*const Context) -> u64,
    access_views: [[*const Page; 2]; 2],
    supervisor_user_access: u32,
    loop_bias: [u64; 2],
    loop_left: u64,
    loop_initial: u64,
}
unsafe extern "C" fn irq_line<B: Bus>(ctx: *const Context) -> u64 {
    let ctx = unsafe { &*ctx };
    let bus = unsafe { &*ctx.bus.cast::<B>() };
    // SIE is the only interrupt-enable bit writable without leaving this translation. All other
    // CSR and privilege state was snapshotted at entry; the device wires remain live.
    let mask = ctx.irq_mask[(unsafe { *ctx.status_ptr } as usize >> 1) & 1];
    u64::from(mask != 0 && mask & (ctx.soft_irq | bus.interrupt_lines()) != 0)
}
const LOOP_BIAS: i32 = std::mem::offset_of!(Context, loop_bias) as i32;
const LOOP_LEFT: i32 = std::mem::offset_of!(Context, loop_left) as i32;
const LOOP_INITIAL: i32 = std::mem::offset_of!(Context, loop_initial) as i32;
const IRQ: i32 = std::mem::offset_of!(Context, irq) as i32;
const X: i32 = std::mem::offset_of!(Context, x) as i32;
const BIAS: i32 = std::mem::offset_of!(Context, ram_bias) as i32;
const GUEST_PAGE: i32 = std::mem::offset_of!(Context, guest_page) as i32;
const BASE: i32 = std::mem::offset_of!(Context, ram_base) as i32;
const LAST: i32 = std::mem::offset_of!(Context, ram_last) as i32;
const VIEWS: i32 = std::mem::offset_of!(Context, access_views) as i32;
const CAN_SUM: i32 = std::mem::offset_of!(Context, supervisor_user_access) as i32;
const READ: i32 = std::mem::offset_of!(Context, read) as i32;
const WRITE: i32 = std::mem::offset_of!(Context, write) as i32;
const LOOKUP: i32 = std::mem::offset_of!(Context, lookup) as i32;
const REM: i32 = std::mem::offset_of!(Context, remaining) as i32;
const WHY: i32 = std::mem::offset_of!(Context, reason) as i32;
const RES: i32 = std::mem::offset_of!(Context, reservation) as i32;
const RSZ: i32 = std::mem::offset_of!(Context, reservation_size) as i32;
const FP: i32 = std::mem::offset_of!(Context, fp) as i32;
const MXCSR: i32 = std::mem::offset_of!(Context, mxcsr) as i32;
const SAVED: i32 = std::mem::offset_of!(Context, saved) as i32;
const ALLOWED_STATUS: i32 = std::mem::offset_of!(Context, allowed_status) as i32;
const STATUS_PTR: i32 = std::mem::offset_of!(Context, status_ptr) as i32;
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
        })
    }
    fn addr(&self, n: usize) -> u64 {
        (unsafe { self.x.as_ptr().add(n) }) as u64
    }
    fn append(&mut self, b: &[u8]) -> usize {
        let at = self.len;
        assert!(at + b.len() <= SIZE);
        unsafe { std::ptr::copy_nonoverlapping(b.as_ptr(), self.w.as_ptr().add(at), b.len()) };
        self.len += b.len();
        at
    }
    fn patch(&mut self, at: usize, target: usize) {
        let v = (target as i64 - at as i64 - 4) as i32;
        assert!(at + 4 <= self.len);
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
const R12: u8 = 12;
const BUD: u8 = 13;
const G: u8 = 14;
const CT: u8 = 15;
// Global register mapping persists across translated blocks, including calls.
const MAP: [(u8, u8); 9] = [
    (5, BX),
    (6, BP),
    (7, R12),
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
fn mapped(n: u8) -> Option<u8> {
    MAP.iter().find(|(g, _)| *g == n).map(|(_, r)| *r)
}
#[derive(Default)]
struct E {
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
        let mode = if off == 0 && base & 7 != 5 {
            0
        } else if i8::try_from(off).is_ok() {
            0x40
        } else {
            0x80
        };
        self.b(mode | ((r & 7) << 3) | 4);
        self.b(((index & 7) << 3) | (base & 7));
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
            self.b(0x81);
            self.b(0xc0 | (k << 3) | (r & 7));
            self.d(v)
        }
    }
    fn shift(&mut self, w: bool, r: u8, k: u8, n: u8) {
        if n == 0 {
            return;
        }
        self.rex(w, 0, 0, r);
        self.b(0xc1);
        self.b(0xc0 | (k << 3) | (r & 7));
        self.b(n)
    }
    fn shift_cl(&mut self, w: bool, r: u8, k: u8) {
        self.rex(w, 0, 0, r);
        self.b(0xd3);
        self.b(0xc0 | (k << 3) | (r & 7))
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
        self.patch(at, self.v.len())
    }
    fn get(&mut self, g: u8, tmp: u8) -> u8 {
        if g == 0 {
            self.rr(false, 0x31, tmp, tmp);
            tmp
        } else if let Some(r) = mapped(g) {
            r
        } else {
            self.load(tmp, G, g as i32 * 8);
            tmp
        }
    }
    fn put(&mut self, g: u8, r: u8) {
        if g != 0 {
            if let Some(d) = mapped(g) {
                self.mov(d, r)
            } else {
                self.save(G, g as i32 * 8, r)
            }
        }
    }
    fn call_context(&mut self, target: i32) {
        // The entry trampoline keeps six guest registers in SysV caller-save
        // registers. Preserve those across the board callback and align RSP.
        for r in [SI, DI, R8, R9, R10, R11, D] {
            self.push(r);
        }
        self.mov(DI, CT);
        self.mem(false, &[0xff], 2, CT, target);
        for r in [D, R11, R10, R9, R8, DI, SI] {
            self.pop(r);
        }
    }
    fn finish(&mut self, ops: i32) {
        self.alu_i(true, BUD, 5, ops)
    }
    fn fail(&mut self, pc: u64, done: i32, reason: u32, relative: bool) -> usize {
        self.finish(done);
        self.imm(A, reason as u64);
        self.save(CT, WHY, A);
        self.guest_pc(A, pc, relative);
        self.j(None)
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
struct Trampoline {
    enter: usize,
    exit: usize,
    dispatch: usize,
    interpret: usize,
}
fn trampoline(code: &mut Code) -> Trampoline {
    let mut e = E::default();
    for r in [BX, BP, R12, BUD, G, CT] {
        e.push(r)
    }
    e.mov(CT, DI);
    e.mov(A, SI);
    e.load(G, CT, X);
    e.load(BUD, CT, REM);
    for (g, r) in MAP {
        e.load(r, G, g as i32 * 8)
    }
    e.imm(D, 3);
    e.mem(false, &[0x3b], D, CT, ROUND);
    let integer_entry = e.j(Some(2));
    e.mem(false, &[0x0f, 0xae], 3, CT, SAVED); // stmxcsr
    e.mem(false, &[0x0f, 0xae], 2, CT, MXCSR); // ldmxcsr
    e.here(integer_entry);
    e.v.extend([0xff, 0xe0]); // jmp rax
    let exit = e.v.len();
    e.imm(D, 3);
    e.mem(false, &[0x3b], D, CT, ROUND);
    let integer_exit = e.j(Some(2));
    e.mem(false, &[0x0f, 0xae], 3, CT, FLAGS);
    e.mem(false, &[0x0f, 0xae], 2, CT, SAVED);
    e.here(integer_exit);
    for (g, r) in MAP {
        e.save(G, g as i32 * 8, r)
    }
    e.save(CT, REM, BUD);
    for r in [CT, G, BUD, R12, BP, BX] {
        e.pop(r)
    }
    e.b(0xc3);
    let interpret = e.v.len();
    e.imm(D, 1);
    e.save(CT, WHY, D);
    let leave = e.j(None);
    e.patch(leave, exit);
    let dispatch = e.v.len();
    // rax is next guest PC. Dynamic targets use an exact-tag checked code table.
    e.mov(C, A);
    e.shift(true, C, 5, 1);
    e.mov(D, A);
    e.shift(true, D, 5, 14);
    e.rr(true, 0x31, C, D);
    e.alu_i(false, C, 4, (LOOK - 1) as i32);
    e.shift(true, C, 4, 4);
    e.load(D, CT, LOOKUP);
    e.rr(true, 0x01, C, D);
    e.mem(true, &[0x3b], A, C, 0);
    let miss = e.j(Some(5));
    e.load(D, C, 8);
    e.mov(C, A);
    e.alu_i(true, C, 4, -4096);
    e.save(CT, GUEST_PAGE, C);
    e.v.extend([0xff, 0xe2]);
    e.patch(miss, exit);
    let base = code.append(&e.v);
    Trampoline {
        enter: base,
        exit: base + exit,
        dispatch: base + dispatch,
        interpret: base + interpret,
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
}
struct InstructionPage {
    image: Box<[u8; 4096]>,
    checked_at: u64,
    revision: u64,
}
struct Translations {
    code: Code,
    stub: Trampoline,
    compiler: Compiler,
    blocks: HashMap<CodeKey, BlockState>,
    pending: HashMap<CodeKey, (usize, Vec<usize>)>,
    pages: HashMap<u64, InstructionPage>,
    seen: Box<[u64]>,
    serial: u64,
}
struct AccessBank {
    read: Box<[Page]>,
    write: Box<[Page]>,
    touched_read: Vec<usize>,
    touched_write: Vec<usize>,
}
impl AccessBank {
    fn new(translated: bool) -> Self {
        Self {
            read: pages(translated),
            write: pages(translated),
            touched_read: Vec::new(),
            touched_write: Vec::new(),
        }
    }
    fn ensure(&mut self) {
        if self.read.is_empty() {
            self.read = pages(true);
            self.write = pages(true);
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
pub(super) struct Outcome {
    pub pc: u64,
    pub done: usize,
    pub fallback: bool,
    pub resample: bool,
}
impl Native {
    fn new(translated: bool) -> Self {
        Self {
            lookup: {
                // Empty executable slots may be untouched zero pages. Only
                // PC zero can match a zero tag, and only at its own hash slot.
                let mut slots = unsafe { Box::<[Entry]>::new_zeroed_slice(LOOK).assume_init() };
                slots[lookup_index(0)] = MISS;
                slots
            },
            banks: [AccessBank::new(translated), AccessBank::new(false)],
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
            if bank.read.is_empty() {
                continue;
            }
            for i in bank.touched_read.drain(..) {
                bank.read[i] = EMPTY;
            }
            for i in bank.touched_write.drain(..) {
                bank.write[i] = EMPTY;
            }
            for slots in [&mut bank.read, &mut bank.write] {
                if let Some(z) = slots.first_mut() {
                    z.tag = u64::MAX;
                }
            }
        }
        self.epoch = epoch;
    }
    fn fence_address(&mut self, va: u64) {
        let vpn = va >> 12;
        let tag = page_tag(va);
        let i = (va >> 12) as usize & (TLB - 1);
        for bank in &mut self.banks {
            for cache in [&mut bank.read, &mut bank.write] {
                if let Some(e) = cache.get_mut(i)
                    && e.tag == tag
                {
                    // Distinguish invalidated from untouched slots for sparse reset.
                    e.tag = u64::MAX;
                }
            }
        }
        let used = &mut self.executable_buckets[exec_bucket(vpn)];
        if *used != 0 {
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
        if bank.read.is_empty() {
            return;
        }
        let (cache, touched) = if kind == 1 {
            (&mut bank.read, &mut bank.touched_read)
        } else {
            (&mut bank.write, &mut bank.touched_write)
        };
        let i = (va >> 12) as usize & (TLB - 1);
        if i != 0 && cache[i].tag == 0 {
            touched.push(i);
        }
        cache[i] = Page {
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
        if pc & 1 != 0 || pc & 4095 == 4094 {
            return None;
        }
        if translations.code.len > SIZE - 65536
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
            let key = CodeKey {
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
                            let n = op.len as usize;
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
                    if len == 16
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
                                || !matches!(i.op, 3 | 0x23 | 0x13 | 0x1b | 0x33 | 0x3b | 0x63)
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
                .addr(block.unwrap_or(translations.stub.interpret));
            if entry.code != 0 && entry.tag & 1 == 0 {
                self.executable_buckets[exec_bucket(entry.tag >> 12)] -= 1;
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
        if entrypoint == translations.code.addr(translations.stub.interpret) {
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
        let can_sum = supervisor && !self.banks[1].read.is_empty();
        let views = self
            .banks
            .each_ref()
            .map(|b| [b.read.as_ptr(), b.write.as_ptr()]);
        let mut cx = Context {
            x: h.x.as_mut_ptr(),
            ram_base: base,
            guest_page: pc & !4095,
            ram_bias: ptr.wrapping_sub(base),
            ram_last: len,
            read: views[sum][0],
            write: views[sum][1],
            access_views: views,
            supervisor_user_access: can_sum as u32,
            loop_bias: [0; 2],
            loop_left: 0,
            loop_initial: 0,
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
            irq_mask: [
                h.interrupt_mask(h.csrs[0x300] & !2),
                h.interrupt_mask(h.csrs[0x300] | 2),
            ],
            soft_irq: h.csrs[0x344],
            bus: (b as *const B).cast(),
            irq: irq_line::<B>,
            allowed_status: u32::from(h.mode >= 1),
            status_ptr: h.csrs.as_mut_ptr().wrapping_add(0x300),
            round: if h.csrs[0x300] & (3 << 13) == 0 {
                255
            } else {
                (h.csrs[3] >> 5) as u32
            },
        };
        // The module emits only our own fixed instruction encodings into an RX
        // mapping, with guest addresses checked before generating host RAM accesses.
        let func: unsafe extern "C" fn(*mut Context, u64) -> u64 =
            unsafe { std::mem::transmute(translations.code.addr(translations.stub.enter)) };
        let pc = unsafe { func(&mut cx, entrypoint) };
        if cx.dirty != 0 {
            h.csrs[0x300] |= 3 << 13;
        }
        if cx.flags & 32 != 0 {
            h.csrs[3] |= 1;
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
            fallback: cx.reason == 1,
            resample: cx.reason == 2,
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
        self.code.len = 0;
        self.stub = trampoline(&mut self.code);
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
        c.begin(
            start,
            h.data_translation(),
            h.isa.has(super::Isa::C),
            key.features & 2 != 0,
        );
        if extended.len() > ops.len()
            && extended.iter().filter(|i| matches!(i.op, 3 | 0x23)).count() >= 4
            && let Some(plan) = LoopPlan::analyze(start, extended, c.translated, c.compressed)
        {
            if plan.can_elide() {
                c.loop_elided_version(plan, extended, true);
            }
            c.loop_version(plan, extended, true);
        } else if let Some(plan) = LoopPlan::simple_analyze(start, ops, c.translated, c.compressed)
        {
            c.loop_version(plan, ops, false);
        }
        let mut next = 0;
        for (index, &i) in ops.iter().enumerate() {
            if index < next {
                continue;
            }
            let group = c.memory_run(&ops[index..]);
            if group != 0 {
                next = index + group;
                continue;
            }
            // A straight-line read/modify/write may reuse a checked write
            // translation. Never assume that read permission implies write.
            let rest = &ops[index + 1..];
            c.reuse_load = i.op == 3
                && i.rd != i.a
                && rest
                    .iter()
                    .find(|op| {
                        !matches!(op.op, 0x13 | 0x1b | 0x33 | 0x3b)
                            || op.rd == i.a
                            || matches!(op.op, 0x33 | 0x3b) && op.word >> 25 == 1 && op.f != 0
                    })
                    .is_some_and(|op| {
                        op.op == 0x23 && op.a == i.a && op.imm == i.imm && (op.f & 3) == (i.f & 3)
                    });
            if !c.emit(i) {
                break;
            }
        }
        if c.done == 0 {
            self.pending.remove(&key);
            self.blocks.insert(key, BlockState::Slow);
            return None;
        }
        c.end();
        let at = self.code.append(&c.e.v);
        self.blocks.insert(key, BlockState::Code(at));
        if let Some((first, more)) = self.pending.remove(&key) {
            self.code.patch(first, at);
            for pos in more {
                self.code.patch(pos, at)
            }
        }
        for &p in &c.exits {
            self.code.patch(at + p, self.stub.exit)
        }
        for &p in &c.dispatches {
            self.code.patch(at + p, self.stub.dispatch)
        }
        for &(target, loc) in &c.links {
            let loc = at + loc;
            let target = CodeKey {
                pc: (key.pc & !4095) | (target & 4095),
                ..key
            };
            match self.blocks.get(&target) {
                Some(BlockState::Code(dest)) => self.code.patch(loc, *dest),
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
#[derive(Default)]
struct Compiler {
    e: E,
    pc: u64,
    start_page: u64,
    relative: bool,
    done: i32,
    terminated: bool,
    translated: bool,
    compressed: bool,
    fma: bool,
    fp_written: bool,
    exits: Vec<usize>,
    dispatches: Vec<usize>,
    links: Vec<(u64, usize)>,
    faults: Vec<(usize, u64, i32)>,
    checked: Option<(u8, u64, u8)>,
    reuse_load: bool,
    fast_loop: Option<LoopPlan>,
}
impl Compiler {
    // One emitter belongs to the translation cache. A block is never compiled
    // recursively, so machine bytes and fixups can reuse their high-water marks.
    fn begin(&mut self, pc: u64, translated: bool, compressed: bool, relative: bool) {
        self.e.v.clear();
        self.exits.clear();
        self.dispatches.clear();
        self.links.clear();
        self.faults.clear();
        self.pc = pc;
        self.start_page = pc >> 12;
        self.relative = relative;
        self.translated = translated;
        self.compressed = compressed;
        self.fma = std::is_x86_feature_detected!("fma");
        self.done = 0;
        self.terminated = false;
        self.fp_written = false;
        self.checked = None;
        self.reuse_load = false;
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
        if target >> 12 != self.start_page || target & 4095 == 4094 {
            self.e.guest_pc(A, target, self.relative);
            if accounted {
                self.e.rr(true, 0x85, BUD, BUD);
                self.exits.push(self.e.j(Some(14)));
                self.dispatches.push(self.e.j(None));
            } else {
                self.dynamic();
            }
            return;
        }
        if !accounted {
            self.e.finish(self.done);
        }
        let link = self.e.j(Some(15));
        self.links.push((target, link));
        self.e.here(link);
        self.e.guest_pc(A, target, self.relative);
        self.exits.push(self.e.j(None));
    }
    fn dynamic(&mut self) {
        self.e.finish(self.done);
        self.exits.push(self.e.j(Some(14)));
        self.dispatches.push(self.e.j(None));
    }
    fn end(&mut self) {
        if !self.terminated {
            self.tail(self.pc)
        }
        let mut previous = None;
        for &(at, pc, done) in &self.faults {
            if let Some((old_pc, old_done, stub)) = previous
                && old_pc == pc
                && old_done == done
            {
                self.e.patch(at, stub);
            } else {
                let stub = self.e.v.len();
                self.e.here(at);
                self.exits.push(self.e.fail(pc, done, 1, self.relative));
                previous = Some((pc, done, stub));
            }
        }
    }
    fn arith(&mut self, i: Ins) -> bool {
        let f = i.f;
        let is_imm = matches!(i.op, 0x13 | 0x1b);
        let word = matches!(i.op, 0x1b | 0x3b);
        let fun = i.word >> 25;
        let op = if is_imm {
            match f {
                0 => 0,
                1 if (if word { fun } else { i.word >> 26 }) == 0 => 1,
                2 if !word => 2,
                3 if !word => 3,
                4 if !word => 4,
                5 if (if word { fun } else { i.word >> 26 }) == 0 => 5,
                5 if (if word { fun } else { i.word >> 26 }) == (if word { 32 } else { 16 }) => 8,
                6 if !word => 6,
                7 if !word => 7,
                _ => return false,
            }
        } else {
            match (fun, f) {
                (0, 0) => 0,
                (32, 0) => 9,
                (0, 1) => 1,
                (0, 2) if !word => 2,
                (0, 3) if !word => 3,
                (0, 4) if !word => 4,
                (0, 5) => 5,
                (32, 5) => 8,
                (0, 6) if !word => 6,
                (0, 7) if !word => 7,
                (1, 0) => 10,
                _ => return false,
            }
        };
        if i.rd == 0 {
            return true;
        }
        let e = &mut self.e;
        let a = e.get(i.a, A);
        let b = if is_imm { None } else { Some(e.get(i.b, C)) };
        let mut r = mapped(i.rd).unwrap_or(A);
        if b == Some(r) && r != a {
            r = A
        }
        if matches!(op, 1 | 5 | 8)
            && !is_imm
            && let Some(b) = b
        {
            e.mov(C, b)
        }
        e.mov(r, a);
        match op {
            0 | 4 | 6 | 7 | 9 => {
                if let Some(b) = b {
                    e.rr(
                        !word,
                        match op {
                            0 => 0x01,
                            4 => 0x31,
                            6 => 0x09,
                            7 => 0x21,
                            _ => 0x29,
                        },
                        r,
                        b,
                    )
                } else {
                    e.alu_i(
                        !word,
                        r,
                        match op {
                            0 => 0,
                            4 => 6,
                            6 => 1,
                            _ => 4,
                        },
                        i.imm as i32,
                    )
                }
            }
            1 | 5 | 8 => {
                let k = match op {
                    1 => 4,
                    5 => 5,
                    _ => 7,
                };
                if is_imm {
                    e.shift(!word, r, k, (i.imm & if word { 31 } else { 63 }) as u8)
                } else {
                    e.shift_cl(!word, r, k)
                }
            }
            2 | 3 => {
                if let Some(b) = b {
                    e.rr(true, 0x39, r, b)
                } else {
                    e.alu_i(true, r, 7, i.imm as i32)
                }
                e.set(r, if op == 2 { 12 } else { 2 })
            }
            10 => e.rr2(!word, 0xaf, r, b.unwrap()),
            _ => unreachable!(),
        }
        if word {
            e.rex(true, r, 0, r);
            e.b(0x63);
            e.b(0xc0 | ((r & 7) << 3) | (r & 7));
        }
        e.put(i.rd, r);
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
    // Produces checked host pointer in rax; rcx/rdx are scratch. No memory
    // side effects until alignment, physical range and permission checks pass.
    fn address(&mut self, base: u8, off: i64, n: u8, write: bool) {
        let r = self.e.get(base, A);
        if r != A && off != 0 {
            self.e.mem(true, &[0x8d], A, r, off as i32)
        } else {
            self.e.mov(A, r);
            self.e.alu_i(true, A, 0, off as i32);
        }
        if !self.translated && n != 1 {
            self.e.rex(true, 0, 0, A);
            self.e.b(0xf7);
            self.e.b(0xc0);
            self.e.d((n - 1) as i32);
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
        // A slot is 16 bytes: take the index from bits 12..28 and
        // scale it in one shift/mask pair using the low 32 address bits.
        self.e.rr(false, 0x89, D, A);
        self.e.shift(false, D, 5, 8);
        self.e.alu_i(false, D, 4, ((TLB - 1) << 4) as i32);
        self.e
            .mem(true, &[0x03], D, CT, if write { WRITE } else { READ });
        self.e.mov(C, A);
        self.e.alu_i(true, C, 4, (!4095i32) | (n as i32 - 1));
        self.e.mem(true, &[0x3b], C, D, 0);
        self.check(5);
        self.e.mem(true, &[0x03], A, D, 8);
    }
    fn memory(&mut self, i: Ins) -> bool {
        let fp = matches!(i.op, 7 | 0x27);
        let write = matches!(i.op, 0x23 | 0x27);
        let f = i.f;
        if fp || if write { f > 3 } else { f > 6 } {
            return false;
        }
        let n = 1 << (f & 3);
        if let Some(done) = self.loop_memory(i, n, write, f) {
            return done;
        }
        let key = (i.a, i.imm, n);
        if write && self.checked == Some(key) {
            self.e.mov(A, D)
        } else {
            self.address(i.a, i.imm as i64, n, write || self.reuse_load);
        }
        self.checked = None;
        if !write && self.reuse_load {
            self.e.mov(D, A);
            self.checked = Some(key);
        }
        self.memory_value(i, 0, true);
        true
    }
    fn memory_value(&mut self, i: Ins, displacement: i32, cancel_reservation: bool) {
        let write = i.op == 0x23;
        let f = i.f;
        let n = 1 << (f & 3);
        let e = &mut self.e;
        if write {
            let r = e.get(i.b, C);
            if n == 2 {
                e.b(0x66)
            }
            if n == 1 && (4..8).contains(&r) {
                e.b(0x40)
            }
            e.mem(
                n == 8,
                &[if n == 1 { 0x88 } else { 0x89 }],
                r,
                A,
                displacement,
            );
            if cancel_reservation {
                e.rr(false, 0x31, C, C);
                e.save(CT, RSZ, C);
            }
        } else {
            let r = mapped(i.rd).unwrap_or(C);
            if n == 4 && f == 2 {
                e.mem(true, &[0x63], r, A, displacement)
            } else if n <= 2 {
                e.mem(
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
                    A,
                    displacement,
                )
            } else {
                e.mem(n == 8, &[0x8b], r, A, displacement)
            }
            e.put(i.rd, r)
        }
    }
    // Nearby ordinary accesses with an unchanged base share one proven RAM
    // mapping. A failed guard exits at the *first* instruction, before any
    // effect: the normal path retains precise faults and MMIO semantics.
    fn memory_run(&mut self, ops: &[Ins]) -> usize {
        let first = ops[0];
        if self.terminated || !matches!(first.op, 3 | 0x23) {
            return 0;
        }
        let store = first.op == 0x23;
        let n: u8 = 1 << (first.f & 3);
        let mut low = first.imm as i32;
        let mut high = low;
        let count = ops
            .iter()
            .take_while(|i| {
                let off = i.imm as i32;
                if i.op != first.op
                    || i.a != first.a
                    || i.f != first.f
                    || off.wrapping_sub(first.imm as i32) & (n as i32 - 1) != 0
                    || !store && (i.rd == first.a && first.a != 0 || i.f > 6)
                    || store && i.f > 3
                {
                    return false;
                }
                low = low.min(off);
                high = high.max(off);
                true
            })
            .count();
        if count < 2 || high - low + n as i32 > 4096 {
            return 0;
        }
        self.checked = None;
        self.reuse_load = false;
        // Validate the complete range against the guest virtual page boundary.
        let r = self.e.get(first.a, C);
        self.e.mem(false, &[0x8d], C, r, low);
        self.e.alu_i(false, C, 4, 4095);
        self.e.alu_i(false, C, 7, 4096 - (high - low) - n as i32);
        self.check(7);
        self.address(first.a, low as i64, n, store);
        for (index, &i) in ops[..count].iter().enumerate() {
            self.memory_value(i, i.imm as i32 - low, index == 0);
            self.pc = self.pc.wrapping_add(i.len as u64);
            self.done += 1;
        }
        count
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
    // Moderate finite operands cannot overflow, underflow or produce NaN
    // in these arithmetic operations. All exceptional ranges, non-native
    // rounding modes and conversions retain the exact integer FP implementation.
    fn fp_operand(&mut self, g: u8, xmm: u8, double: bool) {
        self.e.load(C, D, g as i32 * 8);
        if !double {
            self.e.mov(A, C);
            self.e.shift(true, A, 5, 32);
            self.e.alu_i(false, A, 7, -1);
            self.check(5)
        }
        self.e.mov(A, C);
        self.e.shift(true, A, 5, if double { 52 } else { 23 });
        let bias = if double { 1023 } else { 127 };
        let radius = bias / 4;
        self.e.alu_i(false, A, 4, if double { 2047 } else { 255 });
        self.e.alu_i(false, A, 5, bias - radius);
        self.e.alu_i(false, A, 7, radius * 2 + 1);
        self.check(3);
        self.e.b(0x66);
        self.e.rex(double, xmm, 0, C);
        self.e.v.extend([0x0f, 0x6e, 0xc0 | (xmm << 3) | C]);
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
        if i.f != 7 && i.f > 3 {
            return false;
        }
        let w = i.word;
        let double = (w >> 25) & 3 == 1;
        if (w >> 25) & 3 > 1 {
            return false;
        }
        let fma = i.op != 0x53;
        let fun = w >> 27;
        if fma && !self.fma || !fma && !matches!(fun, 0..=3) {
            return false;
        }
        // The rounding mode also encodes FS=Off. Integer code and direct
        // chains do not need separate copies for every floating-point setting.
        self.e.mem(false, &[0x8b], A, CT, ROUND);
        self.e
            .alu_i(false, A, 7, if i.f == 7 { 3 } else { i.f as i32 });
        self.check(if i.f == 7 { 7 } else { 5 });
        self.e.load(D, CT, FP);
        self.fp_operand(i.a, 0, double);
        self.fp_operand(i.b, 1, double);
        if fma {
            self.fp_operand((w >> 27) as u8, 2, double);
            let code = match i.op {
                0x43 => 0xa9,
                0x47 => 0xab,
                0x4b => 0xaf,
                0x4f => 0xad,
                _ => unreachable!(),
            };
            self.e
                .v
                .extend([0xc4, 0xe2, if double { 0xf1 } else { 0x71 }, code, 0xc2]);
        } else {
            self.e.v.extend([
                if double { 0xf2 } else { 0xf3 },
                0x0f,
                match fun {
                    0 => 0x58,
                    1 => 0x5c,
                    2 => 0x59,
                    _ => 0x5e,
                },
                0xc1,
            ]);
        }
        if double {
            self.e.b(0x66);
            self.e.rex(true, 0, 0, C);
            self.e.v.extend([0x0f, 0x7e, 0xc0 | C]);
        } else {
            self.e.v.extend([0x66, 0x0f, 0x7e, 0xc0 | C]);
            self.e.imm(A, 0xffff_ffff_0000_0000);
            self.e.rr(true, 0x09, C, A);
        }
        self.e.save(D, i.rd as i32 * 8, C);
        self.dirty_fp();
        true
    }
    fn status(&mut self, i: Ins) -> bool {
        // SSTATUS is an alias, not a second CSR. Only the common interrupt-
        // enable and supervisor user-memory access operations have native paths.
        let writes = i.a != 0;
        if !matches!(i.f, 2 | 3 | 6 | 7) || (i.f >= 6 && writes && i.a != 2) {
            return false;
        }
        let e = &mut self.e;
        e.mem(false, &[0x83], 7, CT, ALLOWED_STATUS);
        e.b(0);
        self.check(4);
        if i.rd != 0 {
            self.e.mem(false, &[0x83], 7, CT, DIRTY);
            self.e.b(0);
            self.check(5); // Reconcile accrued FP state before observing SD.
        }
        // SUM affects data accesses to user pages, not supervisor instruction
        // fetch. Select a previously checked permission bank in-place. The two
        // banks share no data translations and are both invalidated by a fence.
        let mut selected = None;
        if writes && i.f < 4 {
            let v = self.e.get(i.a, A);
            self.e.mov(A, v);
            self.e.alu_i(true, A, 7, 1 << 18);
            let normal = self.e.j(Some(5));
            self.e.mem(false, &[0x83], 7, CT, CAN_SUM);
            self.e.b(0);
            self.check(4);
            self.e.load(D, CT, STATUS_PTR);
            if i.rd != 0 {
                self.e.load(C, D, 0);
            }
            let set = i.f == 2;
            self.e.mem(true, &[0x81], if set { 1 } else { 4 }, D, 0);
            self.e.d(if set { 1 << 18 } else { !(1 << 18) });
            let bank = VIEWS + if set { 16 } else { 0 };
            self.e.load(A, CT, bank);
            self.e.save(CT, READ, A);
            self.e.load(A, CT, bank + 8);
            self.e.save(CT, WRITE, A);
            selected = Some(self.e.j(None));
            self.e.here(normal);
        }
        if writes && i.f < 4 {
            let val = self.e.get(i.a, A);
            self.e.mov(A, val);
            self.e.rex(true, 0, 0, A);
            self.e.b(0xf7);
            self.e.b(0xc0);
            self.e.d(!2i32);
            self.check(5);
        }
        let e = &mut self.e;
        e.load(D, CT, STATUS_PTR);
        if i.rd != 0 {
            e.load(C, D, 0);
        }
        if writes {
            if i.f >= 6 {
                e.mem(true, &[0x83], if i.f == 6 { 1 } else { 4 }, D, 0);
                e.b(if i.f == 6 { 2 } else { !2u8 });
            } else if i.f == 2 {
                e.mem(true, &[0x09], A, D, 0);
            } else {
                e.rex(true, 0, 0, A);
                e.v.extend([0xf7, 0xd0]);
                e.mem(true, &[0x21], A, D, 0);
            }
        }
        if let Some(j) = selected {
            e.here(j);
        }
        if i.rd != 0 {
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
        if writes {
            // An explicit interrupt-enable CSR write requires evaluation
            // before the next guest instruction, including newly arrived IRQs.
            e.call_context(IRQ);
            e.rr(true, 0x85, A, A);
            let quiet = e.j(Some(4));
            e.finish(self.done + 1);
            e.imm(A, 2);
            e.save(CT, WHY, A);
            e.guest_pc(A, self.pc.wrapping_add(i.len as u64), self.relative);
            self.exits.push(e.j(None));
            e.here(quiet);
        }
        true
    }

    fn emit(&mut self, i: Ins) -> bool {
        if self.terminated {
            return false;
        }
        let next = self.pc.wrapping_add(i.len as u64);
        let target = self.pc.wrapping_add(i.imm);
        if let Some((base, _, _)) = self.checked
            && (matches!(i.op, 0x33 | 0x3b) && i.word >> 25 == 1 && i.f != 0
                || !matches!(i.op, 0x13 | 0x1b | 0x33 | 0x3b | 0x23)
                || i.op != 0x23 && base == i.rd)
        {
            self.checked = None;
        }
        let e = &mut self.e;
        match i.op {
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
                let off = (csr - 0x300) * 8;
                e.load(D, CT, STATUS_PTR);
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
                let r = mapped(i.rd).unwrap_or(A);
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
                let a = e.get(i.a, C);
                let b = e.get(i.b, D);
                e.rr(true, 0x39, a, b);
                let not_taken = e.j(Some(match i.f {
                    0 => 5,
                    1 => 4,
                    4 => 13,
                    5 => 12,
                    6 => 3,
                    7 => 2,
                    _ => unreachable!(),
                }));
                self.done += 1;
                self.tail(target);
                self.e.here(not_taken);
                self.tail(next);
                self.terminated = true;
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
                self.dynamic();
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
