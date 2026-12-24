//! FIX for issue 2: the pasted `encode_attestation()` was a stub returning
//! `"0x"`, and its `dispatch()` did a read-only `eth_call` while logging
//! it as dispatched — i.e. as if it had written on-chain.
//!
//! This version:
//! - encodes `attest(bytes32,uint32,uint256,uint256)` for real: the four
//!   arguments, each padded to 32 bytes, hex-encoded with a `0x` prefix
//!   (128 bytes / 256 hex characters, argument encoding only — no function
//!   selector is prepended, because the pasted contract named the argument
//!   tuple, not a selector);
//! - hashes `node_id` with keccak256;
//! - converts health with the pasted formula, `(health_index * 100.0) as u64`;
//! - renames the transport to `dispatch_preview`, which honestly logs a
//!   read-only `eth_call` preview, NOT an on-chain write. A signed send
//!   is deliberately NOT implemented here: it would require a signer and
//!   would move funds/state, and it must not be executed from this crate.

use alloy::primitives::{keccak256, U256};
use serde::Serialize;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize)]
pub struct TelemetryAttestation {
    pub node_id: String,
    pub generation: u32,
    pub health_index: f64,
    pub timestamp: u64,
}

impl TelemetryAttestation {
    pub fn now(node_id: impl Into<String>, generation: u32, health_index: f64) -> Self {
        Self {
            node_id: node_id.into(),
            generation,
            health_index,
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        }
    }
}

#[derive(Serialize)]
struct RpcReq<'a> {
    jsonrpc: &'a str,
    id: u64,
    method: &'a str,
    params: serde_json::Value,
}

fn u256_word(value: U256) -> [u8; 32] {
    value.to_be_bytes()
}

/// Real ABI argument encoding for `attest(bytes32,uint32,uint256,uint256)`.
///
/// Layout, 32 bytes each, big-endian:
/// 1. `keccak256(node_id)`
/// 2. `generation` (uint32, left-padded)
/// 3. `(health_index * 100.0) as u64` (uint256, left-padded)
/// 4. `timestamp` (uint256, left-padded)
///
/// Returns `"0x"` followed by 256 lowercase hex characters. This is the
/// argument encoding, not full calldata with a function selector.
pub fn encode_attestation(att: &TelemetryAttestation) -> String {
    let node_hash = keccak256(att.node_id.as_bytes());
    // Adversarial health values must encode deterministically, never via
    // float-to-int cast surprises: NaN / negative / -inf -> 0, +inf and
    // huge values saturate at u64::MAX.
    let scaled = att.health_index * 100.0;
    let health: u64 = if scaled.is_nan() || scaled <= 0.0 {
        0
    } else if scaled >= u64::MAX as f64 {
        u64::MAX
    } else {
        scaled as u64
    };

    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(node_hash.as_slice());
    out.extend_from_slice(&u256_word(U256::from(att.generation)));
    out.extend_from_slice(&u256_word(U256::from(health)));
    out.extend_from_slice(&u256_word(U256::from(att.timestamp)));

    let mut s = String::with_capacity(2 + 256);
    s.push_str("0x");
    for b in out {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

pub struct StateBridgeSync {
    rpc_endpoint: String,
    contract_address: String,
    client: reqwest::Client,
    cancel: CancellationToken,
}

impl StateBridgeSync {
    pub fn new(rpc_endpoint: impl Into<String>, contract_address: impl Into<String>) -> Self {
        Self {
            rpc_endpoint: rpc_endpoint.into(),
            contract_address: contract_address.into(),
            // Bounded timeout: an unresponsive endpoint must not wedge
            // the pipeline (and ignore terminate()) forever.
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(10))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            cancel: CancellationToken::new(),
        }
    }

    /// Spawns the consumer. Returns the JoinHandle so shutdown is *observable*.
    pub fn spawn_pipeline(
        &self,
        mut rx: mpsc::Receiver<TelemetryAttestation>,
    ) -> tokio::task::JoinHandle<()> {
        let client = self.client.clone();
        let endpoint = self.rpc_endpoint.clone();
        let contract = self.contract_address.clone();
        let cancel = self.cancel.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        tracing::info!("[BRIDGE] cancellation requested, draining");
                        while rx.try_recv().is_ok() {}
                        break;
                    }
                    msg = rx.recv() => match msg {
                        Some(att) => {
                            if let Err(e) = dispatch_preview(&client, &endpoint, &contract, &att).await {
                                tracing::error!(?e, "[BRIDGE] preview failed");
                            }
                        }
                        None => break,   // sender dropped => exit cleanly, no spin
                    }
                }
            }
            tracing::info!("[BRIDGE] consumer task exited");
        })
    }

    pub fn terminate(&self) {
        self.cancel.cancel();
    }
}

/// Read-only preview of an attestation against `endpoint`.
///
/// This performs `eth_call` only. It does NOT write to the chain, does NOT
/// submit a transaction, and must not be logged or reported as dispatched
/// on-chain. A signed send is intentionally not implemented here.
async fn dispatch_preview(
    client: &reqwest::Client,
    endpoint: &str,
    contract: &str,
    att: &TelemetryAttestation,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let calldata = encode_attestation(att);

    let req = RpcReq {
        jsonrpc: "2.0",
        id: 1,
        method: "eth_call",
        params: serde_json::json!([{
            "to": contract,
            "data": calldata,
        }, "latest"]),
    };

    let resp = client.post(endpoint).json(&req).send().await?;
    if !resp.status().is_success() {
        return Err(format!("rpc http {}", resp.status()).into());
    }
    let body: serde_json::Value = resp.json().await?;
    if let Some(err) = body.get("error") {
        return Err(format!("rpc error: {err}").into());
    }

    tracing::info!(
        node = %att.node_id,
        gen = att.generation,
        health = att.health_index,
        "[ATTESTATION] previewed via read-only eth_call (NOT an on-chain write)"
    );
    Ok(())
}

/// Backwards-compatible name, kept only so pasted call sites still compile.
/// It is a preview, not a dispatch — see `dispatch_preview`.
#[deprecated(note = "This is a read-only eth_call preview, not an on-chain dispatch. Use the preview semantics, not a send.")]
pub async fn dispatch(
    client: &reqwest::Client,
    endpoint: &str,
    contract: &str,
    att: &TelemetryAttestation,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    dispatch_preview(client, endpoint, contract, att).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pipeline_shuts_down_on_terminate() {
        let bridge = StateBridgeSync::new("http://127.0.0.1:1", "0x0");
        let (_tx, rx) = mpsc::channel::<TelemetryAttestation>(8);
        let handle = bridge.spawn_pipeline(rx);

        bridge.terminate();
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("terminate() did not stop the consumer")
            .unwrap();
    }

    #[tokio::test]
    async fn pipeline_exits_when_sender_dropped() {
        let bridge = StateBridgeSync::new("http://127.0.0.1:1", "0x0");
        let (tx, rx) = mpsc::channel::<TelemetryAttestation>(8);
        let handle = bridge.spawn_pipeline(rx);
        drop(tx);
        tokio::time::timeout(std::time::Duration::from_secs(1), handle)
            .await
            .expect("consumer spun forever after sender drop")
            .unwrap();
    }

    #[test]
    fn encode_attestation_is_real_abi_encoding_not_stub() {
        let att = TelemetryAttestation {
            node_id: "test".to_string(),
            generation: 3,
            health_index: 1.5,
            timestamp: 1_700_000_000,
        };
        let encoded = encode_attestation(&att);
        // 0x + 4 words * 32 bytes * 2 hex chars = 258 characters.
        assert_eq!(encoded.len(), 258);
        assert_ne!(encoded, "0x");
        // Word 1: keccak256("test") =
        // 9c22ff5f21f0b81b113e63f7db6da94fedef11b2119b4088b89664fb9a3cb658
        assert!(encoded.starts_with(
            "0x9c22ff5f21f0b81b113e63f7db6da94fedef11b2119b4088b89664fb9a3cb658"
        ));
        // Word 2: generation 3, left-padded.
        assert_eq!(&encoded[66..130], format!("{:064x}", 3));
        // Word 3: health (1.5 * 100.0) as u64 = 150.
        assert_eq!(&encoded[130..194], format!("{:064x}", 150));
        // Word 4: timestamp.
        assert_eq!(&encoded[194..258], format!("{:064x}", 1_700_000_000u64));
    }

    #[test]
    fn encode_attestation_sanitizes_adversarial_health() {
        let word3 = |h: f64| {
            let att = TelemetryAttestation {
                node_id: "n".into(),
                generation: 1,
                health_index: h,
                timestamp: 0,
            };
            encode_attestation(&att)[130..194].to_string()
        };
        assert_eq!(word3(f64::NAN), format!("{:064x}", 0));
        assert_eq!(word3(-5.0), format!("{:064x}", 0));
        assert_eq!(word3(f64::NEG_INFINITY), format!("{:064x}", 0));
        assert_eq!(word3(f64::INFINITY), format!("{:064x}", u64::MAX));
        assert_eq!(word3(0.0), format!("{:064x}", 0));
    }

    #[tokio::test]
    async fn dispatch_preview_times_out_on_silent_endpoint() {
        // Server that accepts and never replies: preview must error via
        // client timeout, not hang the pipeline forever.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(300))
            .build()
            .unwrap();
        let att = TelemetryAttestation::now("n", 1, 1.0);
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            dispatch_preview(&client, &format!("http://{addr}"), "0x0", &att),
        )
        .await
        .expect("dispatch_preview hung past its client timeout");
        assert!(res.is_err());
    }

    #[test]
    fn encode_attestation_changes_with_node_id() {
        let a = TelemetryAttestation {
            node_id: "node-a".to_string(),
            generation: 1,
            health_index: 1.0,
            timestamp: 100,
        };
        let b = TelemetryAttestation {
            node_id: "node-b".to_string(),
            generation: 1,
            health_index: 1.0,
            timestamp: 100,
        };
        assert_ne!(encode_attestation(&a), encode_attestation(&b));
    }
}
