// NVMe NVM controller. Queue addresses and PRPs are device DMA addresses,
// never host pointers. SSD contents outlive controller reset but not the slot.
use super::dma::{AccessFault, Dma};
impl From<AccessFault> for u16 {
    fn from(_: AccessFault) -> Self {
        4
    }
} // Data Transfer Error
use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::{
        fs::{DirBuilderExt, FileExt, OpenOptionsExt},
        io::AsRawFd,
    },
    path::PathBuf,
};
const SIZE: u64 = 64 << 30;
const MAX_IO: usize = 128 << 10;
const QUEUES: usize = 5; // admin plus four I/O queue pairs
const ENTRIES: u16 = 256;
pub(super) struct Disk {
    file: File,
    id: [u8; 16],
}
impl Disk {
    pub fn new() -> io::Result<Self> {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))
            .ok_or_else(|| io::Error::other("no per-user storage directory"))?
            .join("astrix/disks");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&cache)?;
        // An unnamed sparse inode on the cache filesystem. Kernel lifetime also
        // handles daemon crashes; no 64 GiB allocation or stale path to clean.
        let file = match OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0o20200000)
            .mode(0o600)
            .open(&cache)
        {
            Ok(f) => f,
            Err(e) if matches!(e.raw_os_error(), Some(95 | 22 | 21)) => {
                use std::sync::atomic::{AtomicU64, Ordering};
                static SEQ: AtomicU64 = AtomicU64::new(0);
                loop {
                    let p = cache.join(format!(
                        ".nvme-{}-{}",
                        std::process::id(),
                        SEQ.fetch_add(1, Ordering::Relaxed)
                    ));
                    match OpenOptions::new()
                        .create_new(true)
                        .read(true)
                        .write(true)
                        .mode(0o600)
                        .open(&p)
                    {
                        Ok(f) => {
                            std::fs::remove_file(p)?;
                            break f;
                        }
                        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                        Err(e) => return Err(e),
                    }
                }
            }
            Err(e) => return Err(e),
        };
        file.set_len(SIZE)?;
        let mut id = [0; 16];
        std::io::Read::read_exact(&mut File::open("/dev/urandom")?, &mut id)?;
        id[6] = (id[6] & 15) | 64;
        id[8] = (id[8] & 63) | 128;
        Ok(Self { file, id })
    }
    fn discard(&self, offset: u64, length: u64) -> io::Result<()> {
        unsafe extern "C" {
            fn fallocate(fd: i32, mode: i32, offset: i64, len: i64) -> i32;
        }
        if length != 0
            && unsafe { fallocate(self.file.as_raw_fd(), 3, offset as i64, length as i64) } != 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}
impl<F: FnMut(u64, usize)> Dma<'_, F> {
    fn prps(&self, c: &[u8], len: usize) -> Result<Vec<(u64, usize)>, u16> {
        if len == 0 {
            return Ok(vec![]);
        }
        if len > MAX_IO {
            return Err(2);
        }
        let first = q(c, 24);
        let next = q(c, 32);
        if first & 3 != 0 {
            return Err(2);
        }
        let n = len.min(4096 - (first as usize & 4095));
        let mut parts = vec![(first, n)];
        let mut left = len - n;
        if left != 0 {
            if next & (if left <= 4096 { 4095 } else { 7 }) != 0 {
                return Err(2);
            }
            if left <= 4096 {
                parts.push((next, left))
            } else {
                // The first list can start at a qword offset; subsequent lists
                // and data pages must start at a controller page boundary.
                let mut at = next;
                while left != 0 {
                    let mut slot = [0; 8];
                    self.read(at, &mut slot)?;
                    let p = u64::from_le_bytes(slot);
                    if p & 4095 != 0 {
                        return Err(2);
                    }
                    // Last entry in a list page links to the next list
                    // when more than one data page remains.
                    if at & 4095 == 4088 && left > 4096 {
                        at = p;
                        continue;
                    }
                    let n = left.min(4096);
                    parts.push((p, n));
                    at = at.checked_add(8).ok_or(4u16)?;
                    left -= n;
                }
            }
        }
        for &(a, n) in &parts {
            self.range(a, n)?;
        }
        Ok(parts)
    }
}
fn h(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn d(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn q(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}
fn put16(b: &mut [u8], offset: usize, v: u16) {
    b[offset..offset + 2].copy_from_slice(&v.to_le_bytes())
}
fn put32(b: &mut [u8], offset: usize, v: u32) {
    b[offset..offset + 4].copy_from_slice(&v.to_le_bytes())
}
fn put64(b: &mut [u8], offset: usize, v: u64) {
    b[offset..offset + 8].copy_from_slice(&v.to_le_bytes())
}
fn text(b: &mut [u8], v: &[u8]) {
    b.fill(b' ');
    let n = b.len().min(v.len());
    b[..n].copy_from_slice(&v[..n])
}
#[derive(Default, Clone, Copy)]
struct Sq {
    addr: u64,
    len: u16,
    head: u16,
    tail: u16,
    cq: usize,
}
#[derive(Default, Clone, Copy)]
struct Cq {
    addr: u64,
    len: u16,
    head: u16,
    tail: u16,
    phase: bool,
    vector: u16,
    ien: bool,
    used: u16,
}
pub(super) struct Controller {
    pub disk: Disk,
    cc: u32,
    csts: u32,
    aqa: u32,
    asq: u64,
    acq: u64,
    mask: u32,
    sq: [Sq; QUEUES],
    cq: [Cq; QUEUES],
    work: bool,
    features: [u32; 16],
    aer: Option<u16>,
}
impl Controller {
    pub fn new(disk: Disk) -> Self {
        Self {
            disk,
            cc: 0,
            csts: 0,
            aqa: 0,
            asq: 0,
            acq: 0,
            mask: 0,
            sq: [Sq::default(); QUEUES],
            cq: [Cq::default(); QUEUES],
            work: false,
            features: Self::default_features(),
            aer: None,
        }
    }
    fn default_features() -> [u32; 16] {
        let mut f = [0; 16];
        f[6] = 1;
        let queues = QUEUES as u32 - 2;
        f[7] = queues | (queues << 16);
        f
    }
    fn reset(&mut self) {
        self.csts = 0;
        self.sq.fill(Sq::default());
        self.cq.fill(Cq::default());
        self.mask = 0;
        self.features = Self::default_features();
        self.aer = None;
        self.work = false
    }
    pub fn read(&self, a: usize) -> u32 {
        match a {
            0 => u32::from(ENTRIES - 1) | (1 << 16) | (2 << 24),
            4 => 1 << 5,
            8 => 0x0002_0000,
            12 | 16 => self.mask,
            20 => self.cc,
            28 => self.csts,
            36 => self.aqa,
            40 => self.asq as u32,
            44 => (self.asq >> 32) as u32,
            48 => self.acq as u32,
            52 => (self.acq >> 32) as u32,
            _ => 0,
        }
    }
    pub fn write(&mut self, a: usize, v: u32) {
        let ready = self.cc & 1 != 0;
        match a {
            12 => self.mask |= v,
            16 => self.mask &= !v,
            20 => {
                self.cc = v;
                if v & 1 == 0 {
                    self.reset()
                } else if !ready {
                    let sl = ((self.aqa & 0xfff) + 1) as u16;
                    let cl = (((self.aqa >> 16) & 0xfff) + 1) as u16;
                    if (v & (0xff << 16)) != 0x00460000
                        || v & (0x7f << 4) != 0
                        || self.asq == 0
                        || self.acq == 0
                        || sl > ENTRIES
                        || cl > ENTRIES
                        || sl < 2
                        || cl < 2
                    {
                        self.csts = 2;
                        return;
                    }
                    self.sq[0] = Sq {
                        addr: self.asq,
                        len: sl,
                        ..Sq::default()
                    };
                    self.cq[0] = Cq {
                        addr: self.acq,
                        len: cl,
                        phase: true,
                        ien: true,
                        ..Cq::default()
                    };
                    self.csts = 1
                } else if v & (3 << 14) != 0 {
                    self.csts |= 8
                } else {
                    self.csts &= !12
                }
            }
            36 if !ready => self.aqa = v & 0x0fff0fff,
            40 if !ready => self.asq = self.asq & !0xffff_ffff | (v as u64 & !4095),
            44 if !ready => self.asq = (self.asq & 0xffff_ffff) | (u64::from(v) << 32),
            48 if !ready => self.acq = self.acq & !0xffff_ffff | (v as u64 & !4095),
            52 if !ready => self.acq = (self.acq & 0xffff_ffff) | (u64::from(v) << 32),
            o if ready && (4096..4096 + 8 * QUEUES).contains(&o) => {
                let id = (o - 4096) / 8;
                if (o & 4) == 0 {
                    if v < u32::from(self.sq[id].len) {
                        self.sq[id].tail = v as u16;
                        self.work = true
                    }
                } else {
                    let c = &mut self.cq[id];
                    if v < u32::from(c.len) {
                        let used = (v as u16 + c.len - c.head) % c.len;
                        c.used = c.used.saturating_sub(used);
                        c.head = v as u16;
                        self.work = true
                    }
                }
            }
            _ => (),
        }
    }
    pub fn has_work(&self) -> bool {
        self.work
    }
    pub fn intx(&self) -> bool {
        self.cq
            .iter()
            .any(|c| c.ien && c.used != 0 && self.mask & (1 << c.vector) == 0)
    }
    pub fn run<F: FnMut(u64, usize)>(
        &mut self,
        b: &mut Dma<'_, F>,
        mut interrupt: impl FnMut(&mut Dma<'_, F>, u16),
    ) {
        if !self.work || self.csts & 3 != 1 {
            return;
        }
        self.work = false;
        for i in 0..QUEUES {
            loop {
                let s = self.sq[i];
                if s.len == 0 || s.head == s.tail {
                    break;
                }
                let c = self.cq[s.cq];
                if c.len < 2 || c.used >= c.len - 1 {
                    break;
                }
                let mut cmd = [0; 64];
                if !s
                    .addr
                    .checked_add(u64::from(s.head) * 64)
                    .is_some_and(|a| b.read(a, &mut cmd).is_ok())
                {
                    self.csts |= 2;
                    return;
                }
                let next = (s.head + 1) % s.len;
                self.sq[i].head = next;
                let cid = h(&cmd, 2);
                if i == 0 && cmd[0] == 0x0c && self.aer.is_none() {
                    self.aer = Some(cid);
                    continue;
                }
                let result = if cmd[1] & 0xc3 != 0 {
                    Err(2)
                } else if i == 0 {
                    self.admin(&cmd, b)
                } else {
                    self.io(&cmd, b)
                };
                let mut complete = [0; 16];
                let (res, status) = match result {
                    Ok(v) => (v, 0),
                    Err(e) => (0, e),
                };
                put32(&mut complete, 0, res);
                put16(&mut complete, 8, next);
                put16(&mut complete, 10, i as u16);
                put16(&mut complete, 12, cid);
                put16(&mut complete, 14, (status << 1) | u16::from(c.phase));
                if !c
                    .addr
                    .checked_add(u64::from(c.tail) * 16)
                    .is_some_and(|a| b.write(a, &complete).is_ok())
                {
                    self.csts |= 2;
                    return;
                }
                let c = &mut self.cq[s.cq];
                c.used += 1;
                c.tail += 1;
                if c.tail == c.len {
                    c.tail = 0;
                    c.phase = !c.phase
                }
                if c.ien {
                    interrupt(b, c.vector)
                }
            }
        }
    }
    fn admin<F: FnMut(u64, usize)>(&mut self, c: &[u8], b: &mut Dma<'_, F>) -> Result<u32, u16> {
        let w = d(c, 40);
        let par = d(c, 44);
        let ns = d(c, 4);
        let addr = q(c, 24);
        let id = (w & 65535) as usize;
        match c[0] {
            0 | 4 => {
                if id == 0 || id >= QUEUES {
                    return Err(0x101);
                }
                if c[0] == 0 {
                    if self.sq[id].len == 0 {
                        return Err(0x101);
                    }
                    self.sq[id] = Sq::default()
                } else {
                    if self.cq[id].len == 0 || self.sq.iter().any(|s| s.len != 0 && s.cq == id) {
                        return Err(0x10c);
                    }
                    self.cq[id] = Cq::default()
                }
            }
            1 | 5 => {
                let len = (w >> 16) + 1;
                if id == 0 || id >= QUEUES {
                    return Err(0x101);
                }
                if !(2..=u32::from(ENTRIES)).contains(&len) {
                    return Err(0x102);
                }
                if par & 1 == 0 || addr & 4095 != 0 {
                    return Err(2);
                }
                b.range(addr, len as usize * if c[0] == 1 { 64 } else { 16 })?;
                if c[0] == 5 {
                    let vec = (par >> 16) as u16;
                    if self.cq[id].len != 0 || usize::from(vec) >= QUEUES {
                        return Err(0x108);
                    }
                    self.cq[id] = Cq {
                        addr,
                        len: len as u16,
                        vector: vec,
                        ien: par & 2 != 0,
                        phase: true,
                        ..Cq::default()
                    }
                } else {
                    let cq = (par >> 16) as usize;
                    if self.sq[id].len != 0 || cq >= QUEUES || self.cq[cq].len == 0 {
                        return Err(0x100);
                    }
                    self.sq[id] = Sq {
                        addr,
                        len: len as u16,
                        cq,
                        ..Sq::default()
                    }
                }
            }
            6 => {
                let mut data = [0; 4096];
                match w & 255 {
                    1 => {
                        put16(&mut data, 0, 0xa57a);
                        put16(&mut data, 2, 0xa57a);
                        let serial = format!(
                            "BISN{:016X}",
                            u64::from_be_bytes(self.disk.id[..8].try_into().unwrap())
                        );
                        text(&mut data[4..24], serial.as_bytes());
                        text(&mut data[24..64], b"Astrix Bison NVMe SSD");
                        text(&mut data[64..72], b"1");
                        data[77] = 5;
                        put16(&mut data, 78, 1);
                        put32(&mut data, 80, 0x20000);
                        data[111] = 1;
                        data[258] = 3;
                        data[261] = 0;
                        data[512] = 0x66;
                        data[513] = 0x44;
                        put32(&mut data, 516, 1);
                        put16(&mut data, 520, 4);
                        data[525] = 1;
                        let name = format!(
                            "nqn.2014-08.org.nvmexpress:uuid:{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
                            u32::from_be_bytes(self.disk.id[0..4].try_into().unwrap()),
                            u16::from_be_bytes(self.disk.id[4..6].try_into().unwrap()),
                            u16::from_be_bytes(self.disk.id[6..8].try_into().unwrap()),
                            u16::from_be_bytes(self.disk.id[8..10].try_into().unwrap()),
                            u64::from_be_bytes(self.disk.id[8..16].try_into().unwrap())
                                & 0xffffffffffff
                        );
                        data[768..768 + name.len()].copy_from_slice(name.as_bytes());
                    }
                    0 if ns == 1 => {
                        for o in [0, 8, 16] {
                            put64(&mut data, o, SIZE / 512)
                        }
                        data[33] = 0;
                        data[128 + 2] = 9;
                        data[104..120].copy_from_slice(&self.disk.id);
                    }
                    2 => {
                        if ns == 0 {
                            put32(&mut data, 0, 1)
                        }
                    }
                    3 if ns == 1 => {
                        data[0] = 2;
                        data[1] = 16;
                        data[4..20].copy_from_slice(&self.disk.id);
                    }
                    0 | 3 => return Err(0xb),
                    _ => return Err(2),
                };
                let mut pos = 0;
                for (a, n) in b.prps(c, 4096)? {
                    b.write(a, &data[pos..pos + n])?;
                    pos += n
                }
            }
            2 => {
                let num = ((w >> 16) | ((par & 65535) << 16)) as u64 + 1;
                let len = usize::try_from(num * 4).map_err(|_| 2u16)?;
                if !matches!(w & 255, 1..=3) {
                    return Err(2);
                }
                let mut buf = vec![0; len.min(MAX_IO)];
                if w & 255 == 2 && q(c, 48) == 0 && buf.len() >= 3 {
                    put16(&mut buf, 1, 300)
                }
                let mut pos = 0;
                for (a, n) in b.prps(c, len)? {
                    b.write(a, &buf[pos..pos + n])?;
                    pos += n
                }
            }
            9 | 10 => {
                let f = (w & 255) as usize;
                if f == 7 {
                    if self.sq[1..].iter().any(|s| s.len != 0) && c[0] == 9 {
                        return Err(0xc);
                    }
                    let n = (QUEUES as u32) - 2;
                    if c[0] == 9 {
                        self.features[f] = (par & 65535).min(n) | ((par >> 16).min(n) << 16);
                    }
                    return Ok(self.features[f]);
                }
                if !matches!(f, 1 | 4 | 6 | 8 | 9 | 11) {
                    return Err(2);
                }
                if c[0] == 9 {
                    if f == 6 {
                        if par > 1 {
                            return Err(2);
                        }
                        if par == 0 && self.features[6] != 0 {
                            self.disk.file.sync_data().map_err(|_| 6u16)?;
                        }
                    }
                    self.features[f] = par
                };
                return Ok(self.features[f]);
            }
            8 => return Ok(1),
            0xc => return Err(0x105),
            _ => return Err(1),
        }
        Ok(0)
    }
    fn io<F: FnMut(u64, usize)>(&mut self, c: &[u8], b: &mut Dma<'_, F>) -> Result<u32, u16> {
        if d(c, 4) != 1 && !(c[0] == 0 && d(c, 4) == u32::MAX) {
            return Err(0xb);
        }
        match c[0] {
            0 => self.disk.file.sync_data().map_err(|_| 6u16)?,
            1 | 2 => {
                let lba = q(c, 40);
                let len = ((d(c, 48) & 65535) as usize + 1) * 512;
                let mut off = lba
                    .checked_mul(512)
                    .filter(|n| n.checked_add(len as u64).is_some_and(|e| e <= SIZE))
                    .ok_or(0x80u16)?;
                let parts = b.prps(c, len)?;
                for (a, n) in parts {
                    if c[0] == 1 {
                        self.disk.file.write_all_at(b.source(a, n)?, off)
                    } else {
                        self.disk.file.read_exact_at(b.destination(a, n)?, off)
                    }
                    .map_err(|_| 6u16)?;
                    off += n as u64
                }
                if c[0] == 1 && (d(c, 48) & (1 << 30) != 0 || self.features[6] == 0) {
                    self.disk.file.sync_data().map_err(|_| 6u16)?
                }
            }
            9 => {
                let n = (d(c, 40) as usize & 255) + 1;
                let mut buf = vec![0; n * 16];
                let mut pos = 0;
                for (a, len) in b.prps(c, buf.len())? {
                    b.read(a, &mut buf[pos..pos + len])?;
                    pos += len
                }
                if d(c, 44) & 4 != 0 {
                    for range in buf.as_chunks::<16>().0 {
                        let len = u64::from(d(range, 4)) * 512;
                        let off = q(range, 8)
                            .checked_mul(512)
                            .filter(|n| n.checked_add(len).is_some_and(|e| e <= SIZE))
                            .ok_or(0x80u16)?;
                        self.disk.discard(off, len).map_err(|_| 6u16)?
                    }
                }
            }
            _ => return Err(1),
        }
        Ok(0)
    }
}
