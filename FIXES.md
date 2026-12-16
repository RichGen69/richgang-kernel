# richgang-kernel — fixed copy: what changed, what was NOT verified

Isolated copy only. Nothing here was merged into `rich_gang_ai` or
`rich_gang_os`, nothing was deployed, and no live blockchain
transaction was executed. No private key was used.

## Issue 1 — jemalloc `live_bytes()` stub (FIXED, tested)
- Pasted code returned `0` with a `// stub` comment, and could not
  compile as written: it used a non-existent `tikv-jemallocator`
  feature `"ctl"` (0.5.x features are `stats`, `profiling`, etc., not
  `ctl`) and a private `tikv_jemallocator::ffi` module.
- Fixed in `src/allocator.rs`: `live_bytes()` now returns
  `Result<usize, AllocatorError>` and reads `stats.allocated` via
  `tikv_jemalloc_sys::mallctl`, returning `Err` on a non-zero mallctl
  code or an unexpected returned size — never a fake number.
- Cargo.toml uses `tikv-jemallocator` with feature `"stats"` and adds
  `tikv-jemalloc-sys = "0.5"`.

## Issue 2 — attestation encoder stub + misleading dispatch label (FIXED, tested)
- Pasted `encode_attestation()` returned `"0x"`.
- Fixed in `src/attestation.rs`: real ABI argument encoding for
  `attest(bytes32,uint32,uint256,uint256)` — keccak256(node_id),
  generation, `(health_index * 100.0) as u64`, timestamp, each
  left-padded to 32 bytes, `0x` + 256 hex characters. Tests assert the
  exact encoding for a known vector, including keccak256("test").
- The transport was a read-only `eth_call` logged as "dispatched".
  Fixed by renaming the operation to `dispatch_preview`, logging it
  explicitly as a read-only preview and NOT an on-chain write. A
  signed send is deliberately NOT implemented here.

## Issue 3 — simulated LP amount, unbounded approvals, zero beneficiary (FIXED in code, NOT live-verified)
- The ethers paste used `parse_ether("500")` as a simulated LP amount
  and passed the token address (not the pair) to the locker, omitted
  approvals, and hardcoded the lock beneficiary to the zero address.
- The compiled canonical implementation is the alloy version in
  `src/liquidity.rs`: LP balance is read from the real pair
  (factory -> pair -> `balanceOf`), approvals are for the exact
  needed amount only (never `U256::MAX`) and only when allowance is
  short, the lock referrer is a caller parameter, and amounts /
  slippage (<= 10_000 bps) are validated before any transaction.
- Pure helpers (`min_amount`) are unit-tested. `seed_and_lock` itself
  is NOT tested against a live RPC, signer, or funds — it submits
  real transactions if called, so it must not be called without an
  audit, real contract addresses, and explicit approval for the
  exact amounts.
- Additional compile fixes found while building: the pasted
  `Arc<dyn Provider>` does not compile under alloy 0.4 (the
  `Provider` trait is transport-generic and `dyn Provider` defaults
  to `BoxTransport`, which the HTTP fill stack does not implement).
  Fixed by making `LiquidityEngine` generic over its provider type
  and passing the owner address explicitly to `new()` instead of
  reading it from `default_signer_address()`. Also fixed: alloy 0.4
  `sol!` call results are typed return structs, not raw values, so
  `allowance` / `factory` / `getPair` / `balanceOf` results are
  unwrapped with `._0`; and send builders are bound to a named
  variable before `send()` because the pending transaction borrows
  the builder (the pasted chained `.send()` dropped a temporary).

## Issue 4 — missing dependencies + duplicate LiquidityEngine (FIXED)
- Added `reqwest` (with the `json` feature, required for `.json(&req)`)
  and `tempfile` (dev-dependency, used by tests).
- Reconciled the duplicate: alloy is the single compiled
  implementation (`src/liquidity.rs`). The ethers version is kept
  only as a noted, non-compiled reference in
  `reference/ethers_liquidity_engine_reference.rs` (outside `src/`,
  not included by `lib.rs`), with its corrections annotated.
- Also fixed: rusqlite 0.31 -> 0.32 and dashmap 5 -> 6 (lines already
  available in this environment; APIs used are unchanged).

## Issue 5 — MemoryReclaimer mutex panic (FIXED, tested)
- Pasted code used `self.db.lock().unwrap()` in `sweep()` (and in
  tests, reaching into the connection directly).
- Fixed in `src/memory_reclaimer.rs`: every lock returns a
  `rusqlite::Error` on poisoning instead of panicking, and a public
  `insert()` helper is provided so tests do not reach into the
  connection. A test poisons the mutex in a thread and asserts that
  `sweep()` and `insert()` return `Err`, not a panic.

## Explicitly NOT fixed / NOT verified
- No live RPC call, no signed transaction, no liquidity seeding, no
  LP lock, no fund movement, no deployment of any contract or app.
- The alloy `seed_and_lock` compiles (see test run) but its on-chain
  behaviour is unverified: it needs a real RPC endpoint, a real
  signer, real token/base/router/locker addresses, and real funds.
- The ethers reference file is not compiled and not executed.
- `StateBridgeSync`'s preview path is only exercised for shutdown /
  sender-drop in tests; a successful `eth_call` preview against a
  real endpoint was not run.
- This crate was not merged into the main app or the OS tree, and
  its global jemalloc allocator applies to this crate's test binary
  only in this isolated copy.
