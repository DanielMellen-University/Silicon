/// Failure when a guest access is not wholly inside mapped RAM.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MemoryError {
    pub address: u64,
    pub size: usize,
}

/// Contiguous guest RAM starting at physical address zero.
#[derive(Debug)]
pub struct Memory(Vec<u8>);

impl Memory {
    pub fn new(size: usize) -> Self {
        Self(vec![0; size])
    }

    /// Size of RAM in bytes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn read(&self, address: u64, size: usize) -> Result<&[u8], MemoryError> {
        Ok(&self.0[self.range(address, size)?])
    }

    pub fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), MemoryError> {
        let range = self.range(address, bytes.len())?;
        self.0[range].copy_from_slice(bytes);
        Ok(())
    }

    /// All of RAM, for devices that read and write guest memory directly.
    pub(crate) fn bytes_mut(&mut self) -> &mut [u8] {
        &mut self.0
    }

    pub(crate) fn range(
        &self,
        address: u64,
        size: usize,
    ) -> Result<std::ops::Range<usize>, MemoryError> {
        usize::try_from(address)
            .ok()
            .and_then(|start| start.checked_add(size).map(|end| start..end))
            .filter(|range| range.end <= self.0.len())
            .ok_or(MemoryError { address, size })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_out_of_bounds_without_partial_write() {
        let mut ram = Memory::new(4);
        ram.write(2, &[1, 2]).unwrap();
        assert!(ram.write(3, &[9, 9]).is_err());
        assert_eq!(ram.read(2, 2).unwrap(), &[1, 2]);
        assert!(ram.read(u64::MAX, 2).is_err());
    }
}
