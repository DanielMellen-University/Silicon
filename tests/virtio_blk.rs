//! Guest-style integration test: a minimal virtio-mmio driver brings the
//! block device up through its registers, then writes and reads sectors
//! through the virtqueue exactly as kernel code would.

use silicon::virtio_blk::{
    DESC_F_NEXT, DESC_F_WRITE, DEVICE_ID_BLOCK, FEATURE_FLUSH, INTERRUPT_USED_RING, MAGIC_VALUE,
    MMIO_BASE, REQ_IN, REQ_OUT, SECTOR_SIZE, STATUS_OK, VirtioBlk, reg, status,
};

const DESC_TABLE: u64 = 0x0000;
const AVAIL_RING: u64 = 0x0400;
const USED_RING: u64 = 0x0800;
const HEADER: u64 = 0x0c00;
const DATA: u64 = 0x1000;
const STATUS_BYTE: u64 = 0x1400;
const QUEUE_NUM: u32 = 8;

fn put_desc(mem: &mut [u8], index: u64, addr: u64, len: u32, flags: u16, next: u16) {
    let base = (DESC_TABLE + index * 16) as usize;
    mem[base..base + 8].copy_from_slice(&addr.to_le_bytes());
    mem[base + 8..base + 12].copy_from_slice(&len.to_le_bytes());
    mem[base + 12..base + 14].copy_from_slice(&flags.to_le_bytes());
    mem[base + 14..base + 16].copy_from_slice(&next.to_le_bytes());
}

/// Bring the device up like a driver: reset, acknowledge, negotiate
/// features, set up queue 0, and mark DRIVER_OK.
fn bring_up(disk: &mut VirtioBlk) {
    assert_eq!(disk.read_mmio(MMIO_BASE + reg::MAGIC_VALUE), MAGIC_VALUE);
    assert_eq!(disk.read_mmio(MMIO_BASE + reg::DEVICE_ID), DEVICE_ID_BLOCK);
    disk.write_mmio(MMIO_BASE + reg::STATUS, 0);
    disk.write_mmio(MMIO_BASE + reg::STATUS, u32::from(status::ACKNOWLEDGE));
    disk.write_mmio(MMIO_BASE + reg::STATUS, u32::from(status::DRIVER));
    let offered = disk.read_mmio(MMIO_BASE + reg::DEVICE_FEATURES);
    disk.write_mmio(
        MMIO_BASE + reg::DRIVER_FEATURES,
        offered & FEATURE_FLUSH as u32,
    );
    disk.write_mmio(MMIO_BASE + reg::STATUS, u32::from(status::FEATURES_OK));
    assert_ne!(
        disk.read_mmio(MMIO_BASE + reg::STATUS) & u32::from(status::FEATURES_OK),
        0
    );
    disk.write_mmio(MMIO_BASE + reg::QUEUE_SEL, 0);
    assert!(disk.read_mmio(MMIO_BASE + reg::QUEUE_NUM_MAX) >= QUEUE_NUM);
    disk.write_mmio(MMIO_BASE + reg::QUEUE_NUM, QUEUE_NUM);
    disk.write_mmio(MMIO_BASE + reg::QUEUE_DESC_LOW, DESC_TABLE as u32);
    disk.write_mmio(MMIO_BASE + reg::QUEUE_AVAIL_LOW, AVAIL_RING as u32);
    disk.write_mmio(MMIO_BASE + reg::QUEUE_USED_LOW, USED_RING as u32);
    disk.write_mmio(MMIO_BASE + reg::QUEUE_READY, 1);
    disk.write_mmio(MMIO_BASE + reg::STATUS, u32::from(status::DRIVER_OK));
    assert!(disk.is_driver_ok());
}

/// Submit one request as descriptor chain 0 -> 1 -> 2 and run the device.
fn submit(disk: &mut VirtioBlk, mem: &mut [u8], req_type: u32, sector: u64, avail_idx: u16) {
    let data_flags = if req_type == REQ_IN {
        DESC_F_NEXT | DESC_F_WRITE
    } else {
        DESC_F_NEXT
    };
    put_desc(mem, 0, HEADER, 16, DESC_F_NEXT, 1);
    put_desc(mem, 1, DATA, SECTOR_SIZE as u32, data_flags, 2);
    put_desc(mem, 2, STATUS_BYTE, 1, DESC_F_WRITE, 0);
    mem[HEADER as usize..HEADER as usize + 4].copy_from_slice(&req_type.to_le_bytes());
    mem[HEADER as usize + 8..HEADER as usize + 16].copy_from_slice(&sector.to_le_bytes());
    let slot = (AVAIL_RING + 4 + u64::from(avail_idx % QUEUE_NUM as u16) * 2) as usize;
    mem[slot..slot + 2].copy_from_slice(&0u16.to_le_bytes());
    mem[AVAIL_RING as usize + 2..AVAIL_RING as usize + 4]
        .copy_from_slice(&(avail_idx + 1).to_le_bytes());
    disk.write_mmio(MMIO_BASE + reg::QUEUE_NOTIFY, 0);
    assert!(disk.notify_pending());
    assert_eq!(disk.process_queue(mem).unwrap(), 1);
    assert_eq!(mem[STATUS_BYTE as usize], STATUS_OK);
    assert_eq!(
        disk.read_mmio(MMIO_BASE + reg::INTERRUPT_STATUS) & INTERRUPT_USED_RING,
        INTERRUPT_USED_RING
    );
    disk.write_mmio(MMIO_BASE + reg::INTERRUPT_ACK, INTERRUPT_USED_RING);
    assert_eq!(disk.interrupt_status(), 0);
}

#[test]
fn guest_writes_then_reads_a_sector() {
    let mut disk = VirtioBlk::new_sectors(16);
    let mut mem = vec![0; 8192];
    bring_up(&mut disk);
    assert_eq!(disk.read_mmio(MMIO_BASE + reg::CONFIG), 16);

    mem[DATA as usize..DATA as usize + SECTOR_SIZE].fill(0xC3);
    submit(&mut disk, &mut mem, REQ_OUT, 9, 0);

    mem[DATA as usize..DATA as usize + SECTOR_SIZE].fill(0);
    submit(&mut disk, &mut mem, REQ_IN, 9, 1);
    assert!(
        mem[DATA as usize..DATA as usize + SECTOR_SIZE]
            .iter()
            .all(|&b| b == 0xC3)
    );
    assert_eq!(disk.write_count(), 1);
    assert_eq!(disk.read_count(), 1);
}

#[test]
fn guest_reads_preloaded_image() {
    let mut image = vec![0; 4 * SECTOR_SIZE];
    image[2 * SECTOR_SIZE] = 0x42;
    let mut disk = VirtioBlk::from_image(image);
    let mut mem = vec![0; 8192];
    bring_up(&mut disk);
    submit(&mut disk, &mut mem, REQ_IN, 2, 0);
    assert_eq!(mem[DATA as usize], 0x42);
}
