//! Canonical LiquidityEngine — the ALLOY version, fixed.
//!
//! This reconciles the pasted duplicate (issue 4): the alloy version is
//! kept as the single compiled implementation. The ethers version is NOT
//! compiled; it lives only as a noted reference in
//! `reference/ethers_liquidity_engine_reference.rs`.
//!
//! FIXES for issue 3, applied here:
//! - No simulated LP amount. The LP balance is read from the actual pair
//!   contract (factory -> pair -> balanceOf), exactly as the alloy paste
//!   already did — the ethers paste's `parse_ether("500")` simulation is
//!   gone from the compiled code.
//! - No unbounded `U256::MAX` approvals. Each token is approved for
//!   exactly the amount needed, and only if the current allowance is
//!   below that amount.
//! - No hardcoded zero-address referrer. The caller supplies
//!   `lock_referrer`; passing the zero address is only valid if the
//!   caller explicitly intends that.
//! - Slippage and amount validation: amounts must be non-zero and
//!   `slippage_bps` must be <= 10_000, otherwise an error is returned
//!   before any transaction is sent.
//!
//! UNVERIFIED, BY DESIGN: `seed_and_lock` submits real on-chain
//! transactions (approve, addLiquidity, lockLPToken). It is NOT called by
//! any test in this crate, has NOT been run against a live RPC, a real
//! signer, or real funds, and must not be treated as deployed or proven.
//! Do not call it without a reviewed audit, real contract addresses, and
//! explicit approval for the exact amounts.

use alloy::{
    primitives::{Address, U256},
    providers::Provider,
    sol,
};

sol! {
    #[sol(rpc)]
    contract IERC20 {
        function approve(address spender, uint256 amount) external returns (bool);
        function allowance(address owner, address spender) external view returns (uint256);
        function balanceOf(address account) external view returns (uint256);
    }

    #[sol(rpc)]
    contract IUniswapV2Router02 {
        function addLiquidity(
            address tokenA, address tokenB,
            uint amountADesired, uint amountBDesired,
            uint amountAMin, uint amountBMin,
            address to, uint deadline
        ) external returns (uint amountA, uint amountB, uint liquidity);
        function factory() external view returns (address);
    }

    #[sol(rpc)]
    contract IUniswapV2Factory {
        function getPair(address tokenA, address tokenB) external view returns (address);
    }

    #[sol(rpc)]
    contract IUniswapV2Pair {
        function balanceOf(address owner) external view returns (uint256);
        function totalSupply() external view returns (uint256);
    }

    /// Interface for Unicrypt / PinkLock / Team.Finance style lockers.
    /// Real deployment addresses: see the respective docs — do not deploy your own.
    #[sol(rpc)]
    contract ILPTokenLocker {
        function lockLPToken(
            address lpToken,
            uint256 amount,
            uint256 unlockDate,   // unix seconds
            address payable referrer,
            bool feeInETH,
            string calldata description
        ) external payable returns (uint256 lockId);
    }
}

/// Minimum accepted amount after slippage, pure and testable without RPC.
pub fn min_amount(amount: U256, slippage_bps: u64) -> anyhow::Result<U256> {
    anyhow::ensure!(slippage_bps <= 10_000, "slippage_bps must be <= 10000");
    // Overflow-safe: amount * (10_000 - bps) overflows U256 for large
    // amounts (panic in debug, wrap in release). Split into quotient and
    // remainder over 10_000 first; q * keep <= amount, r * keep < 10^8.
    let keep = U256::from(10_000 - slippage_bps);
    let q = amount / U256::from(10_000);
    let r = amount % U256::from(10_000);
    Ok(q * keep + r * keep / U256::from(10_000))
}

/// Pure pre-flight validation for `seed_and_lock`, testable without RPC.
/// Rejects inputs that would burn gas or defeat the lock before any
/// transaction is sent: zero addresses, token == base, zero amounts,
/// 100% slippage (zero minimum = no sandwich protection), zero lock.
#[allow(clippy::too_many_arguments)]
pub fn validate_seed_params(
    owner: Address,
    router: Address,
    locker: Address,
    token: Address,
    base: Address,
    token_amount: U256,
    base_amount: U256,
    slippage_bps: u64,
    lock_seconds: u64,
) -> anyhow::Result<()> {
    for (name, addr) in [
        ("owner", owner),
        ("router", router),
        ("locker", locker),
        ("token", token),
        ("base", base),
    ] {
        anyhow::ensure!(addr != Address::ZERO, "{name} must not be the zero address");
    }
    anyhow::ensure!(token != base, "token and base must differ");
    // Every role must be a distinct contract/account: token==router
    // or locker==token style mix-ups would send approvals/calls to
    // the wrong contract.
    let roles = [
        ("owner", owner),
        ("router", router),
        ("locker", locker),
        ("token", token),
        ("base", base),
    ];
    for i in 0..roles.len() {
        for j in (i + 1)..roles.len() {
            anyhow::ensure!(
                roles[i].1 != roles[j].1,
                "{} and {} must be different addresses",
                roles[i].0,
                roles[j].0
            );
        }
    }
    anyhow::ensure!(token_amount > U256::ZERO, "token_amount must be non-zero");
    anyhow::ensure!(base_amount > U256::ZERO, "base_amount must be non-zero");
    anyhow::ensure!(
        slippage_bps < 10_000,
        "slippage_bps must be < 10000 for seeding (10000 means a zero minimum)"
    );
    // A tiny amount at high slippage floors the minimum to zero,
    // which is the same no-protection state as 100% slippage.
    anyhow::ensure!(
        min_amount(token_amount, slippage_bps)? > U256::ZERO,
        "token minimum after slippage is zero; amount too small or slippage too high"
    );
    anyhow::ensure!(
        min_amount(base_amount, slippage_bps)? > U256::ZERO,
        "base minimum after slippage is zero; amount too small or slippage too high"
    );
    anyhow::ensure!(lock_seconds > 0, "lock_seconds must be non-zero");
    Ok(())
}

/// Approval amounts to send, in order, to reach exactly `need`.
/// Empty if allowance already covers it. Some widely deployed
/// tokens (USDT-style) revert on approve(non-zero) while a non-zero
/// allowance exists, so a short-but-non-zero allowance must be
/// reset to zero first.
pub fn approval_plan(allowance: U256, need: U256) -> Vec<U256> {
    if allowance >= need {
        Vec::new()
    } else if allowance == U256::ZERO {
        vec![need]
    } else {
        vec![U256::ZERO, need]
    }
}

/// addLiquidity deadline: now + 300s, checked. A pre-1970 or
/// overflowing clock is an error, never a silently-past deadline
/// (the old code mapped clock failure to 0, guaranteeing a revert
/// after approvals had already been sent and paid for).
pub fn checked_deadline(now_secs: u64) -> anyhow::Result<U256> {
    now_secs
        .checked_add(300)
        .map(U256::from)
        .ok_or_else(|| anyhow::anyhow!("deadline timestamp overflow"))
}

/// Locker unlock time: now + lock_seconds, checked. Saturating
/// here (the old behaviour) could turn a huge lock_seconds into
/// "locked until u64::MAX" instead of an explicit error.
pub fn checked_unlock(now_secs: u64, lock_seconds: u64) -> anyhow::Result<U256> {
    now_secs
        .checked_add(lock_seconds)
        .map(U256::from)
        .ok_or_else(|| anyhow::anyhow!("unlock timestamp overflow: lock_seconds too large"))
}

fn unix_now() -> anyhow::Result<u64> {
    crate::unix_now_secs()
        .ok_or_else(|| anyhow::anyhow!("system clock is before the Unix epoch"))
}

/// Generic over the provider type. This is itself a fix: the pasted
/// `Arc<dyn Provider>` does not compile under alloy 0.4, because
/// `Provider` is generic over its transport and `dyn Provider` defaults
/// to `BoxTransport`, which the HTTP fill stack does not implement.
/// Callers build their provider (with wallet/fillers) and pass it in,
/// together with the owner address that used to come from
/// `default_signer_address()`.
pub struct LiquidityEngine<P> {
    provider: P,
    owner: Address,
    router: Address,
    locker: Address,
}

impl<P> LiquidityEngine<P>
where
    P: Provider + Clone,
{
    pub fn new(provider: P, owner: Address, router: Address, locker: Address) -> Self {
        Self {
            provider,
            owner,
            router,
            locker,
        }
    }

    pub async fn seed_and_lock(
        &self,
        token: Address,
        base: Address,
        token_amount: U256,
        base_amount: U256,
        slippage_bps: u64, // 100 = 1%
        lock_seconds: u64,
        lock_referrer: Address,
    ) -> anyhow::Result<U256> {
        validate_seed_params(
            self.owner,
            self.router,
            self.locker,
            token,
            base,
            token_amount,
            base_amount,
            slippage_bps,
            lock_seconds,
        )?;

        // Fail on a broken clock BEFORE sending any transaction.
        let deadline = checked_deadline(unix_now()?)?;
        // Validate the unlock arithmetic up front too, so an absurd
        // lock_seconds cannot strand already-added liquidity.
        checked_unlock(unix_now()?, lock_seconds)?;
        let owner = self.owner;

        let token_erc20 = IERC20::new(token, self.provider.clone());
        let base_erc20 = IERC20::new(base, self.provider.clone());

        // 0) Balance pre-flight: approving amounts the owner does
        // not hold only burns gas on a reverting addLiquidity.
        for (name, erc20, need) in [
            ("token", &token_erc20, token_amount),
            ("base", &base_erc20, base_amount),
        ] {
            let balance = erc20.balanceOf(owner).call().await?;
            anyhow::ensure!(
                balance >= need,
                "insufficient {name} balance: have {balance}, need {need}"
            );
        }

        // 1) Approve EXACTLY what is needed, only if allowance is
        // short (zero-reset first for USDT-style tokens). Every
        // receipt's status is checked: get_receipt() returns a
        // receipt for REVERTED transactions too, and proceeding on
        // one would compound the failure.
        for (name, erc20, need) in [
            ("token", &token_erc20, token_amount),
            ("base", &base_erc20, base_amount),
        ] {
            let allow = erc20.allowance(owner, self.router).call().await?;
            for amount in approval_plan(allow, need) {
                tracing::info!(%name, %amount, "approving router");
                let call = erc20.approve(self.router, amount);
                let pending = call.send().await?;
                let receipt = pending.get_receipt().await?;
                anyhow::ensure!(receipt.status(), "{name} approve reverted");
            }
        }

        // 2) Record the pre-existing LP balance BEFORE adding.
        // The lock must cover only the LP minted by this call;
        // locking the owner's whole balance would also lock LP
        // they held from before, for the full lock duration.
        let router = IUniswapV2Router02::new(self.router, self.provider.clone());
        let factory_addr = router.factory().call().await?;
        anyhow::ensure!(
            factory_addr != Address::ZERO,
            "router returned zero factory address"
        );
        let factory = IUniswapV2Factory::new(factory_addr, self.provider.clone());
        let mut pair_addr = factory.getPair(token, base).call().await?;
        let pre_lp_balance = if pair_addr == Address::ZERO {
            U256::ZERO
        } else {
            IUniswapV2Pair::new(pair_addr, self.provider.clone())
                .balanceOf(owner)
                .call()
                .await?
        };

        // 3) addLiquidity
        let min_token = min_amount(token_amount, slippage_bps)?;
        let min_base = min_amount(base_amount, slippage_bps)?;
        let call = router
            .addLiquidity(token, base, token_amount, base_amount, min_token, min_base, owner, deadline);
        let pending = call.send().await?;
        let receipt = pending.get_receipt().await?;
        anyhow::ensure!(receipt.status(), "addLiquidity reverted");
        tracing::info!(block = ?receipt.block_number, "liquidity added");

        // 4) Actual LP minted by this call = post - pre, checked.
        if pair_addr == Address::ZERO {
            pair_addr = factory.getPair(token, base).call().await?;
        }
        anyhow::ensure!(pair_addr != Address::ZERO, "pair not created");
        let pair = IUniswapV2Pair::new(pair_addr, self.provider.clone());
        let post_lp_balance = pair.balanceOf(owner).call().await?;
        let minted_lp = post_lp_balance
            .checked_sub(pre_lp_balance)
            .filter(|d| *d > U256::ZERO)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "LP balance did not increase (pre {pre_lp_balance}, post {post_lp_balance}); refusing to lock"
                )
            })?;

        // 5) Lock only the newly minted LP. Unlock is computed from
        // lock time, not from before the earlier transactions.
        // NOTE: feeInETH=false and no value is sent; a locker that
        // requires a fee will revert, which the status check turns
        // into an explicit error (liquidity stays unlocked in the
        // owner's wallet, recoverable) rather than a false success.
        let locker = ILPTokenLocker::new(self.locker, self.provider.clone());
        let unlock = checked_unlock(unix_now()?, lock_seconds)?;
        let call = locker
            .lockLPToken(pair_addr, minted_lp, unlock, lock_referrer, false, "seed".into());
        let pending = call.send().await?;
        let receipt = pending.get_receipt().await?;
        anyhow::ensure!(receipt.status(), "lockLPToken reverted");
        tracing::info!(block = ?receipt.block_number, lp = %minted_lp, "LP locked");

        Ok(minted_lp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn min_amount_applies_slippage_exactly() {
        assert_eq!(
            min_amount(U256::from(10_000), 100).unwrap(),
            U256::from(9_900)
        );
        assert_eq!(min_amount(U256::from(10_000), 0).unwrap(), U256::from(10_000));
    }

    #[test]
    fn min_amount_rejects_slippage_over_100_percent() {
        assert!(min_amount(U256::from(10_000), 10_001).is_err());
    }

    #[test]
    fn min_amount_does_not_overflow_on_huge_amounts() {
        // Regression: amount * keep overflowed U256 near MAX.
        assert_eq!(min_amount(U256::MAX, 0).unwrap(), U256::MAX);
        assert_eq!(min_amount(U256::MAX, 10_000).unwrap(), U256::ZERO);
        let half = min_amount(U256::MAX, 5_000).unwrap();
        assert!(half > U256::MAX / U256::from(3) && half < U256::MAX / U256::from(2) + U256::from(10_000));
        // Odd amounts keep exact floor semantics.
        assert_eq!(min_amount(U256::from(10_001), 1).unwrap(), U256::from(9_999));
    }

    #[test]
    fn validate_seed_params_rejects_dangerous_inputs() {
        let a = Address::from([1u8; 20]);
        let b = Address::from([2u8; 20]);
        let c = Address::from([3u8; 20]);
        let d = Address::from([4u8; 20]);
        let e = Address::from([5u8; 20]);
        // Amounts are 10_000, not 1: at amount 1 the slippage
        // minimum floors to zero and validation now rejects it.
        let ok = |slip, lock| {
            validate_seed_params(a, b, c, d, e, U256::from(10_000), U256::from(10_000), slip, lock)
        };
        assert!(ok(100, 86_400).is_ok());
        assert!(ok(10_000, 86_400).is_err(), "100% slippage = zero minimum");
        assert!(ok(100, 0).is_err(), "zero lock defeats the locker");
        assert!(validate_seed_params(
            Address::ZERO, b, c, d, e, U256::from(1), U256::from(1), 100, 1
        )
        .is_err());
        assert!(validate_seed_params(a, b, c, d, d, U256::from(1), U256::from(1), 100, 1).is_err());
        assert!(validate_seed_params(a, b, c, d, e, U256::ZERO, U256::from(1), 100, 1).is_err());
    }

    #[test]
    fn approval_plan_resets_nonzero_allowance_first() {
        // USDT-style tokens revert on approve(non-zero) over a
        // non-zero allowance; the plan must go through zero.
        assert_eq!(approval_plan(U256::from(100), U256::from(50)), Vec::<U256>::new());
        assert_eq!(approval_plan(U256::ZERO, U256::from(50)), vec![U256::from(50)]);
        assert_eq!(
            approval_plan(U256::from(10), U256::from(50)),
            vec![U256::ZERO, U256::from(50)]
        );
    }

    #[test]
    fn checked_timestamps_reject_overflow() {
        assert_eq!(checked_deadline(1_000).unwrap(), U256::from(1_300));
        assert!(checked_deadline(u64::MAX).is_err());
        assert_eq!(checked_unlock(1_000, 86_400).unwrap(), U256::from(87_400));
        assert!(checked_unlock(1_000, u64::MAX).is_err());
    }

    #[test]
    fn validate_seed_params_rejects_role_collisions_and_zero_minimum() {
        let a = Address::from([1u8; 20]);
        let b = Address::from([2u8; 20]);
        let c = Address::from([3u8; 20]);
        let d = Address::from([4u8; 20]);
        let e = Address::from([5u8; 20]);
        // token == router
        assert!(validate_seed_params(a, b, c, b, e, U256::from(100), U256::from(100), 100, 1).is_err());
        // owner == locker
        assert!(validate_seed_params(a, b, a, d, e, U256::from(100), U256::from(100), 100, 1).is_err());
        // tiny amount + 99.99% slippage floors minimum to zero
        assert!(validate_seed_params(a, b, c, d, e, U256::from(1), U256::from(100), 9_999, 1).is_err());
        assert!(validate_seed_params(a, b, c, d, e, U256::from(100), U256::from(100), 100, 1).is_ok());
    }

    #[test]
    fn min_amount_zero_amount_stays_zero() {
        assert_eq!(min_amount(U256::ZERO, 100).unwrap(), U256::ZERO);
    }
}
