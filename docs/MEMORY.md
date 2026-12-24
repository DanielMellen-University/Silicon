# Sv39 paging

Writing `satp` with MODE 8 turns on Sv39 for supervisor and user code, and
for machine-mode loads and stores while `mstatus.MPRV` is set. Every fetch,
load and store then walks the three-level page table, so 4 KiB pages,
2 MiB megapages and 1 GiB gigapages all work. Addresses must be canonical
(bits 63 to 39 copy bit 38). The walk checks the R, W, X and U bits,
`mstatus.SUM` and `mstatus.MXR`, and rejects malformed entries and
misaligned superpages. A refused access raises an instruction (12), load
(13) or store (15) page fault with the virtual address in `mtval` or
`stval`, and `medeleg` can send page faults to the supervisor handler.

The hart sets the accessed and dirty bits in the leaf entry itself rather
than faulting when they are clear. There is no TLB: each access reads the
tables from RAM, so `sfence.vma` only checks privilege (it is illegal in
user mode, and in supervisor mode when `mstatus.TVM` is set). ASIDs are
stored but have no effect. Only Bare and Sv39 modes are accepted.

## Devices

The CPU decodes these physical addresses to devices instead of RAM, using
the QEMU `virt` layout:

| Device | Base | PLIC source | Access |
| --- | --- | --- | --- |
| CLINT | `0x0200_0000` | none | 32 and 64 bit |
| PLIC | `0x0c00_0000` | none | 32 bit |
| UART (16550) | `0x1000_0000` | 10 | 8 bit |
| Virtio block disk | `0x1000_1000` | 1 | 32 bit |

The disk is optional: attach one with `Cpu::with_disk`. When the guest
writes `QueueNotify`, the device runs its virtqueue against guest RAM.
`mtime` ticks once per retired instruction.
