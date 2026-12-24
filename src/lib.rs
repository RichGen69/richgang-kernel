//! Isolated fixed copy of user-supplied richgang-kernel code pasted 2026-10-31.
//!
//! This crate is NOT merged into rich_gang_ai or rich_gang_os, is NOT
//! deployed, and executes NO live blockchain transaction in its tests.
//! Anything that requires a live RPC endpoint, a signer/private key, or
//! real funds is explicitly unverified — see FIXES.md.

pub mod allocator;
pub mod attestation;
pub mod liquidity;
pub mod memory_reclaimer;
pub mod task_registry;

pub use allocator::live_bytes;
pub use attestation::{StateBridgeSync, TelemetryAttestation};
pub use liquidity::{
    approval_plan, checked_deadline, checked_unlock, min_amount,
    validate_seed_params, LiquidityEngine,
};
pub use memory_reclaimer::{MemoryReclaimer, ReclaimReport};
pub use task_registry::{SpawnError, TaskRegistry};

/// Seconds since the Unix epoch, or `None` if the system clock is
/// set before 1970. Replaces the old `chrono` dependency (flagged
/// unmaintained, RUSTSEC-2026-0543): every use in this crate was
/// `Utc::now().timestamp()`, which std covers exactly.
pub(crate) fn unix_now_secs() -> Option<u64> {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_secs())
}
