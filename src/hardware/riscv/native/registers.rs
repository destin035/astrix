use super::*;

// A direct edge inside a loop can carry its own register assignment. All
// other entries and exits use the trampoline ABI, including fault exits.
#[derive(Clone, Copy)]
pub(super) struct Region {
    first: u16,
    last: u16,
    pub regs: [(u8, u8); 8],
}
impl Default for Region {
    fn default() -> Self {
        Self {
            first: 1,
            last: 0,
            regs: MAP,
        }
    }
}
impl Region {
    pub fn contains(&self, pc: u64) -> bool {
        (self.first..=self.last).contains(&((pc & 4095) as u16))
    }
    // Find disjoint inner loops on one immutable instruction page. Scanning
    // halfwords also finds compressed back edges. Only register preferences
    // come from this scan; decoding and all execution checks stay in the JIT.
    pub fn find(image: &[u8; 4096]) -> Vec<Self> {
        let read = |at: usize| {
            let raw = u32::from_le_bytes(image[at..at + 4].try_into().unwrap());
            Ins::new(if raw & 3 == 3 { raw } else { raw & 65535 })
        };
        let mut result = Vec::new();
        let mut free = 0;
        for end in (2..=4092).step_by(2) {
            let half = u16::from_le_bytes([image[end], image[end + 1]]);
            if !matches!(half & 127, 0x63 | 0x6f)
                && !(half & 3 == 1 && half >> 13 >= 5 && half & 0x1000 != 0)
            {
                continue;
            }
            let branch = read(end);
            if !(branch.op == 0x63 || branch.op == 0x6f && branch.rd == 0) {
                continue;
            }
            let first = end.wrapping_add(branch.imm as usize);
            if first < free || first >= end {
                continue;
            }
            let mut freq = [0u16; 32];
            let mut defined = 0u32;
            let mut written = 0u32;
            let mut incoming = 0u32;
            let mut at = first;
            while at <= end {
                let i = read(at);
                let (a, b, d) = match i.op {
                    3 | 0x13 | 0x1b => (i.a, 0, i.rd),
                    0x33 | 0x3b | 0x2f => (i.a, i.b, i.rd),
                    0x23 | 0x63 => (i.a, i.b, 0),
                    0x37 | 0x17 => (0, 0, i.rd),
                    7 | 0x27 => (i.a, 0, 0),
                    0x43 | 0x47 | 0x4b | 0x4f | 0x53 => (0, 0, 0),
                    0x6f if i.rd == 0 => (0, 0, 0),
                    _ => break,
                };
                // Values read before a local definition cross a block
                // boundary. Prefer loop-carried values to block temporaries.
                incoming |= ((1 << a) | (1 << b)) & !defined;
                defined |= 1 << d;
                written |= 1 << d;
                freq[a as usize] += 1;
                freq[b as usize] += 1;
                freq[d as usize] += 2;
                if matches!(i.op, 0x63 | 0x6f) {
                    defined = 0;
                }
                if at == end {
                    let mut regs = MAP;
                    let mut carried = incoming & written;
                    while carried != 0 {
                        freq[carried.trailing_zeros() as usize] += 2;
                        carried &= carried - 1;
                    }
                    let mut cost = MAP.map(|(g, _)| {
                        let n = std::mem::take(&mut freq[g as usize]);
                        if n == 0 { 0 } else { n + 2 }
                    });
                    freq[0] = 0;
                    // Charge for displacing an active ABI value, but allow
                    // a hot register to win even when all eight are used.
                    loop {
                        let (best, &gain) =
                            freq.iter().enumerate().max_by_key(|&(_, n)| n).unwrap();
                        let (slot, &loss) =
                            cost.iter().enumerate().min_by_key(|&(_, n)| n).unwrap();
                        if gain < 2 || gain <= loss {
                            break;
                        }
                        regs[slot].0 = best as u8;
                        freq[best] = 0;
                        cost[slot] = u16::MAX;
                    }
                    if regs != MAP {
                        result.push(Self {
                            first: first as u16,
                            last: end as u16,
                            regs,
                        });
                        free = end + branch.len as usize;
                    }
                    break;
                }
                at += i.len as usize;
            }
        }
        result
    }
}
impl E {
    pub(super) fn mapped(&self, n: u8) -> Option<u8> {
        self.region
            .regs
            .iter()
            .find(|(g, _)| *g == n)
            .map(|&(_, r)| r)
    }
    pub(super) fn enter_region(&mut self) {
        for ((g, r), (home, _)) in self.region.regs.into_iter().zip(MAP) {
            if g != home {
                self.save(G, x_offset(home), r);
                self.load(r, G, x_offset(g));
            }
        }
    }
    pub(super) fn leave_region(&mut self) {
        for ((g, r), (home, _)) in self.region.regs.into_iter().zip(MAP) {
            if g != home {
                self.save(G, x_offset(g), r);
                self.load(r, G, x_offset(home));
            }
        }
    }
}
