// Device-side physical transactions. No borrowed guest byte slices escape to
// callers while other bus masters or native guest code can touch DDR.
use super::{RAM, RAM_SIZE, aia::Fabric, ram::Ram};
pub(super) struct AccessFault;
pub(super) struct Dma<'a> {
    pub ram: Option<&'a Ram>,
    pub fabric: &'a Fabric,
}
impl Dma<'_> {
    pub fn range(&self, addr: u64, len: usize) -> Result<std::ops::Range<usize>, AccessFault> {
        let i = addr
            .checked_sub(RAM)
            .and_then(|x| usize::try_from(x).ok())
            .ok_or(AccessFault)?;
        let e = i
            .checked_add(len)
            .filter(|&x| self.ram.is_some() && x <= RAM_SIZE)
            .ok_or(AccessFault)?;
        Ok(i..e)
    }
    pub fn read(&self, a: u64, out: &mut [u8]) -> Result<(), AccessFault> {
        let i = self.range(a, out.len())?.start;
        self.ram.unwrap().dma_read(i, out);
        Ok(())
    }
    pub fn write(&mut self, a: u64, data: &[u8]) -> Result<(), AccessFault> {
        let i = self.range(a, data.len())?.start;
        self.ram.unwrap().dma_write(i, data);
        Ok(())
    }
    pub fn message(&mut self, a: u64, data: u32) {
        if !self.fabric.msi(a, data) {
            let _ = self.write(a, &data.to_le_bytes());
        }
    }
}
impl crate::hardware::DmaMemory for Dma<'_> {
    type Fault = AccessFault;
    fn read_append(&self, a: u64, n: usize, out: &mut Vec<u8>) -> Result<(), AccessFault> {
        let i = self.range(a, n)?.start;
        self.ram.unwrap().dma_append(i, n, out);
        Ok(())
    }
    fn write_pair(&mut self, a: u64, head: &[u8], tail: &[u8]) -> Result<(), AccessFault> {
        let i = self.range(a, head.len() + tail.len())?.start;
        self.ram.unwrap().dma_write_pair(i, head, tail);
        Ok(())
    }
    fn read(&self, a: u64, out: &mut [u8]) -> Result<(), AccessFault> {
        self.read(a, out)
    }
    fn write(&mut self, a: u64, data: &[u8]) -> Result<(), AccessFault> {
        self.write(a, data)
    }
}
