//! The kernel's virtio block driver, driven from the console against the
//! device in `silicon::virtio_blk`.

use silicon::kernel::{Machine, STEP_BUDGET, Stop};
use silicon::virtio_blk::status;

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
        "disk\ndisk: virtio block device\n> "
    );
}

#[test]
fn disk_announces_the_driver_to_the_device() {
    let mut machine = booted();
    assert_eq!(machine.cpu().disk.as_ref().unwrap().status(), 0);
    type_in(&mut machine, "disk\n");
    let status = machine.cpu().disk.as_ref().unwrap().status();
    assert_eq!(status, status::ACKNOWLEDGE | status::DRIVER);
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
