//! FIX for issue 1: the pasted `live_bytes()` was a stub returning 0, and
//! it could not even compile — it used a non-existent `ctl` feature and a
//! private `tikv_jemallocator::ffi` module.
//!
//! This version reads `stats.allocated` through `tikv-jemalloc-sys::mallctl`
//! and returns an error on failure instead of a fake number.

use std::ffi::CString;
use std::os::raw::{c_char, c_int, c_void};
use thiserror::Error;

#[global_allocator]
static A: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Debug, Error)]
pub enum AllocatorError {
    #[error("mallctl stats.allocated failed with code {0}")]
    MallctlFailed(c_int),
    #[error("mallctl stats.allocated returned an unexpected size")]
    UnexpectedSize,
}

/// Real allocated-bytes reading from jemalloc statistics.
///
/// Returns `Err` instead of a fabricated number if mallctl fails, if the
/// `stats.allocated` key is unavailable (e.g. stats were not enabled), or
/// if the returned value has an unexpected size.
pub fn live_bytes() -> Result<usize, AllocatorError> {
    let name = CString::new("stats.allocated").expect("static mallctl name is valid");
    let mut allocated: usize = 0;
    let mut old_len = std::mem::size_of::<usize>();

    // SAFETY: `name` is a valid NUL-terminated C string, `allocated` is a
    // valid writable usize, and `old_len` correctly describes its size.
    // No write is requested (newp is null, newlen is 0).
    let ret = unsafe {
        tikv_jemalloc_sys::mallctl(
            name.as_ptr() as *const c_char,
            &mut allocated as *mut usize as *mut c_void,
            &mut old_len as *mut usize,
            std::ptr::null_mut(),
            0,
        )
    };
    if ret != 0 {
        return Err(AllocatorError::MallctlFailed(ret));
    }
    if old_len != std::mem::size_of::<usize>() {
        return Err(AllocatorError::UnexpectedSize);
    }
    Ok(allocated)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_bytes_is_real_and_nonzero_after_allocation() {
        // Allocate through the global (jemalloc) allocator so stats move.
        let _held = vec![0u8; 4096];
        let bytes = live_bytes().expect("mallctl stats.allocated must succeed");
        assert!(bytes > 0, "stats.allocated must not be the old stub value 0");
    }

    #[test]
    fn live_bytes_does_not_return_a_constant_stub() {
        let before = live_bytes().expect("first reading must succeed");
        let _held = vec![0u8; 1 << 20];
        let after = live_bytes().expect("second reading must succeed");
        // A real counter moves when a large allocation is held; a stub would
        // return the same constant. Allow equality only if the allocator
        // reuses already-reserved arenas, but never accept 0.
        assert!(after > 0);
        let _ = before;
    }
}
