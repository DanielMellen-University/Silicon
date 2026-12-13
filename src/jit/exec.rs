//! Executable memory for translated blocks on x86-64 Linux.
//!
//! A buffer is mapped writable, filled, then switched to read and execute
//! before anything runs, so no page is ever writable and executable at
//! the same time. This is the only module that touches raw memory.

use std::ffi::c_void;

const PROT_READ: i32 = 1;
const PROT_WRITE: i32 = 2;
const PROT_EXEC: i32 = 4;
const MAP_PRIVATE: i32 = 0x02;
const MAP_ANONYMOUS: i32 = 0x20;
const MAP_FAILED: *mut c_void = !0 as *mut c_void;

unsafe extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: i32, flags: i32, fd: i32, off: i64)
    -> *mut c_void;
    fn mprotect(addr: *mut c_void, len: usize, prot: i32) -> i32;
    fn munmap(addr: *mut c_void, len: usize) -> i32;
}

/// Native entry of a block: `regs` points at the 32 guest registers and
/// `ctx` at the run's context, whose first word receives the next guest
/// PC. It returns how many guest instructions retired.
pub type BlockFn = unsafe extern "sysv64" fn(regs: *mut u64, ctx: *mut u64) -> u64;

/// Read-only, executable copy of some machine code, unmapped on drop.
#[derive(Debug)]
pub struct ExecBuffer {
    ptr: *mut c_void,
    len: usize,
}

impl ExecBuffer {
    /// Map `code` as executable memory. Returns `None` if the kernel
    /// refuses the mapping.
    pub fn new(code: &[u8]) -> Option<Self> {
        let len = code.len().max(1).next_multiple_of(4096);
        // SAFETY: an anonymous private mapping at no fixed address has no
        // preconditions; the result is checked before use.
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_PRIVATE | MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if ptr == MAP_FAILED {
            return None;
        }
        let buffer = Self { ptr, len };
        // SAFETY: the mapping is `len >= code.len()` bytes, writable, and
        // owned only by `buffer`.
        unsafe {
            std::ptr::copy_nonoverlapping(code.as_ptr(), ptr.cast::<u8>(), code.len());
            if mprotect(ptr, len, PROT_READ | PROT_EXEC) != 0 {
                return None;
            }
        }
        Some(buffer)
    }

    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping stays readable and unchanged until drop.
        unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
    }

    /// The buffer's start as a block entry point.
    ///
    /// # Safety
    ///
    /// The buffer must hold a complete function that follows the
    /// [`BlockFn`] contract.
    pub unsafe fn entry(&self) -> BlockFn {
        // SAFETY: the caller promises the bytes are a `BlockFn`, and the
        // mapping is executable for as long as `self` lives.
        unsafe { std::mem::transmute::<*mut c_void, BlockFn>(self.ptr) }
    }
}

impl Drop for ExecBuffer {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` are exactly what `mmap` returned.
        unsafe {
            munmap(self.ptr, self.len);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jit::x86::{Alu, Emitter, Reg};

    #[test]
    fn mapped_code_runs_and_reads_back_unchanged() {
        // regs[3] = regs[1] + regs[2]; *next_pc = 0x40; return 7
        let mut e = Emitter::new();
        e.load(Reg::Rax, Reg::Rdi, 8);
        e.load(Reg::Rcx, Reg::Rdi, 16);
        e.alu(Alu::Add, Reg::Rax, Reg::Rcx, true);
        e.store(Reg::Rdi, 24, Reg::Rax);
        e.mov_imm(Reg::Rax, 0x40);
        e.store(Reg::Rsi, 0, Reg::Rax);
        e.mov_imm(Reg::Rax, 7);
        e.ret();
        let code = e.into_code();
        let buffer = ExecBuffer::new(&code).unwrap();
        assert_eq!(&buffer.bytes()[..code.len()], code.as_slice());
        let mut regs = [0_u64, 40, 2, 0];
        let mut next = 0;
        let retired = unsafe { buffer.entry()(regs.as_mut_ptr(), &mut next) };
        assert_eq!((regs[3], next, retired), (42, 0x40, 7));
    }

    #[test]
    fn empty_code_still_maps_one_page() {
        assert_eq!(ExecBuffer::new(&[]).unwrap().bytes().len(), 4096);
    }
}
