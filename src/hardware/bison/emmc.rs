use crate::firmware::{BLOCK, Image};
use std::{collections::BTreeMap, sync::Arc};
const PAGE: usize = 4096;
const SECTOR: u32 = 512;
pub const BLOCKS: u32 = 1024 * 1024;
pub const SIZE: usize = BLOCKS as usize * SECTOR as usize;
pub enum Data {
    Ext,
    Read(u32),
    Write(u32),
    BusTest(bool),
}
pub struct Reply {
    pub bits: u128,
    pub data: Option<Data>,
}
#[repr(u32)]
#[derive(Clone, Copy, PartialEq)]
enum State {
    Idle,
    Ready,
    Ident,
    Standby,
    Transfer,
    Sending,
    Receive,
}
pub struct Emmc {
    factory: Arc<Image>,
    cached: Box<[u8]>,
    cached_id: usize,
    scratch: Vec<u8>,
    dirty: BTreeMap<u32, Option<Box<[u8; PAGE]>>>,
    state: State,
    rca: u16,
    ext: [u8; 512],
    erase_start: Option<u32>,
    erase_end: Option<u32>,
    bus_test: [u8; 8],
    status: u32,
    pub count: Option<u32>,
}
impl Emmc {
    pub fn new(factory: Arc<Image>) -> Self {
        let mut card = Self {
            factory,
            cached: vec![0; BLOCK].into_boxed_slice(),
            cached_id: usize::MAX,
            scratch: Vec::new(),
            dirty: Default::default(),
            state: State::Idle,
            rca: 0,
            ext: [0; 512],
            erase_start: None,
            erase_end: None,
            bus_test: [0; 8],
            status: 0,
            count: None,
        };
        card.reset();
        card
    }
    pub fn reset(&mut self) {
        self.state = State::Idle;
        self.rca = 0;
        self.status = 0;
        self.bus_test = [0; 8];
        self.count = None;
        self.erase_start = None;
        self.erase_end = None;
        self.ext.fill(0);
        // Factory partition configuration is finalized: the full capacity is
        // the user area; GP, RPMB and both boot areas have zero size.
        self.ext[160] = 1;
        self.ext[155] = 1;
        self.ext[192] = 8;
        self.ext[194] = 2;
        self.ext[196] = 3; // HS26 + HS52 (SDR)
        self.ext[212..216].copy_from_slice(&BLOCKS.to_le_bytes());
        self.ext[224] = 1;
        self.ext[221] = 1;
        self.ext[223] = 1;
        self.ext[248] = 1;
        self.ext[247] = 1;
    }
    pub fn width(&self) -> u8 {
        match self.ext[183] {
            1 => 4,
            2 => 8,
            _ => 1,
        }
    }
    fn r1(&mut self) -> u128 {
        let r = self.status
            | (self.state as u32) << 9
            | if matches!(self.state, State::Standby | State::Transfer) {
                1 << 8
            } else {
                0
            };
        self.status = 0;
        r as u128
    }
    fn ident() -> u128 {
        let mut c = [0u8; 16];
        c[0] = 0xda;
        c[1] = 1;
        c[2] = 0x41;
        c[3..9].copy_from_slice(b"BISON0");
        c[9] = 0x10;
        c[10..14].copy_from_slice(&0x41535801u32.to_be_bytes());
        c[14] = 0x19;
        c[15] = 1;
        u128::from_be_bytes(c)
    }
    fn csd() -> u128 {
        (3u128 << 126)
            | (4u128 << 122)
            | (0x0eu128 << 112)
            | (0x32u128 << 96)
            | (0x5f5u128 << 84)
            | (9u128 << 80)
            | (0x7ffu128 << 62)
            | (7u128 << 47)
            | (31u128 << 42)
            | (31u128 << 37)
            | (3u128 << 26)
            | (9u128 << 22)
            | 1
    }
    pub fn command(&mut self, cmd: u8, arg: u32) -> Option<Reply> {
        use State::*;
        let mut data = None;
        let bits = match cmd {
            0 => {
                self.reset();
                0
            }
            1 if matches!(self.state, Idle | Ready) => {
                self.state = Ready;
                0x80ff8080
            }
            2 if self.state == Ready => {
                self.state = Ident;
                Self::ident()
            }
            3 if matches!(self.state, Ident | Standby) => {
                self.rca = (arg >> 16) as u16;
                self.state = Standby;
                self.r1()
            }
            9 | 10
                if matches!(self.state, Standby | Transfer) && arg >> 16 == u32::from(self.rca) =>
            {
                if cmd == 9 {
                    Self::csd()
                } else {
                    Self::ident()
                }
            }
            7 if arg == 0 => {
                self.state = Standby;
                return None;
            }
            7 if arg >> 16 == u32::from(self.rca) && self.state == Standby => {
                self.state = Transfer;
                self.r1()
            }
            13 if arg >> 16 == u32::from(self.rca) => self.r1(),
            12 => {
                self.state = Transfer;
                self.count = None;
                self.r1()
            }
            6 if self.state == Transfer => {
                let idx = ((arg >> 16) & 255) as usize;
                let val = (arg >> 8) as u8;
                let mode = (arg >> 24) & 3;
                if matches!(idx, 15 | 32 | 33 | 34 | 162 | 175 | 179 | 183 | 185)
                    && match idx {
                        179 => val & 7 == 0,
                        183 => matches!(val, 0..=2),
                        185 => val <= 1,
                        _ => true,
                    }
                {
                    self.ext[idx] = match mode {
                        1 => self.ext[idx] | val,
                        2 => self.ext[idx] & !val,
                        3 => val,
                        _ => self.ext[idx],
                    };
                } else {
                    self.status |= 1 << 7
                }
                self.r1()
            }
            8 if self.state == Transfer => {
                data = Some(Data::Ext);
                self.state = State::Sending;
                self.r1()
            }
            16 if self.state == Transfer => {
                if arg != SECTOR {
                    self.status |= 1 << 29
                }
                self.r1()
            }
            23 if self.state == Transfer => {
                self.count = Some(arg & 0xffff);
                self.r1()
            }
            17 | 18 | 24 | 25 if self.state == Transfer => {
                if !arg.is_multiple_of(SECTOR) || arg / SECTOR >= BLOCKS {
                    self.status |= 1 << 31
                } else {
                    let read = cmd < 20;
                    data = Some(if read {
                        Data::Read(arg / SECTOR)
                    } else {
                        Data::Write(arg / SECTOR)
                    });
                    self.state = if read { State::Sending } else { Receive };
                }
                self.r1()
            }
            14 | 19 if self.state == Transfer => {
                let read = cmd == 14;
                data = Some(Data::BusTest(read));
                self.state = if read { State::Sending } else { Receive };
                self.r1()
            }
            35 if self.state == Transfer => {
                self.erase_start = Some(arg / SECTOR);
                self.r1()
            }
            36 if self.state == Transfer => {
                self.erase_end = Some(arg / SECTOR);
                self.r1()
            }
            38 if self.state == Transfer => {
                if let (Some(s), Some(e)) = (self.erase_start.take(), self.erase_end.take()) {
                    if s <= e && e < BLOCKS {
                        self.erase(s, e)
                    } else {
                        self.status |= 1 << 28
                    }
                } else {
                    self.status |= 1 << 28
                }
                self.r1()
            }
            5 | 55 if self.state == Idle => return None,
            _ if matches!(self.state, Idle | Ready | Ident) => return None,
            _ => {
                self.status |= 1 << 22;
                self.r1()
            }
        };
        Some(Reply { bits, data })
    }
    pub fn done(&mut self) {
        self.state = State::Transfer;
        self.count = None
    }
    fn page(&mut self, id: u32) -> Option<&[u8]> {
        if let Some(value) = self.dirty.get(&id) {
            return Some(value.as_deref().map_or(&[0; PAGE], |p| p));
        }
        let offset = id as usize * PAGE;
        let b = offset / BLOCK;
        if self.cached_id != b {
            self.cached_id = usize::MAX;
            self.factory
                .block(b, &mut self.cached, &mut self.scratch)
                .ok()?;
            self.cached_id = b;
        }
        Some(&self.cached[offset % BLOCK..offset % BLOCK + PAGE])
    }
    fn write_bytes(&mut self, off: u64, buf: &[u8]) -> bool {
        let mut pos = 0;
        self.fill_pages(off, buf.len(), |dst| {
            dst.copy_from_slice(&buf[pos..pos + dst.len()]);
            pos += dst.len()
        })
    }
    pub fn fill_pages(&mut self, off: u64, total: usize, mut fill: impl FnMut(&mut [u8])) -> bool {
        if off + total as u64 > SIZE as u64 {
            return false;
        }
        let mut offset = off as usize;
        let end = offset + total;
        while offset < end {
            let id = (offset / PAGE) as u32;
            let pos = offset % PAGE;
            let n = (PAGE - pos).min(end - offset);
            if !matches!(self.dirty.get(&id), Some(Some(_))) {
                let mut page = Box::new([0; PAGE]);
                if pos != 0 || n != PAGE {
                    let Some(pristine) = self.page(id) else {
                        return false;
                    };
                    page.copy_from_slice(pristine);
                }
                self.dirty.insert(id, Some(page));
            }
            fill(&mut self.dirty.get_mut(&id).unwrap().as_mut().unwrap()[pos..pos + n]);
            offset += n;
        }
        true
    }
    fn erase(&mut self, s: u32, e: u32) {
        let mut at = s as usize * 512;
        let end = (e as usize + 1) * 512;
        while at < end {
            let n = (PAGE - at % PAGE).min(end - at);
            if n == PAGE {
                self.dirty.insert((at / PAGE) as u32, None);
            } else {
                if !self.write_bytes(at as u64, &[0; PAGE][..n]) {
                    self.status |= 1 << 19;
                    return;
                }
            }
            at += n;
        }
    }
    pub fn read_pages(&mut self, mut at: u64, len: usize, mut visit: impl FnMut(&[u8])) -> bool {
        let end = at + len as u64;
        if end > SIZE as u64 {
            return false;
        }
        while at < end {
            let pos = (at % PAGE as u64) as usize;
            let n = (PAGE - pos).min((end - at) as usize);
            let Some(p) = self.page((at / PAGE as u64) as u32) else {
                return false;
            };
            visit(&p[pos..pos + n]);
            at += n as u64;
        }
        true
    }
    pub fn read(&mut self, data: &Data, off: usize, out: &mut [u8]) -> bool {
        match *data {
            Data::Ext => self
                .ext
                .get(off..off + out.len())
                .map(|x| out.copy_from_slice(x))
                .is_some(),
            Data::BusTest(true) => {
                for (i, v) in out.iter_mut().enumerate() {
                    *v = !self.bus_test[(i + off) % 8]
                }
                true
            }
            Data::Read(b) => {
                let mut pos = 0;
                self.read_pages(u64::from(b) * 512 + off as u64, out.len(), |part| {
                    out[pos..pos + part.len()].copy_from_slice(part);
                    pos += part.len()
                })
            }
            _ => false,
        }
    }
    pub fn write(&mut self, data: &Data, off: usize, buf: &[u8]) -> bool {
        match *data {
            Data::Write(b) => self.write_bytes(u64::from(b) * 512 + off as u64, buf),
            Data::BusTest(false) => {
                for (i, &v) in buf.iter().enumerate() {
                    self.bus_test[(i + off) % 8] = v
                }
                true
            }
            _ => false,
        }
    }
}
