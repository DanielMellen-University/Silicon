//! Standalone virtio-mmio block device (virtio 1.x, MMIO version 2).
//!
//! The device owns an in-memory disk image addressed in 512-byte sectors.
//! A guest driver talks to it through the standard virtio-mmio register
//! window and one virtqueue: each request is a descriptor chain holding a
//! 16-byte header (`type`, reserved, `sector`), zero or more data buffers,
//! and a one-byte status buffer the device fills in.
//!
//! This module is deliberately self-contained: it does not depend on the
//! CPU, CSR, trap, or paging code, and it operates on a plain guest-memory
//! byte slice when processing the queue, so it can be unit tested alone.

use std::fmt;

/// Bytes per sector. All disk addressing is in units of this size.
pub const SECTOR_SIZE: usize = 512;
/// `MagicValue` register: the ASCII bytes `virt` as a little-endian word.
pub const MAGIC_VALUE: u32 = 0x7472_6976;
/// `Version` register: modern (non-legacy) virtio-mmio.
pub const VERSION: u32 = 2;
/// `DeviceID` register value for a block device.
pub const DEVICE_ID_BLOCK: u32 = 2;
/// `VendorID` register value reported to the guest.
pub const VENDOR_ID: u32 = 0x554d_4551;
/// Suggested MMIO base address, one page above the UART at `0x1000_0000`.
pub const MMIO_BASE: u64 = 0x1000_1000;
/// Size of the register window, including the config space at `0x100`.
pub const MMIO_SIZE: u64 = 0x200;

/// Request type: read sectors from disk into guest memory.
pub const REQ_IN: u32 = 0;
/// Request type: write guest memory sectors to disk.
pub const REQ_OUT: u32 = 1;
/// Request type: flush volatile write cache (a no-op success here).
pub const REQ_FLUSH: u32 = 4;
/// Request type: return the device id string. Not supported.
pub const REQ_GET_ID: u32 = 8;

/// Status byte written to the request's status descriptor on success.
pub const STATUS_OK: u8 = 0;
/// Status byte for an I/O error, e.g. a sector past the end of the disk.
pub const STATUS_IOERR: u8 = 1;
/// Status byte for a request type this device does not support.
pub const STATUS_UNSUPP: u8 = 2;

/// Feature bit: the disk is read-only.
pub const FEATURE_RO: u64 = 1 << 5;
/// Feature bit: `blk_size` in config space is valid.
pub const FEATURE_BLK_SIZE: u64 = 1 << 6;
/// Feature bit: flush requests are supported.
pub const FEATURE_FLUSH: u64 = 1 << 9;

/// Errors returned by the direct sector and queue APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlkError {
    /// The sector range lies outside the disk image.
    OutOfRange,
    /// A buffer length is not a whole number of sectors (or is empty
    /// where at least one sector is required).
    BadBufferLength,
    /// A write was attempted on a read-only disk.
    ReadOnly,
    /// The request type is not supported by this device.
    Unsupported,
    /// The descriptor chain in guest memory is malformed.
    MalformedQueue,
    /// A descriptor or ring address lies outside guest memory.
    GuestMemoryOutOfBounds,
}

impl fmt::Display for BlkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let msg = match self {
            BlkError::OutOfRange => "sector range outside disk image",
            BlkError::BadBufferLength => "buffer is not a whole number of sectors",
            BlkError::ReadOnly => "disk is read-only",
            BlkError::Unsupported => "unsupported request type",
            BlkError::MalformedQueue => "malformed descriptor chain",
            BlkError::GuestMemoryOutOfBounds => "descriptor outside guest memory",
        };
        f.write_str(msg)
    }
}

impl std::error::Error for BlkError {}

/// A virtio block device backed by an in-memory disk image.
#[derive(Debug, Clone)]
pub struct VirtioBlk {
    image: Vec<u8>,
    read_only: bool,
}

impl VirtioBlk {
    /// Create a zeroed disk with `sectors` sectors.
    pub fn new_sectors(sectors: usize) -> Self {
        Self {
            image: vec![0; sectors * SECTOR_SIZE],
            read_only: false,
        }
    }

    /// Create a disk from an existing image. A trailing partial sector is
    /// padded with zeroes so the image is always sector-aligned.
    pub fn from_image(mut image: Vec<u8>) -> Self {
        let rem = image.len() % SECTOR_SIZE;
        if rem != 0 {
            image.resize(image.len() + (SECTOR_SIZE - rem), 0);
        }
        Self {
            image,
            read_only: false,
        }
    }

    /// Mark the disk read-only (advertises [`FEATURE_RO`]).
    pub fn set_read_only(&mut self, read_only: bool) {
        self.read_only = read_only;
    }

    /// Whether the disk rejects writes.
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Disk capacity in sectors, as reported in config space.
    pub fn capacity_sectors(&self) -> u64 {
        (self.image.len() / SECTOR_SIZE) as u64
    }

    /// The raw disk image, for inspection and persistence by the host.
    pub fn image(&self) -> &[u8] {
        &self.image
    }

    fn sector_range(
        &self,
        sector: u64,
        buf_len: usize,
    ) -> Result<std::ops::Range<usize>, BlkError> {
        if buf_len == 0 || buf_len % SECTOR_SIZE != 0 {
            return Err(BlkError::BadBufferLength);
        }
        let start = usize::try_from(sector)
            .ok()
            .and_then(|s| s.checked_mul(SECTOR_SIZE))
            .ok_or(BlkError::OutOfRange)?;
        let end = start.checked_add(buf_len).ok_or(BlkError::OutOfRange)?;
        if end > self.image.len() {
            return Err(BlkError::OutOfRange);
        }
        Ok(start..end)
    }

    /// Read whole sectors starting at `sector` into `buf`.
    pub fn read_sectors(&self, sector: u64, buf: &mut [u8]) -> Result<(), BlkError> {
        let range = self.sector_range(sector, buf.len())?;
        buf.copy_from_slice(&self.image[range]);
        Ok(())
    }

    /// Write whole sectors from `buf` starting at `sector`.
    pub fn write_sectors(&mut self, sector: u64, buf: &[u8]) -> Result<(), BlkError> {
        if self.read_only {
            return Err(BlkError::ReadOnly);
        }
        let range = self.sector_range(sector, buf.len())?;
        self.image[range].copy_from_slice(buf);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_disk_is_zeroed_and_sized() {
        let disk = VirtioBlk::new_sectors(4);
        assert_eq!(disk.capacity_sectors(), 4);
        assert_eq!(disk.image().len(), 4 * SECTOR_SIZE);
        assert!(disk.image().iter().all(|&b| b == 0));
    }

    #[test]
    fn from_image_pads_partial_sector() {
        let disk = VirtioBlk::from_image(vec![0xAB; SECTOR_SIZE + 10]);
        assert_eq!(disk.capacity_sectors(), 2);
        assert_eq!(disk.image()[SECTOR_SIZE + 10], 0);
    }

    #[test]
    fn sector_write_then_read_round_trips() {
        let mut disk = VirtioBlk::new_sectors(3);
        let data = [0x5A; SECTOR_SIZE];
        disk.write_sectors(2, &data).unwrap();
        let mut buf = [0; SECTOR_SIZE];
        disk.read_sectors(2, &mut buf).unwrap();
        assert_eq!(buf, data);
        disk.read_sectors(0, &mut buf).unwrap();
        assert_eq!(buf, [0; SECTOR_SIZE]);
    }

    #[test]
    fn multi_sector_transfer() {
        let mut disk = VirtioBlk::new_sectors(4);
        let mut data = vec![0; 2 * SECTOR_SIZE];
        data[0] = 1;
        data[SECTOR_SIZE] = 2;
        disk.write_sectors(1, &data).unwrap();
        let mut buf = vec![0; 2 * SECTOR_SIZE];
        disk.read_sectors(1, &mut buf).unwrap();
        assert_eq!(buf, data);
    }

    #[test]
    fn out_of_range_and_bad_lengths_are_rejected() {
        let mut disk = VirtioBlk::new_sectors(2);
        let buf = [0; SECTOR_SIZE];
        assert_eq!(disk.write_sectors(2, &buf), Err(BlkError::OutOfRange));
        assert_eq!(
            disk.write_sectors(1, &[0; 2 * SECTOR_SIZE]),
            Err(BlkError::OutOfRange)
        );
        assert_eq!(
            disk.write_sectors(0, &[0; 100]),
            Err(BlkError::BadBufferLength)
        );
        assert_eq!(disk.write_sectors(0, &[]), Err(BlkError::BadBufferLength));
        let mut out = [0; 100];
        assert_eq!(
            disk.read_sectors(0, &mut out),
            Err(BlkError::BadBufferLength)
        );
    }

    #[test]
    fn read_only_disk_rejects_writes_but_reads() {
        let mut disk = VirtioBlk::from_image(vec![7; SECTOR_SIZE]);
        disk.set_read_only(true);
        assert!(disk.is_read_only());
        assert_eq!(
            disk.write_sectors(0, &[0; SECTOR_SIZE]),
            Err(BlkError::ReadOnly)
        );
        let mut buf = [0; SECTOR_SIZE];
        disk.read_sectors(0, &mut buf).unwrap();
        assert_eq!(buf, [7; SECTOR_SIZE]);
    }
}
