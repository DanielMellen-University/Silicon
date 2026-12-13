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
//!
//! ```
//! use silicon::virtio_blk::{REQ_IN, REQ_OUT, SECTOR_SIZE, STATUS_OK, VirtioBlk};
//!
//! let mut disk = VirtioBlk::new_sectors(4);
//! let mut data = vec![0x5A; SECTOR_SIZE];
//! assert_eq!(disk.process_request(REQ_OUT, 2, &mut data), STATUS_OK);
//! let mut buf = vec![0; SECTOR_SIZE];
//! assert_eq!(disk.process_request(REQ_IN, 2, &mut buf), STATUS_OK);
//! assert_eq!(buf, data);
//! ```

use std::fmt;

/// Bytes per sector. All disk addressing is in units of this size.
pub const SECTOR_SIZE: usize = 512;
/// `MagicValue` register: the ASCII bytes `virt` as a little-endian word.
pub const MAGIC_VALUE: u32 = 0x7472_6976;
/// PLIC source the disk interrupt line drives (first virtio slot on QEMU `virt`).
pub const IRQ: u32 = 1;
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
    device_features_sel: u32,
    driver_features: u64,
    driver_features_sel: u32,
    status: u8,
    queue_sel: u32,
    queue_num: u32,
    queue_ready: bool,
    queue_desc: u64,
    queue_avail: u64,
    queue_used: u64,
    interrupt_status: u32,
    last_avail_idx: u16,
    notify_pending: bool,
    config_generation: u32,
    reads: u64,
    writes: u64,
    flushes: u64,
}

impl VirtioBlk {
    /// Create a zeroed disk with `sectors` sectors.
    pub fn new_sectors(sectors: usize) -> Self {
        Self::from_image(vec![0; sectors * SECTOR_SIZE])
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
            device_features_sel: 0,
            driver_features: 0,
            driver_features_sel: 0,
            status: 0,
            queue_sel: 0,
            queue_num: 0,
            queue_ready: false,
            queue_desc: 0,
            queue_avail: 0,
            queue_used: 0,
            interrupt_status: 0,
            last_avail_idx: 0,
            notify_pending: false,
            config_generation: 0,
            reads: 0,
            writes: 0,
            flushes: 0,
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
        if buf_len == 0 || !buf_len.is_multiple_of(SECTOR_SIZE) {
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

/// Register offsets in the virtio-mmio window.
pub mod reg {
    pub const MAGIC_VALUE: u64 = 0x00;
    pub const VERSION: u64 = 0x04;
    pub const DEVICE_ID: u64 = 0x08;
    pub const VENDOR_ID: u64 = 0x0c;
    pub const DEVICE_FEATURES: u64 = 0x10;
    pub const DEVICE_FEATURES_SEL: u64 = 0x14;
    pub const DRIVER_FEATURES: u64 = 0x20;
    pub const DRIVER_FEATURES_SEL: u64 = 0x24;
    pub const QUEUE_SEL: u64 = 0x30;
    pub const QUEUE_NUM_MAX: u64 = 0x34;
    pub const QUEUE_NUM: u64 = 0x38;
    pub const QUEUE_READY: u64 = 0x44;
    pub const QUEUE_NOTIFY: u64 = 0x50;
    pub const INTERRUPT_STATUS: u64 = 0x60;
    pub const INTERRUPT_ACK: u64 = 0x64;
    pub const STATUS: u64 = 0x70;
    pub const QUEUE_DESC_LOW: u64 = 0x80;
    pub const QUEUE_DESC_HIGH: u64 = 0x84;
    pub const QUEUE_AVAIL_LOW: u64 = 0x90;
    pub const QUEUE_AVAIL_HIGH: u64 = 0x94;
    pub const QUEUE_USED_LOW: u64 = 0xa0;
    pub const QUEUE_USED_HIGH: u64 = 0xa4;
    pub const CONFIG_GENERATION: u64 = 0xfc;
    pub const CONFIG: u64 = 0x100;
}

/// Device status bits written by the driver during initialization.
pub mod status {
    pub const ACKNOWLEDGE: u8 = 1;
    pub const DRIVER: u8 = 2;
    pub const DRIVER_OK: u8 = 4;
    pub const FEATURES_OK: u8 = 8;
    pub const FAILED: u8 = 128;
}

/// Maximum virtqueue size this device accepts.
pub const QUEUE_NUM_MAX: u32 = 128;
/// InterruptStatus bit: the used ring has new entries.
pub const INTERRUPT_USED_RING: u32 = 1;
/// InterruptStatus bit: config space changed.
pub const INTERRUPT_CONFIG: u32 = 2;

impl VirtioBlk {
    /// Feature bits offered to the driver.
    pub fn device_features(&self) -> u64 {
        let mut features = FEATURE_BLK_SIZE | FEATURE_FLUSH;
        if self.read_only {
            features |= FEATURE_RO;
        }
        features
    }

    /// Features the driver has accepted so far.
    pub fn driver_features(&self) -> u64 {
        self.driver_features
    }

    /// Current device status byte.
    pub fn status(&self) -> u8 {
        self.status
    }

    /// Whether the driver finished initialization (`DRIVER_OK`).
    pub fn is_driver_ok(&self) -> bool {
        self.status & status::DRIVER_OK != 0
    }

    /// Read a 32-bit MMIO register at `offset` from the window base.
    /// Unimplemented offsets read as zero, per virtio-mmio convention.
    pub fn read_reg(&self, offset: u64) -> u32 {
        match offset {
            reg::MAGIC_VALUE => MAGIC_VALUE,
            reg::VERSION => VERSION,
            reg::DEVICE_ID => DEVICE_ID_BLOCK,
            reg::VENDOR_ID => VENDOR_ID,
            reg::DEVICE_FEATURES => {
                let shift = self.device_features_sel * 32;
                if shift >= 64 {
                    0
                } else {
                    (self.device_features() >> shift) as u32
                }
            }
            reg::QUEUE_NUM_MAX => {
                if self.queue_sel == 0 {
                    QUEUE_NUM_MAX
                } else {
                    0
                }
            }
            reg::QUEUE_READY => u32::from(self.queue_ready),
            reg::INTERRUPT_STATUS => self.interrupt_status,
            reg::STATUS => u32::from(self.status),
            reg::CONFIG_GENERATION => self.config_generation,
            // Config space: capacity u64, size_max, seg_max, geometry,
            // blk_size. Only capacity and blk_size are meaningful here.
            x if (reg::CONFIG..reg::CONFIG + 0x18).contains(&x) => {
                self.read_config((x - reg::CONFIG) as usize)
            }
            _ => 0,
        }
    }

    fn read_config(&self, offset: usize) -> u32 {
        let capacity = self.capacity_sectors();
        match offset {
            0 => capacity as u32,
            4 => (capacity >> 32) as u32,
            8 => SECTOR_SIZE as u32,  // size_max: one sector per segment
            12 => 1,                  // seg_max
            20 => SECTOR_SIZE as u32, // blk_size
            _ => 0,
        }
    }

    /// Absolute-address read: `addr` inside `[MMIO_BASE, MMIO_BASE +
    /// MMIO_SIZE)` maps to [`Self::read_reg`], anything else reads zero.
    pub fn read_mmio(&self, addr: u64) -> u32 {
        match addr.checked_sub(MMIO_BASE) {
            Some(offset) if offset < MMIO_SIZE => self.read_reg(offset),
            _ => 0,
        }
    }
}

impl VirtioBlk {
    /// Reset device state (status, features, queue, interrupts) while
    /// keeping the disk image, as a guest writing 0 to `Status` requests.
    pub fn reset(&mut self) {
        self.device_features_sel = 0;
        self.driver_features = 0;
        self.driver_features_sel = 0;
        self.status = 0;
        self.queue_sel = 0;
        self.queue_num = 0;
        self.queue_ready = false;
        self.queue_desc = 0;
        self.queue_avail = 0;
        self.queue_used = 0;
        self.interrupt_status = 0;
        self.last_avail_idx = 0;
        self.notify_pending = false;
        self.config_generation = self.config_generation.wrapping_add(1);
    }

    /// Whether a queue notification is waiting for [`Self::process_queue`].
    pub fn notify_pending(&self) -> bool {
        self.notify_pending
    }

    /// Pending interrupt bits, as read from `InterruptStatus`.
    pub fn interrupt_status(&self) -> u32 {
        self.interrupt_status
    }

    /// Queue size the driver configured (0 until set).
    pub fn queue_num(&self) -> u32 {
        self.queue_num
    }

    /// Whether the driver marked the queue ready.
    pub fn queue_ready(&self) -> bool {
        self.queue_ready
    }

    /// Write a 32-bit MMIO register at `offset` from the window base.
    /// Read-only and unknown offsets are ignored.
    pub fn write_reg(&mut self, offset: u64, value: u32) {
        match offset {
            reg::DEVICE_FEATURES_SEL => self.device_features_sel = value,
            reg::DRIVER_FEATURES_SEL => self.driver_features_sel = value,
            reg::DRIVER_FEATURES => {
                let shift = self.driver_features_sel * 32;
                if shift < 64 {
                    let mask = 0xffff_ffffu64 << shift;
                    self.driver_features =
                        (self.driver_features & !mask) | ((value as u64) << shift);
                }
            }
            reg::QUEUE_SEL => self.queue_sel = value,
            reg::QUEUE_NUM => {
                if self.queue_sel == 0 {
                    self.queue_num = value.min(QUEUE_NUM_MAX);
                }
            }
            reg::QUEUE_READY => {
                if self.queue_sel == 0 {
                    self.queue_ready = value != 0;
                    if self.queue_ready {
                        self.last_avail_idx = 0;
                    }
                }
            }
            reg::QUEUE_NOTIFY => {
                if value == 0 && self.queue_ready {
                    self.notify_pending = true;
                }
            }
            reg::INTERRUPT_ACK => self.interrupt_status &= !value,
            reg::STATUS => self.write_status(value as u8),
            reg::QUEUE_DESC_LOW => self.queue_desc = set_low(self.queue_desc, value),
            reg::QUEUE_DESC_HIGH => self.queue_desc = set_high(self.queue_desc, value),
            reg::QUEUE_AVAIL_LOW => self.queue_avail = set_low(self.queue_avail, value),
            reg::QUEUE_AVAIL_HIGH => self.queue_avail = set_high(self.queue_avail, value),
            reg::QUEUE_USED_LOW => self.queue_used = set_low(self.queue_used, value),
            reg::QUEUE_USED_HIGH => self.queue_used = set_high(self.queue_used, value),
            _ => {}
        }
    }

    fn write_status(&mut self, value: u8) {
        if value == 0 {
            self.reset();
            return;
        }
        let mut next = self.status | value;
        // FEATURES_OK is only kept if the driver accepted a subset of the
        // offered features; otherwise the device clears it so the driver
        // knows negotiation failed.
        if next & status::FEATURES_OK != 0 && self.driver_features & !self.device_features() != 0 {
            next &= !status::FEATURES_OK;
        }
        self.status = next;
    }

    /// Absolute-address write, mirroring [`Self::read_mmio`].
    pub fn write_mmio(&mut self, addr: u64, value: u32) {
        if let Some(offset) = addr.checked_sub(MMIO_BASE)
            && offset < MMIO_SIZE
        {
            self.write_reg(offset, value);
        }
    }
}

fn set_low(word: u64, value: u32) -> u64 {
    (word & 0xffff_ffff_0000_0000) | u64::from(value)
}

fn set_high(word: u64, value: u32) -> u64 {
    (word & 0xffff_ffff) | (u64::from(value) << 32)
}

impl VirtioBlk {
    /// Completed read requests (direct or via the queue).
    pub fn read_count(&self) -> u64 {
        self.reads
    }

    /// Completed write requests.
    pub fn write_count(&self) -> u64 {
        self.writes
    }

    /// Completed flush requests.
    pub fn flush_count(&self) -> u64 {
        self.flushes
    }

    /// Execute one block request against `data`, returning the virtio
    /// status byte ([`STATUS_OK`], [`STATUS_IOERR`], or [`STATUS_UNSUPP`])
    /// instead of a `Result`, matching what the guest sees.
    ///
    /// For [`REQ_IN`], sectors are copied into `data`; for [`REQ_OUT`],
    /// sectors are copied out of `data`. `data` must hold a whole number
    /// of sectors. [`REQ_FLUSH`] ignores `sector` and `data`.
    pub fn process_request(&mut self, req_type: u32, sector: u64, data: &mut [u8]) -> u8 {
        match req_type {
            REQ_IN => match self.read_sectors(sector, data) {
                Ok(()) => {
                    self.reads += 1;
                    STATUS_OK
                }
                Err(_) => STATUS_IOERR,
            },
            REQ_OUT => {
                let bytes = data.to_vec();
                match self.write_sectors(sector, &bytes) {
                    Ok(()) => {
                        self.writes += 1;
                        STATUS_OK
                    }
                    Err(_) => STATUS_IOERR,
                }
            }
            REQ_FLUSH => {
                self.flushes += 1;
                STATUS_OK
            }
            _ => STATUS_UNSUPP,
        }
    }
}

/// Descriptor flag: another descriptor follows via `next`.
pub const DESC_F_NEXT: u16 = 1;
/// Descriptor flag: the buffer is device-writable (guest-readable).
pub const DESC_F_WRITE: u16 = 2;
/// Descriptor flag: the buffer holds an indirect descriptor table.
/// Indirect descriptors are rejected by this device.
pub const DESC_F_INDIRECT: u16 = 4;

/// One virtqueue descriptor: a guest buffer plus chain links.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub addr: u64,
    pub len: u32,
    pub flags: u16,
    pub next: u16,
}

impl Descriptor {
    /// Whether the device may write into this buffer.
    pub fn is_writable(&self) -> bool {
        self.flags & DESC_F_WRITE != 0
    }
}

fn guest_slice(mem: &[u8], addr: u64, len: usize) -> Result<&[u8], BlkError> {
    let start = usize::try_from(addr).map_err(|_| BlkError::GuestMemoryOutOfBounds)?;
    let end = start
        .checked_add(len)
        .ok_or(BlkError::GuestMemoryOutOfBounds)?;
    mem.get(start..end).ok_or(BlkError::GuestMemoryOutOfBounds)
}

fn guest_slice_mut(mem: &mut [u8], addr: u64, len: usize) -> Result<&mut [u8], BlkError> {
    let start = usize::try_from(addr).map_err(|_| BlkError::GuestMemoryOutOfBounds)?;
    let end = start
        .checked_add(len)
        .ok_or(BlkError::GuestMemoryOutOfBounds)?;
    mem.get_mut(start..end)
        .ok_or(BlkError::GuestMemoryOutOfBounds)
}

fn read_u16(mem: &[u8], addr: u64) -> Result<u16, BlkError> {
    let bytes = guest_slice(mem, addr, 2)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn write_u16(mem: &mut [u8], addr: u64, value: u16) -> Result<(), BlkError> {
    guest_slice_mut(mem, addr, 2)?.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn write_u32(mem: &mut [u8], addr: u64, value: u32) -> Result<(), BlkError> {
    guest_slice_mut(mem, addr, 4)?.copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Read descriptor `index` from the table at `table_addr` in guest memory.
/// Each entry is 16 bytes: addr u64, len u32, flags u16, next u16.
pub fn read_descriptor(mem: &[u8], table_addr: u64, index: u16) -> Result<Descriptor, BlkError> {
    let base = table_addr + u64::from(index) * 16;
    let bytes = guest_slice(mem, base, 16)?;
    Ok(Descriptor {
        addr: u64::from_le_bytes(bytes[0..8].try_into().unwrap()),
        len: u32::from_le_bytes(bytes[8..12].try_into().unwrap()),
        flags: u16::from_le_bytes(bytes[12..14].try_into().unwrap()),
        next: u16::from_le_bytes(bytes[14..16].try_into().unwrap()),
    })
}

/// Follow the descriptor chain starting at `head`, rejecting loops,
/// out-of-range indices, and indirect descriptors.
pub fn collect_chain(
    mem: &[u8],
    table_addr: u64,
    head: u16,
    queue_num: u32,
) -> Result<Vec<Descriptor>, BlkError> {
    if queue_num == 0 || u32::from(head) >= queue_num {
        return Err(BlkError::MalformedQueue);
    }
    let mut chain = Vec::new();
    let mut index = head;
    loop {
        if chain.len() >= queue_num as usize {
            return Err(BlkError::MalformedQueue);
        }
        let desc = read_descriptor(mem, table_addr, index)?;
        if desc.flags & DESC_F_INDIRECT != 0 {
            return Err(BlkError::MalformedQueue);
        }
        chain.push(desc);
        if desc.flags & DESC_F_NEXT == 0 {
            return Ok(chain);
        }
        if u32::from(desc.next) >= queue_num {
            return Err(BlkError::MalformedQueue);
        }
        index = desc.next;
    }
}

impl VirtioBlk {
    /// Process every request the driver has placed in the available ring,
    /// writing completions to the used ring in `mem`. Returns how many
    /// requests completed. Raises the used-ring interrupt unless the
    /// driver set `VRING_AVAIL_F_NO_INTERRUPT`.
    ///
    /// A malformed chain sets the `FAILED` status bit and returns an
    /// error; request-level failures (bad sector, unsupported type) are
    /// reported through the request's status byte as usual.
    pub fn process_queue(&mut self, mem: &mut [u8]) -> Result<usize, BlkError> {
        self.notify_pending = false;
        if !self.queue_ready || self.queue_num == 0 {
            return Ok(0);
        }
        let avail_flags = read_u16(mem, self.queue_avail)?;
        let avail_idx = read_u16(mem, self.queue_avail + 2)?;
        let mut completed = 0;
        while self.last_avail_idx != avail_idx {
            let slot = u64::from(self.last_avail_idx % self.queue_num as u16);
            let head = read_u16(mem, self.queue_avail + 4 + slot * 2)?;
            let used_len = match self.execute_chain(mem, head) {
                Ok(len) => len,
                Err(err) => {
                    self.status |= status::FAILED;
                    return Err(err);
                }
            };
            let used_idx = read_u16(mem, self.queue_used + 2)?;
            let used_slot = u64::from(used_idx % self.queue_num as u16);
            let entry = self.queue_used + 4 + used_slot * 8;
            write_u32(mem, entry, u32::from(head))?;
            write_u32(mem, entry + 4, used_len)?;
            write_u16(mem, self.queue_used + 2, used_idx.wrapping_add(1))?;
            self.last_avail_idx = self.last_avail_idx.wrapping_add(1);
            completed += 1;
        }
        if completed > 0 && avail_flags & 1 == 0 {
            self.interrupt_status |= INTERRUPT_USED_RING;
        }
        Ok(completed)
    }

    fn execute_chain(&mut self, mem: &mut [u8], head: u16) -> Result<u32, BlkError> {
        let chain = collect_chain(mem, self.queue_desc, head, self.queue_num)?;
        if chain.len() < 2 {
            return Err(BlkError::MalformedQueue);
        }
        let (header, rest) = chain.split_first().unwrap();
        let (status_desc, data_descs) = rest.split_last().unwrap();
        if header.len < 16 || header.is_writable() {
            return Err(BlkError::MalformedQueue);
        }
        if status_desc.len < 1 || !status_desc.is_writable() {
            return Err(BlkError::MalformedQueue);
        }
        let header_bytes = guest_slice(mem, header.addr, 16)?;
        let req_type = u32::from_le_bytes(header_bytes[0..4].try_into().unwrap());
        let sector = u64::from_le_bytes(header_bytes[8..16].try_into().unwrap());

        // Gather the data buffers. Direction must match the request:
        // device-writable for reads, device-readable for writes.
        let mut data = Vec::new();
        for desc in data_descs {
            match req_type {
                REQ_IN if !desc.is_writable() => return Err(BlkError::MalformedQueue),
                REQ_OUT if desc.is_writable() => return Err(BlkError::MalformedQueue),
                _ => {}
            }
            data.extend_from_slice(guest_slice(mem, desc.addr, desc.len as usize)?);
        }

        let status_byte = self.process_request(req_type, sector, &mut data);

        let mut written = 0u32;
        if req_type == REQ_IN && status_byte == STATUS_OK {
            let mut offset = 0;
            for desc in data_descs {
                let len = desc.len as usize;
                guest_slice_mut(mem, desc.addr, len)?.copy_from_slice(&data[offset..offset + len]);
                offset += len;
                written += desc.len;
            }
        }
        guest_slice_mut(mem, status_desc.addr, 1)?[0] = status_byte;
        Ok(written + 1)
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

    #[test]
    fn identity_registers_match_virtio_mmio() {
        let disk = VirtioBlk::new_sectors(8);
        assert_eq!(disk.read_reg(reg::MAGIC_VALUE), MAGIC_VALUE);
        assert_eq!(disk.read_reg(reg::VERSION), 2);
        assert_eq!(disk.read_reg(reg::DEVICE_ID), DEVICE_ID_BLOCK);
        assert_eq!(disk.read_reg(reg::VENDOR_ID), VENDOR_ID);
        assert_eq!(disk.read_reg(0x1f0), 0);
        assert_eq!(disk.read_mmio(MMIO_BASE), MAGIC_VALUE);
        assert_eq!(disk.read_mmio(MMIO_BASE - 4), 0);
        assert_eq!(disk.read_mmio(MMIO_BASE + MMIO_SIZE), 0);
    }

    #[test]
    fn config_space_reports_capacity_and_blk_size() {
        let disk = VirtioBlk::new_sectors(8);
        assert_eq!(disk.read_reg(reg::CONFIG), 8);
        assert_eq!(disk.read_reg(reg::CONFIG + 4), 0);
        assert_eq!(disk.read_reg(reg::CONFIG + 20), SECTOR_SIZE as u32);
    }

    #[test]
    fn offered_features_include_flush_and_blk_size() {
        let mut disk = VirtioBlk::new_sectors(1);
        assert_eq!(disk.device_features() & FEATURE_FLUSH, FEATURE_FLUSH);
        assert_eq!(disk.device_features() & FEATURE_RO, 0);
        disk.set_read_only(true);
        assert_eq!(disk.device_features() & FEATURE_RO, FEATURE_RO);
        assert_eq!(
            disk.read_reg(reg::DEVICE_FEATURES) as u64,
            disk.device_features()
        );
    }

    #[test]
    fn driver_handshake_and_feature_negotiation() {
        let mut disk = VirtioBlk::new_sectors(4);
        disk.write_reg(reg::STATUS, u32::from(status::ACKNOWLEDGE));
        disk.write_reg(reg::STATUS, u32::from(status::DRIVER));
        disk.write_reg(reg::DRIVER_FEATURES, FEATURE_FLUSH as u32);
        assert_eq!(disk.driver_features(), FEATURE_FLUSH);
        disk.write_reg(reg::STATUS, u32::from(status::FEATURES_OK));
        assert_eq!(disk.status() & status::FEATURES_OK, status::FEATURES_OK);
        disk.write_reg(reg::STATUS, u32::from(status::DRIVER_OK));
        assert!(disk.is_driver_ok());
        // Writing 0 to Status resets the device but keeps the disk.
        disk.write_reg(reg::STATUS, 0);
        assert_eq!(disk.status(), 0);
        assert_eq!(disk.driver_features(), 0);
        assert_eq!(disk.capacity_sectors(), 4);
    }

    #[test]
    fn unoffered_feature_clears_features_ok() {
        let mut disk = VirtioBlk::new_sectors(1);
        disk.write_reg(reg::DRIVER_FEATURES, 1); // SIZE_MAX, not offered
        disk.write_reg(reg::STATUS, u32::from(status::FEATURES_OK));
        assert_eq!(disk.status() & status::FEATURES_OK, 0);
    }

    #[test]
    fn feature_selector_reads_high_word() {
        let disk = VirtioBlk::new_sectors(1);
        let mut disk = disk;
        disk.write_reg(reg::DEVICE_FEATURES_SEL, 1);
        assert_eq!(disk.read_reg(reg::DEVICE_FEATURES), 0);
        disk.write_reg(reg::DEVICE_FEATURES_SEL, 9);
        assert_eq!(disk.read_reg(reg::DEVICE_FEATURES), 0);
    }

    #[test]
    fn queue_configuration_registers() {
        let mut disk = VirtioBlk::new_sectors(1);
        assert_eq!(disk.read_reg(reg::QUEUE_NUM_MAX), QUEUE_NUM_MAX);
        disk.write_reg(reg::QUEUE_SEL, 1);
        assert_eq!(disk.read_reg(reg::QUEUE_NUM_MAX), 0);
        disk.write_reg(reg::QUEUE_NUM, 8);
        assert_eq!(disk.queue_num(), 0, "only queue 0 exists");
        disk.write_reg(reg::QUEUE_SEL, 0);
        disk.write_reg(reg::QUEUE_NUM, 10_000);
        assert_eq!(disk.queue_num(), QUEUE_NUM_MAX);
        disk.write_reg(reg::QUEUE_DESC_LOW, 0x1000);
        disk.write_reg(reg::QUEUE_DESC_HIGH, 0x2);
        disk.write_reg(reg::QUEUE_READY, 1);
        assert!(disk.queue_ready());
        assert_eq!(disk.read_reg(reg::QUEUE_READY), 1);
        disk.write_reg(reg::QUEUE_NOTIFY, 0);
        assert!(disk.notify_pending());
    }

    #[test]
    fn interrupt_ack_clears_only_acked_bits() {
        let mut disk = VirtioBlk::new_sectors(1);
        disk.interrupt_status = INTERRUPT_USED_RING | INTERRUPT_CONFIG;
        disk.write_reg(reg::INTERRUPT_ACK, INTERRUPT_USED_RING);
        assert_eq!(disk.interrupt_status(), INTERRUPT_CONFIG);
        assert_eq!(disk.read_reg(reg::INTERRUPT_STATUS), INTERRUPT_CONFIG);
    }

    #[test]
    fn process_request_read_write_flush() {
        let mut disk = VirtioBlk::new_sectors(4);
        let mut data = vec![0xA5; SECTOR_SIZE];
        assert_eq!(disk.process_request(REQ_OUT, 3, &mut data), STATUS_OK);
        let mut buf = vec![0; SECTOR_SIZE];
        assert_eq!(disk.process_request(REQ_IN, 3, &mut buf), STATUS_OK);
        assert_eq!(buf, data);
        assert_eq!(disk.process_request(REQ_FLUSH, 0, &mut []), STATUS_OK);
        assert_eq!(
            (disk.read_count(), disk.write_count(), disk.flush_count()),
            (1, 1, 1)
        );
    }

    #[test]
    fn process_request_errors_map_to_status_bytes() {
        let mut disk = VirtioBlk::new_sectors(2);
        let mut buf = vec![0; SECTOR_SIZE];
        assert_eq!(disk.process_request(REQ_IN, 2, &mut buf), STATUS_IOERR);
        assert_eq!(disk.process_request(REQ_OUT, 99, &mut buf), STATUS_IOERR);
        assert_eq!(disk.process_request(REQ_GET_ID, 0, &mut buf), STATUS_UNSUPP);
        assert_eq!(disk.process_request(1234, 0, &mut buf), STATUS_UNSUPP);
        disk.set_read_only(true);
        assert_eq!(disk.process_request(REQ_OUT, 0, &mut buf), STATUS_IOERR);
        assert_eq!(disk.process_request(REQ_IN, 0, &mut buf), STATUS_OK);
    }

    fn put_desc(mem: &mut [u8], table: usize, index: usize, desc: Descriptor) {
        let base = table + index * 16;
        mem[base..base + 8].copy_from_slice(&desc.addr.to_le_bytes());
        mem[base + 8..base + 12].copy_from_slice(&desc.len.to_le_bytes());
        mem[base + 12..base + 14].copy_from_slice(&desc.flags.to_le_bytes());
        mem[base + 14..base + 16].copy_from_slice(&desc.next.to_le_bytes());
    }

    #[test]
    fn descriptor_chain_is_followed_in_order() {
        let mut mem = vec![0; 4096];
        put_desc(
            &mut mem,
            0,
            0,
            Descriptor {
                addr: 0x800,
                len: 16,
                flags: DESC_F_NEXT,
                next: 2,
            },
        );
        put_desc(
            &mut mem,
            0,
            2,
            Descriptor {
                addr: 0x900,
                len: 512,
                flags: DESC_F_NEXT | DESC_F_WRITE,
                next: 1,
            },
        );
        put_desc(
            &mut mem,
            0,
            1,
            Descriptor {
                addr: 0xa00,
                len: 1,
                flags: DESC_F_WRITE,
                next: 0,
            },
        );
        let chain = collect_chain(&mem, 0, 0, 8).unwrap();
        assert_eq!(chain.len(), 3);
        assert_eq!(chain[1].addr, 0x900);
        assert!(chain[1].is_writable());
        assert!(!chain[0].is_writable());
    }

    #[test]
    fn malformed_chains_are_rejected() {
        let mut mem = vec![0; 4096];
        // Loop back to itself.
        put_desc(
            &mut mem,
            0,
            0,
            Descriptor {
                addr: 0,
                len: 1,
                flags: DESC_F_NEXT,
                next: 0,
            },
        );
        assert_eq!(collect_chain(&mem, 0, 0, 4), Err(BlkError::MalformedQueue));
        // Next index past the queue size.
        put_desc(
            &mut mem,
            0,
            0,
            Descriptor {
                addr: 0,
                len: 1,
                flags: DESC_F_NEXT,
                next: 9,
            },
        );
        assert_eq!(collect_chain(&mem, 0, 0, 4), Err(BlkError::MalformedQueue));
        // Head past the queue size, and indirect descriptors.
        assert_eq!(collect_chain(&mem, 0, 4, 4), Err(BlkError::MalformedQueue));
        put_desc(
            &mut mem,
            0,
            0,
            Descriptor {
                addr: 0,
                len: 1,
                flags: DESC_F_INDIRECT,
                next: 0,
            },
        );
        assert_eq!(collect_chain(&mem, 0, 0, 4), Err(BlkError::MalformedQueue));
        // Table outside guest memory.
        assert_eq!(
            collect_chain(&mem, 0x1_0000, 0, 4),
            Err(BlkError::GuestMemoryOutOfBounds)
        );
    }

    /// Guest memory layout for queue tests: descriptor table at 0x000,
    /// avail ring at 0x400, used ring at 0x800, header at 0xc00,
    /// data buffer at 0x1000, status byte at 0x1400.
    fn queue_disk(mem: &mut [u8]) -> VirtioBlk {
        let mut disk = VirtioBlk::new_sectors(8);
        disk.write_reg(reg::QUEUE_NUM, 8);
        disk.write_reg(reg::QUEUE_DESC_LOW, 0x000);
        disk.write_reg(reg::QUEUE_AVAIL_LOW, 0x400);
        disk.write_reg(reg::QUEUE_USED_LOW, 0x800);
        disk.write_reg(reg::QUEUE_READY, 1);
        put_desc(
            mem,
            0,
            0,
            Descriptor {
                addr: 0xc00,
                len: 16,
                flags: DESC_F_NEXT,
                next: 1,
            },
        );
        put_desc(
            mem,
            0,
            1,
            Descriptor {
                addr: 0x1000,
                len: SECTOR_SIZE as u32,
                flags: DESC_F_NEXT | DESC_F_WRITE,
                next: 2,
            },
        );
        put_desc(
            mem,
            0,
            2,
            Descriptor {
                addr: 0x1400,
                len: 1,
                flags: DESC_F_WRITE,
                next: 0,
            },
        );
        disk
    }

    fn submit(mem: &mut [u8], req_type: u32, sector: u64) {
        mem[0xc00..0xc04].copy_from_slice(&req_type.to_le_bytes());
        mem[0xc08..0xc10].copy_from_slice(&sector.to_le_bytes());
        mem[0x404..0x406].copy_from_slice(&0u16.to_le_bytes()); // avail ring[0] = head 0
        mem[0x402..0x404].copy_from_slice(&1u16.to_le_bytes()); // avail idx = 1
    }

    #[test]
    fn queue_read_request_fills_data_status_and_used_ring() {
        let mut mem = vec![0; 8192];
        let mut disk = queue_disk(&mut mem);
        disk.write_sectors(5, &[0x77; SECTOR_SIZE]).unwrap();
        submit(&mut mem, REQ_IN, 5);
        assert_eq!(disk.process_queue(&mut mem).unwrap(), 1);
        assert!(mem[0x1000..0x1000 + SECTOR_SIZE].iter().all(|&b| b == 0x77));
        assert_eq!(mem[0x1400], STATUS_OK);
        // Used ring: idx 1, entry id 0, len = sector + status byte.
        assert_eq!(u16::from_le_bytes([mem[0x802], mem[0x803]]), 1);
        assert_eq!(u32::from_le_bytes(mem[0x804..0x808].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_le_bytes(mem[0x808..0x80c].try_into().unwrap()),
            SECTOR_SIZE as u32 + 1
        );
        assert_eq!(
            disk.interrupt_status() & INTERRUPT_USED_RING,
            INTERRUPT_USED_RING
        );
        // Nothing new: a second pass completes zero requests.
        assert_eq!(disk.process_queue(&mut mem).unwrap(), 0);
    }

    #[test]
    fn queue_write_request_lands_on_disk() {
        let mut mem = vec![0; 8192];
        let mut disk = queue_disk(&mut mem);
        // Data descriptor is device-readable for writes.
        put_desc(
            &mut mem,
            0,
            1,
            Descriptor {
                addr: 0x1000,
                len: SECTOR_SIZE as u32,
                flags: DESC_F_NEXT,
                next: 2,
            },
        );
        mem[0x1000..0x1000 + SECTOR_SIZE].fill(0x3C);
        submit(&mut mem, REQ_OUT, 6);
        assert_eq!(disk.process_queue(&mut mem).unwrap(), 1);
        assert_eq!(mem[0x1400], STATUS_OK);
        let mut buf = [0; SECTOR_SIZE];
        disk.read_sectors(6, &mut buf).unwrap();
        assert_eq!(buf, [0x3C; SECTOR_SIZE]);
        assert_eq!(disk.write_count(), 1);
        // Used length for a write is just the status byte.
        assert_eq!(u32::from_le_bytes(mem[0x808..0x80c].try_into().unwrap()), 1);
    }

    #[test]
    fn queue_flush_and_error_status_bytes() {
        let mut mem = vec![0; 8192];
        let mut disk = queue_disk(&mut mem);
        // Flush: header chained straight to the status descriptor.
        put_desc(
            &mut mem,
            0,
            0,
            Descriptor {
                addr: 0xc00,
                len: 16,
                flags: DESC_F_NEXT,
                next: 2,
            },
        );
        submit(&mut mem, REQ_FLUSH, 0);
        assert_eq!(disk.process_queue(&mut mem).unwrap(), 1);
        assert_eq!(mem[0x1400], STATUS_OK);
        assert_eq!(disk.flush_count(), 1);

        // Out-of-range read reports IOERR in the status byte, still
        // completes in the used ring, and writes no data.
        let mut mem = vec![0; 8192];
        let mut disk = queue_disk(&mut mem);
        mem[0x1000] = 0xEE;
        submit(&mut mem, REQ_IN, 8);
        assert_eq!(disk.process_queue(&mut mem).unwrap(), 1);
        assert_eq!(mem[0x1400], STATUS_IOERR);
        assert_eq!(mem[0x1000], 0xEE);
    }

    #[test]
    fn queue_no_interrupt_flag_and_malformed_chain() {
        let mut mem = vec![0; 8192];
        let mut disk = queue_disk(&mut mem);
        mem[0x400..0x402].copy_from_slice(&1u16.to_le_bytes()); // NO_INTERRUPT
        submit(&mut mem, REQ_IN, 0);
        assert_eq!(disk.process_queue(&mut mem).unwrap(), 1);
        assert_eq!(disk.interrupt_status(), 0);

        // A chain whose status descriptor is not writable is malformed:
        // the device flags FAILED instead of completing the request.
        let mut mem = vec![0; 8192];
        let mut disk = queue_disk(&mut mem);
        put_desc(
            &mut mem,
            0,
            2,
            Descriptor {
                addr: 0x1400,
                len: 1,
                flags: 0,
                next: 0,
            },
        );
        submit(&mut mem, REQ_IN, 0);
        assert_eq!(disk.process_queue(&mut mem), Err(BlkError::MalformedQueue));
        assert_eq!(disk.status() & status::FAILED, status::FAILED);
    }

    #[test]
    fn queue_scatters_read_across_data_descriptors() {
        let mut mem = vec![0; 16384];
        let mut disk = queue_disk(&mut mem);
        // Two half-sector data buffers at 0x1000 and 0x2000.
        put_desc(
            &mut mem,
            0,
            1,
            Descriptor {
                addr: 0x1000,
                len: 256,
                flags: DESC_F_NEXT | DESC_F_WRITE,
                next: 3,
            },
        );
        put_desc(
            &mut mem,
            0,
            3,
            Descriptor {
                addr: 0x2000,
                len: 256,
                flags: DESC_F_NEXT | DESC_F_WRITE,
                next: 2,
            },
        );
        let mut sector = [0u8; SECTOR_SIZE];
        sector[..256].fill(0x11);
        sector[256..].fill(0x22);
        disk.write_sectors(1, &sector).unwrap();
        submit(&mut mem, REQ_IN, 1);
        assert_eq!(disk.process_queue(&mut mem).unwrap(), 1);
        assert!(mem[0x1000..0x1100].iter().all(|&b| b == 0x11));
        assert!(mem[0x2000..0x2100].iter().all(|&b| b == 0x22));
        assert_eq!(mem[0x1400], STATUS_OK);
    }
}
