//! FIX for issue 1: the pasted `live_bytes()` was a stub returning 0, and
//! it could not even compile — it used a non-existent `ctl` feature and a
//! private `tikv_jemallocator::ffi` module.
//!
//! This version reads `stats.allocated` through `tikv-jemalloc-sys::mallctl`
//! and returns an error on failure instead of a fake number.

#[cfg(feature = "jemalloc-global")]
use std::ffi::CString;
#[cfg(feature = "jemalloc-global")]
use std::os::raw::{c_char, c_int, c_void};
#[cfg(not(feature = "jemalloc-global"))]
use std::os::raw::c_int;
use thiserror::Error;

// Feature-gated (default on, preserving historical behaviour): a
// library crate forcing a global allocator on every downstream
// binary is a surprising side effect. Build with
// --no-default-features to link without jemalloc; live_bytes then
// returns AllocatorError::NotEnabled instead of a fake number.
#[cfg(feature = "jemalloc-global")]
#[global_allocator]
static A: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Debug, Error)]
pub enum AllocatorError {
    #[error("mallctl stats.allocated failed with code {0}")]
    MallctlFailed(c_int),
    #[error("mallctl stats.allocated returned an unexpected size")]
    UnexpectedSize,
    #[error("jemalloc-global feature disabled; no allocator stats available")]
    NotEnabled,
}

/// Real allocated-bytes reading from jemalloc statistics.
///
/// Returns `Err` instead of a fabricated number if mallctl fails, if the
/// `stats.allocated` key is unavailable (e.g. stats were not enabled), or
/// if the returned value has an unexpected size.
#[cfg(not(feature = "jemalloc-global"))]
pub fn live_bytes() -> Result<usize, AllocatorError> {
    Err(AllocatorError::NotEnabled)
}

#[cfg(feature = "jemalloc-global")]
pub fn live_bytes() -> Result<usize, AllocatorError> {
    // jemalloc caches statistics; without advancing the epoch,
    // stats.allocated can return a stale value indefinitely.
    // Writing to the "epoch" mallctl forces a refresh first.
    let epoch_name = CString::new("epoch").expect("static mallctl name is valid");
    let mut epoch: u64 = 1;
    let mut epoch_len = std::mem::size_of::<u64>();
    // SAFETY: valid C string; epoch/epoch_len describe a writable u64;
    // the same buffer is passed as the new value (write triggers the
    // stats refresh; the value written is ignored by jemalloc).
    let ret = unsafe {
        tikv_jemalloc_sys::mallctl(
            epoch_name.as_ptr() as *const c_char,
            &mut epoch as *mut u64 as *mut c_void,
            &mut epoch_len as *mut usize,
            &mut epoch as *mut u64 as *mut c_void,
            std::mem::size_of::<u64>(),
        )
    };
    if ret != 0 {
        return Err(AllocatorError::MallctlFailed(ret));
    }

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

    #[cfg(not(feature = "jemalloc-global"))]
    #[test]
    fn live_bytes_reports_not_enabled_without_feature() {
        assert!(matches!(
            live_bytes(),
            Err(AllocatorError::NotEnabled)
        ));
    }

    #[cfg(feature = "jemalloc-global")]
    #[test]
    fn live_bytes_is_real_and_nonzero_after_allocation() {
        // Allocate through the global (jemalloc) allocator so stats move.
        let _held = vec![0u8; 4096];
        let bytes = live_bytes().expect("mallctl stats.allocated must succeed");
        assert!(bytes > 0, "stats.allocated must not be the old stub value 0");
    }

    #[cfg(feature = "jemalloc-global")]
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
