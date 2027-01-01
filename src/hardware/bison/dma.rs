// Physical DMA view of the Bison interconnect. Bus masters use the same coherent DDR
// and interrupt apertures as the hart; guest addresses never become host pointers.
use super::{RAM, aia::Aia};
pub(super) struct AccessFault;
pub(super) struct Dma<'a, F: FnMut(u64, usize)> {
    pub ram: &'a mut [u8],
    pub aia: &'a mut Aia,
    pub snoop: F,
}
impl<F: FnMut(u64, usize)> Dma<'_, F> {
    pub fn range(&self, addr: u64, len: usize) -> Result<std::ops::Range<usize>, AccessFault> {
        let i = addr
            .checked_sub(RAM)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or(AccessFault)?;
        let end = i
            .checked_add(len)
            .filter(|&n| n <= self.ram.len())
            .ok_or(AccessFault)?;
        Ok(i..end)
    }
    pub fn read(&self, a: u64, out: &mut [u8]) -> Result<(), AccessFault> {
        out.copy_from_slice(&self.ram[self.range(a, out.len())?]);
        Ok(())
    }
    pub fn write(&mut self, a: u64, input: &[u8]) -> Result<(), AccessFault> {
        let r = self.range(a, input.len())?;
        self.ram[r].copy_from_slice(input);
        (self.snoop)(a, input.len());
        Ok(())
    }
    pub fn message(&mut self, addr: u64, data: u32) {
        if !self.aia.msi(addr, data) {
            let _ = self.write(addr, &data.to_le_bytes());
        }
    }
    pub fn source(&self, a: u64, n: usize) -> Result<&[u8], AccessFault> {
        Ok(&self.ram[self.range(a, n)?])
    }
    pub fn destination(&mut self, a: u64, n: usize) -> Result<&mut [u8], AccessFault> {
        let r = self.range(a, n)?;
        (self.snoop)(a, n);
        Ok(&mut self.ram[r])
    }
}

impl<F: FnMut(u64, usize)> crate::hardware::DmaMemory for Dma<'_, F> {
    type Fault = AccessFault;
    fn read(&self, a: u64, out: &mut [u8]) -> Result<(), AccessFault> {
        self.read(a, out)
    }
    fn write(&mut self, a: u64, data: &[u8]) -> Result<(), AccessFault> {
        self.write(a, data)
    }
    fn source(&self, a: u64, n: usize) -> Result<&[u8], AccessFault> {
        self.source(a, n)
    }
}
