//! The kernel's virtio block driver, driven from the console against the
//! device in `silicon::virtio_blk`.

use silicon::kernel::{DEMO_GREETING, Machine, STEP_BUDGET, Stop, demo_disk};
use silicon::virtio_blk::{FEATURE_BLK_SIZE, FEATURE_FLUSH, SECTOR_SIZE, VirtioBlk, status};

fn booted() -> Machine {
    let mut machine = Machine::boot();
    assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    machine.take_output();
    machine
}

/// Type bytes and return what the kernel printed until it next waits.
fn type_in(machine: &mut Machine, input: &str) -> String {
    machine.send(input);
    assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    machine.take_output()
}

#[test]
fn disk_finds_the_virtio_block_device() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "disk\n"),
        "disk\ndisk: virtio block device\nfeatures: 0x40\nsectors: 8\n> "
    );
}

#[test]
fn disk_announces_the_driver_to_the_device() {
    let mut machine = booted();
    assert_eq!(machine.cpu().disk.as_ref().unwrap().status(), 0);
    type_in(&mut machine, "disk\n");
    let status = machine.cpu().disk.as_ref().unwrap().status();
    assert_eq!(
        status & (status::ACKNOWLEDGE | status::DRIVER),
        status::ACKNOWLEDGE | status::DRIVER
    );
}

#[test]
fn disk_accepts_only_the_block_size_feature_and_keeps_features_ok() {
    let mut machine = booted();
    type_in(&mut machine, "disk\n");
    let disk = machine.cpu().disk.as_ref().unwrap();
    assert_eq!(disk.driver_features(), FEATURE_BLK_SIZE);
    assert_ne!(
        disk.device_features() & FEATURE_FLUSH,
        0,
        "offered, not taken"
    );
    assert!(disk.status() & status::FEATURES_OK != 0);
}

#[test]
fn disk_sets_up_one_queue_in_its_dma_page_and_goes_live() {
    let mut machine = booted();
    type_in(&mut machine, "disk\n");
    let disk = machine.cpu().disk.as_ref().unwrap();
    assert!(disk.is_driver_ok() && disk.queue_ready());
    assert_eq!(disk.queue_num(), 8);
    assert_eq!(
        disk.status(),
        status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK
    );
}

#[test]
fn disk_reports_the_capacity_of_whatever_image_is_attached() {
    for sectors in [1, 3, 100, 70_000] {
        let mut machine = Machine::boot_with_disk(VirtioBlk::new_sectors(sectors));
        assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
        machine.take_output();
        let output = type_in(&mut machine, "disk\n");
        assert!(
            output.ends_with(&format!("\nsectors: {sectors}\n> ")),
            "{output}"
        );
    }
}

#[test]
fn the_device_is_set_up_once_and_later_commands_reuse_it() {
    let mut machine = booted();
    assert!(!machine.disk_ready());
    let first = type_in(&mut machine, "disk\n");
    assert!(machine.disk_ready());
    let status = machine.cpu().disk.as_ref().unwrap().status();
    assert_eq!(type_in(&mut machine, "disk\n"), first);
    assert_eq!(machine.cpu().disk.as_ref().unwrap().status(), status);
}

/// The sector buffer the driver filled, straight from guest RAM.
fn buffer(machine: &Machine) -> Vec<u8> {
    let address = machine.program().label("disk_dma").unwrap() + 1024;
    machine
        .cpu()
        .memory
        .read(address, SECTOR_SIZE)
        .unwrap()
        .to_vec()
}

/// The bytes a `read` printed, parsed back from its hex lines.
fn dumped(output: &str, sector: usize) -> Vec<u8> {
    let body = output
        .split_once(&format!("sector {sector}:\n"))
        .unwrap_or_else(|| panic!("{output:?}"))
        .1
        .strip_suffix("> ")
        .unwrap();
    let mut bytes = Vec::new();
    for (index, line) in body.lines().enumerate() {
        let (offset, hex) = line.split_once(": ").unwrap_or_else(|| panic!("{line:?}"));
        assert_eq!(
            usize::from_str_radix(offset, 16).unwrap(),
            index * 16,
            "{line}"
        );
        assert_eq!(offset.len(), 4);
        let (hex, text) = hex.split_once(" |").unwrap_or_else(|| panic!("{line:?}"));
        let chunk: Vec<u8> = hex
            .split(' ')
            .map(|b| u8::from_str_radix(b, 16).unwrap())
            .collect();
        assert_eq!(chunk.len(), 16, "{line}");
        let shown: String = chunk
            .iter()
            .map(|&b| {
                if (b' '..127).contains(&b) {
                    b as char
                } else {
                    '.'
                }
            })
            .collect();
        assert_eq!(text, format!("{shown}|"), "{line}");
        bytes.extend(chunk);
    }
    bytes
}

#[test]
fn read_pulls_a_sector_through_the_virtqueue() {
    let mut machine = booted();
    let output = type_in(&mut machine, "read 0\n");
    assert!(
        output.starts_with("read 0\nsector 0:\n0000: 53 69 6c 69 63 6f 6e 20"),
        "{output}"
    );
    assert!(output.contains(" |Silicon demo dis|\n"), "{output}");
    assert_eq!(dumped(&output, 0), &demo_disk().image()[..SECTOR_SIZE]);
    let disk = machine.cpu().disk.as_ref().unwrap();
    assert_eq!(disk.read_count(), 1);
    assert_eq!(disk.interrupt_status(), 0, "the driver acknowledges it");
    assert_eq!(buffer(&machine), &demo_disk().image()[..SECTOR_SIZE]);
}

#[test]
fn read_follows_the_sector_number_through_every_sector_of_the_disk() {
    let mut machine = booted();
    let image = demo_disk().image().to_vec();
    for sector in [3, 1, 7, 0, 5, 5, 2, 6, 4] {
        let output = type_in(&mut machine, &format!("read {sector}\n"));
        assert_eq!(
            dumped(&output, sector),
            &image[sector * 512..(sector + 1) * 512]
        );
        assert_eq!(
            buffer(&machine),
            &image[sector * 512..(sector + 1) * 512],
            "sector {sector}"
        );
    }
    assert_eq!(machine.cpu().disk.as_ref().unwrap().read_count(), 9);
}

#[test]
fn cat_prints_the_greeting_sector_as_text() {
    let mut machine = booted();
    assert_eq!(
        type_in(&mut machine, "cat 0\n"),
        format!("cat 0\n{DEMO_GREETING}> ")
    );
    assert_eq!(type_in(&mut machine, "cat 6\n"), "cat 6\nsector 6\n> ");
}

#[test]
fn cat_shows_unprintable_bytes_as_dots_and_adds_a_missing_newline() {
    let mut image = vec![0; 1024];
    image[..10].copy_from_slice(b"ab\x01\x7f\xffcd\r z");
    image[512..515].copy_from_slice(b"end");
    let mut machine = Machine::boot_with_disk(VirtioBlk::from_image(image));
    machine.run(STEP_BUDGET);
    machine.take_output();
    assert_eq!(type_in(&mut machine, "cat 0\n"), "cat 0\nab...cd. z\n> ");
    assert_eq!(type_in(&mut machine, "cat 1\n"), "cat 1\nend\n> ");
}

#[test]
fn cat_and_read_share_the_argument_checks() {
    let mut machine = booted();
    assert_eq!(type_in(&mut machine, "cat\n"), "cat\nusage: cat N\n> ");
    assert_eq!(
        type_in(&mut machine, "cat 8\n"),
        "cat 8\nread: sector 8 is past the end, the disk has 8 sectors\n> "
    );
    assert_eq!(machine.cpu().disk.as_ref().unwrap().read_count(), 0);
}

#[test]
fn the_rings_wrap_around_after_many_reads() {
    let mut machine = booted();
    let image = demo_disk().image().to_vec();
    for round in 0..40_usize {
        let sector = (round * 3) % 8;
        let output = type_in(&mut machine, &format!("read {sector}\n"));
        assert_eq!(
            dumped(&output, sector),
            &image[sector * 512..(sector + 1) * 512],
            "round {round}"
        );
    }
    let disk = machine.cpu().disk.as_ref().unwrap();
    assert_eq!(disk.read_count(), 40);
    assert_eq!(disk.status() & status::FAILED, 0);
    assert_eq!(machine.disk_requests(), 40);
}

#[test]
fn read_wants_a_sector_number() {
    let mut machine = booted();
    for line in ["read", "read x", "read 3x", "read -1"] {
        assert_eq!(
            type_in(&mut machine, &format!("{line}\n")),
            format!("{line}\nusage: read N\n> "),
            "{line}"
        );
    }
    assert_eq!(machine.cpu().disk.as_ref().unwrap().read_count(), 0);
    assert!(type_in(&mut machine, "read 3 \n").contains("sector 3:\n"));
}

#[test]
fn read_refuses_sectors_past_the_end_without_asking_the_device() {
    let mut machine = booted();
    for sector in ["8", "9", "1000000", "18446744073709551615"] {
        let output = type_in(&mut machine, &format!("read {sector}\n"));
        assert_eq!(
            output,
            format!(
                "read {sector}\nread: sector {} is past the end, the disk has 8 sectors\n> ",
                sector.parse::<u64>().unwrap()
            )
        );
    }
    assert_eq!(machine.cpu().disk.as_ref().unwrap().read_count(), 0);
    assert!(type_in(&mut machine, "read 7\n").contains("sector 7:\n"));
}

#[test]
fn read_and_cat_fail_cleanly_with_no_device() {
    let mut machine = Machine::boot_without_disk();
    assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    machine.take_output();
    for command in ["read 0", "cat 0"] {
        let output = type_in(&mut machine, &format!("{command}\n"));
        assert!(output.contains("trap: load access fault"), "{output}");
        assert!(output.ends_with("read failed\n> "), "{output}");
    }
    assert!(!machine.disk_ready());
    assert_eq!(machine.disk_requests(), 0);
    assert_eq!(type_in(&mut machine, "echo ok\n"), "echo ok\nok\n> ");
}

#[test]
fn disk_reports_a_bus_with_no_device() {
    let mut machine = Machine::boot_without_disk();
    assert_eq!(machine.run(STEP_BUDGET), Stop::WaitingForInput);
    machine.take_output();
    let output = type_in(&mut machine, "disk\n");
    assert!(
        output.starts_with("disk\ntrap: load access fault"),
        "{output}"
    );
    assert!(
        output.ends_with("disk: no virtio block device\n> "),
        "{output}"
    );
}
