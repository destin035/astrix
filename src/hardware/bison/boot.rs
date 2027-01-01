use super::layout::*;
use crate::firmware::Images;
use std::io;

pub(crate) struct BootImage {
    pub(super) rom: Box<[u8]>,
    nor: Box<[u8]>,
    pub(super) emmc: std::sync::Arc<crate::firmware::Image>,
}
impl BootImage {
    pub fn assemble(images: &Images) -> io::Result<Self> {
        let component = |key: &str, limit: usize| {
            let data = images
                .get(key)
                .ok_or_else(|| io::Error::other(format!("missing firmware component: {key}")))?;
            if data.len() == 0 || data.len() > limit {
                Err(io::Error::other(format!(
                    "{key} must be nonempty and at most {limit} bytes"
                )))
            } else {
                data.unpack()
            }
        };
        let init = component("bison.bootrom", ROM_SIZE)?;
        let mut rom = vec![0xff; ROM_SIZE].into_boxed_slice();
        rom[..init.len()].copy_from_slice(&init);
        let mut nor = vec![0u8; HEADER];
        nor[..4].copy_from_slice(&MAGIC.to_le_bytes());
        nor[4..8].copy_from_slice(&(KINDS as u32).to_le_bytes());
        for (kind, key) in [
            (FSBL, "bison.fsbl"),
            (SBI, "bison.opensbi"),
            (ED_TREE, "bison.dtb"),
            (ED_UEFI, "bison.uefi"),
        ] {
            let data = component(key, LIMIT[kind])?;
            let offset = nor.len().next_multiple_of(4096);
            if offset + data.len() > NOR_SIZE {
                return Err(io::Error::other("Bison boot flash is full"));
            }
            let entry = if kind == ED_TREE { 0 } else { START[kind] };
            let desc = 8 + 16 * kind;
            for (i, field) in [offset, data.len(), START[kind], entry]
                .into_iter()
                .enumerate()
            {
                nor[desc + i * 4..desc + i * 4 + 4].copy_from_slice(&(field as u32).to_le_bytes());
            }
            nor.resize(offset, 0xff);
            nor.extend_from_slice(&data);
        }
        let emmc = images
            .get("bison.emmc")
            .ok_or_else(|| io::Error::other("missing firmware component: bison.emmc"))?
            .clone();
        if emmc.len() != super::emmc::SIZE {
            return Err(io::Error::other("bison.emmc must be a 512 MiB disk image"));
        }
        Ok(Self {
            emmc,
            rom,
            nor: nor.into_boxed_slice(),
        })
    }
    pub(super) fn flash_read(&self, offset: usize, n: u8) -> Option<u64> {
        if offset.checked_add(n as usize)? > NOR_SIZE {
            return None;
        }
        if let Some(v) = super::bus::peek(&self.nor, offset, n) {
            return Some(v);
        }
        let mut buf = [0xffu8; 8];
        if let Some(tail) = self.nor.get(offset..) {
            buf[..tail.len()].copy_from_slice(tail);
        }
        super::bus::peek(&buf, 0, n)
    }
}

// Direct-read engine for a board's write-protected boot NOR. The command port
// exposes normal JEDEC reads independently of the memory mapped XIP window.
#[derive(Default)]
pub(super) struct BootSpi {
    pub enabled: bool,
    address: usize,
    command: u8,
}
impl BootSpi {
    pub fn read(&mut self, reg: u64, image: &BootImage) -> Option<u32> {
        match reg {
            0 => Some(self.enabled as u32),
            4 => Some(self.address as u32),
            8 => Some(self.command as u32),
            12 => match self.command {
                0x03 => {
                    let b = image.flash_read(self.address, 1)? as u32;
                    self.address = (self.address + 1) % NOR_SIZE;
                    Some(b)
                }
                0x9f => {
                    let b = [0xef, 0x40, 0x18]
                        .get(self.address)
                        .copied()
                        .unwrap_or(0xff);
                    self.address = self.address.saturating_add(1);
                    Some(b)
                }
                0x05 => Some(0x1c), // Read-only factory flash, all blocks protected.
                _ => Some(0xff),
            },
            _ => None,
        }
    }
    pub fn write(&mut self, reg: u64, v: u32) -> Option<()> {
        match reg {
            0 => self.enabled = v & 1 != 0,
            4 => self.address = v as usize & (NOR_SIZE - 1),
            8 => {
                self.command = v as u8;
                if self.command == 0x9f {
                    self.address = 0;
                }
            }
            _ => return None,
        }
        Some(())
    }
}
