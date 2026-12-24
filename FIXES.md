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

## Audit pass 2026-12-24 (RGAP)
- `min_amount` overflowed U256 for large amounts (panic in debug, wrap
  in release): rewritten overflow-safe (quotient/remainder split),
  exact floor semantics kept, regression tests incl. `U256::MAX`.
- `seed_and_lock` pre-flight extracted to pure `validate_seed_params`:
  rejects zero owner/router/locker/token/base, token == base, zero
  amounts, 100% slippage (zero minimum), zero lock duration — before
  any transaction. Still NOT live-verified; no transaction was sent.
- `TaskRegistry::prune` never dropped finished tasks (unbounded growth
  in a long-lived registry): now drops finished handles, return value
  still counts only aborted tasks. Added `len`/`is_empty`/`Default`.
- `encode_attestation` health: NaN/negative/-inf encode as 0, +inf and
  huge values saturate at `u64::MAX` (explicit, tested) instead of
  relying on float-to-int cast behaviour.
- `StateBridgeSync` HTTP client now has a 10s timeout so a silent RPC
  endpoint cannot wedge the pipeline past `terminate()`; tested against
  a local accept-and-never-reply server.
- `MemoryReclaimer::insert` rejects `last_touched > i64::MAX`
  (SQLite INTEGER range) explicitly; sweep cutoff no longer wraps on
  a negative system timestamp.
- Tests: 14 -> 21, all passing (`cargo test`).
- Future-incompatibility warning investigated: `proc-macro-error2
  v2.0.1` comes only via `alloy-sol-macro 0.8.26` <- `alloy 0.4.2`.
  `cargo update -p proc-macro-error2 --dry-run` finds no compatible
  update (0 packages); clearing it requires an alloy major upgrade,
  which is a breaking, separately-verified change — NOT done here.
  The warning is in a proc-macro dependency, not this crate's code.
- `cargo clippy` / `cargo fmt`: components not installed in this
  environment, so neither was run (unverified, not claimed).

## Audit pass round 2 — 2026-12-24 (RGAP third deep sweep)

Tests: 21 -> 32 default features (31 with --no-default-features).
Still NOT live-verified: no RPC, signer, funds, or transaction.

### Liquidity (fund-safety)
- `seed_and_lock` locked the owner's ENTIRE LP balance, including
  LP held before the call. Now locks only the delta minted by this
  call (pre/post balance, checked subtraction, refuses if the
  balance did not increase). Return value is the minted delta.
- Receipt status was never checked: `get_receipt()` returns
  receipts for reverted transactions, so a reverted approve /
  addLiquidity / lock would have been reported as success. Every
  receipt now must have `status() == true`.
- USDT-style tokens revert on approve(non-zero) over a non-zero
  allowance: `approval_plan` resets to zero first (pure, tested).
- Balance pre-flight before approvals (no gas burned approving
  amounts the owner does not hold); zero factory address rejected.
- Clock failure mapped to timestamp 0 (deadline in the past, after
  approvals paid for) and unlock saturating to u64::MAX are gone:
  `checked_deadline` / `checked_unlock` error explicitly, validated
  before any transaction.
- Validation: all five role addresses must be distinct; slippage
  minimum flooring to zero (tiny amount, high bps) rejected.

### Attestation pipeline
- Response body was buffered unbounded (`resp.json()`): now capped
  at 1 MiB streamed. A 200 with no `result`, an RPC error object,
  or a mismatched id is a failure, not a success.
- Endpoint/contract validated before I/O: http/https only, host
  required, no embedded credentials, contract must be 0x+40 hex.
- reqwest errors embed the request URL (RPC keys live in URLs) and
  were logged: errors now go through `without_url()`.
- `terminate()` waited out an in-flight preview's 10s timeout; it
  now cancels mid-preview (tested against a silent endpoint).
- Per-request timeout, so the client-builder fallback can no
  longer silently drop the only timeout.

### TaskRegistry
- Dropping the registry detached tasks (JoinHandle drop does not
  stop them); Drop now aborts. `bounded(max)` capacity +
  `try_spawn` (NoRuntime / Full errors instead of panic/growth);
  opportunistic prune every 256 spawns so finished handles do not
  accumulate between manual prunes. `spawn` now returns bool.

### MemoryReclaimer
- Empty path silently opened a temporary DB (data loss on typo):
  rejected. Busy timeout 5s, WAL, incremental auto-vacuum.
- Far-future `last_touched` rows were immortal (sweep cutoff never
  reaches them): rejected beyond a 1-day skew allowance. Payload
  capped at 4 MiB. Sweep count+delete in one transaction.

### Allocator
- `live_bytes` read cached jemalloc stats without advancing the
  epoch (stale values): epoch mallctl now forces a refresh.
- Global jemalloc is feature-gated (`jemalloc-global`, default
  on); `--no-default-features` links without it and `live_bytes`
  returns `NotEnabled`, never a fake number.

### Dependencies (cargo-audit not installed; OSV queried directly
against Cargo.lock, 455 packages)
Round-1 lockfile advisories: chrono unmaintained
(RUSTSEC-2026-0543), crypto-bigint timing (2026-0387, fixed
0.7.6), derivative unmaintained (2024-0388), libsqlite3-sys
(2026-0459, fixed 0.39.0), lru (2026-0002 fixed 0.16.3;
2026-0253 fixed 0.18.2), paste unmaintained (2024-0436),
proc-macro-error2 unmaintained + future-incompat (2026-0173),
serde_json (2026-0649/0650/0659, fixed 1.0.157), url
(2026-0592, fixed 2.5.9).
Cured this round: chrono direct dependency REMOVED (std
SystemTime covers every use); alloy 0.4.2 -> 1.8.3 +
alloy-primitives 1, "full" feature dropped (call() returns values
directly; `._0` unwraps removed), clearing
proc-macro-error2/future-incompat; rusqlite 0.32 -> 0.44
(libsqlite3-sys 0.41, explicit i64 binds); thiserror 1 -> 2;
serde_json 1.0.157 / url 2.5.9 (fixed versions). OSV flagged
packages: 9 -> 5.
Remaining, exact (OSV re-query of final lock, 482 entries):
compiled in default tree: crypto-bigint 0.5.5 (via
elliptic-curve signer stack), lru 0.16.4 (2026-0253 needs
0.18.2, via alloy-provider), paste 1.0.15 unmaintained (via
syn-solidity). Lockfile-only (optional/other-platform graph,
absent from `cargo tree` default build): chrono 0.4.45 (optional
dep of serde_with), derivative 2.2.0.
Next step: alloy 2.x evaluation (latest 2.9.1 at audit time) —
not done here because the chain path is compile-only/unverified
and a second breaking jump needs its own verified pass; do not
call seed_and_lock live on the strength of unit tests either way.
