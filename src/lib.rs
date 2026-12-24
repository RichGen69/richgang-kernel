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
pub use liquidity::{min_amount, validate_seed_params, LiquidityEngine};
pub use memory_reclaimer::{MemoryReclaimer, ReclaimReport};
pub use task_registry::TaskRegistry;
