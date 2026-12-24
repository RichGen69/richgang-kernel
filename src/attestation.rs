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

/// Hard bound on one preview round-trip.
pub const PREVIEW_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);
/// Hard bound on an RPC response body. eth_call results are small;
/// an endpoint streaming more than this is broken or hostile.
pub const MAX_RPC_RESPONSE_BYTES: usize = 1_048_576;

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
            // Per-request timeout is set in dispatch_preview, so
            // even this fallback client (builder failure, e.g. TLS
            // init) cannot wedge the pipeline unboundedly — the
            // old code silently lost its only timeout here.
            client: reqwest::Client::builder()
                .timeout(PREVIEW_TIMEOUT)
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
            'outer: loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        tracing::info!("[BRIDGE] cancellation requested, draining");
                        while rx.try_recv().is_ok() {}
                        break;
                    }
                    msg = rx.recv() => match msg {
                        Some(att) => {
                            // terminate() must interrupt an in-flight
                            // preview too, not wait out its timeout.
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    tracing::info!("[BRIDGE] cancelled mid-preview");
                                    break 'outer;
                                }
                                res = dispatch_preview(&client, &endpoint, &contract, &att, PREVIEW_TIMEOUT) => {
                                    if let Err(e) = res {
                                        tracing::error!(%e, "[BRIDGE] preview failed");
                                    }
                                }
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
/// Validate the preview target before any network I/O: http/https
/// endpoint with a host and NO embedded credentials (RPC URLs often
/// carry API keys; credentials in the URL would leak into error
/// messages and logs), and a well-formed contract address.
pub fn validate_preview_target(
    endpoint: &str,
    contract: &str,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let url = reqwest::Url::parse(endpoint)
        .map_err(|e| format!("invalid rpc endpoint: {e}"))?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err(format!("rpc endpoint scheme must be http/https, got {}", url.scheme()).into());
    }
    if url.host_str().is_none() {
        return Err("rpc endpoint has no host".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("rpc endpoint must not embed credentials".into());
    }
    let hex = contract.strip_prefix("0x").unwrap_or("");
    if hex.len() != 40 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err("contract address must be 0x + 40 hex characters".into());
    }
    Ok(())
}

async fn dispatch_preview(
    client: &reqwest::Client,
    endpoint: &str,
    contract: &str,
    att: &TelemetryAttestation,
    timeout: std::time::Duration,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    validate_preview_target(endpoint, contract)?;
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

    // without_url(): reqwest errors embed the request URL, and RPC
    // URLs commonly contain API keys in path/query. Errors are
    // logged by the pipeline; the key must not be.
    let mut resp = client
        .post(endpoint)
        .timeout(timeout)
        .json(&req)
        .send()
        .await
        .map_err(|e| e.without_url())?;
    if !resp.status().is_success() {
        return Err(format!("rpc http {}", resp.status()).into());
    }
    // Bounded body read: resp.json() would buffer without limit.
    let mut body_bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.without_url())? {
        if body_bytes.len() + chunk.len() > MAX_RPC_RESPONSE_BYTES {
            return Err(format!(
                "rpc response exceeds {MAX_RPC_RESPONSE_BYTES} bytes"
            )
            .into());
        }
        body_bytes.extend_from_slice(&chunk);
    }
    let body: serde_json::Value = serde_json::from_slice(&body_bytes)?;
    if let Some(err) = body.get("error") {
        if !err.is_null() {
            return Err(format!("rpc error: {err}").into());
        }
    }
    // A 200 with no result ({} / proxy error page as JSON) is not a
    // successful preview; eth_call returns a hex string result.
    match body.get("result") {
        Some(serde_json::Value::String(_)) => {}
        _ => return Err("rpc response missing string result".into()),
    }
    if let Some(id) = body.get("id") {
        if id.as_u64() != Some(1) {
            return Err(format!("rpc response id mismatch: {id}").into());
        }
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
    dispatch_preview(client, endpoint, contract, att, PREVIEW_TIMEOUT).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pipeline_shuts_down_on_terminate() {
        let bridge = StateBridgeSync::new("http://127.0.0.1:1", "0x0000000000000000000000000000000000000001");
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
        let bridge = StateBridgeSync::new("http://127.0.0.1:1", "0x0000000000000000000000000000000000000001");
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
            dispatch_preview(
                &client,
                &format!("http://{addr}"),
                "0x0000000000000000000000000000000000000001",
                &att,
                std::time::Duration::from_millis(300),
            ),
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

    const CONTRACT: &str = "0x0000000000000000000000000000000000000001";

    #[test]
    fn validate_preview_target_rejects_bad_targets() {
        assert!(validate_preview_target("https://rpc.example.com", CONTRACT).is_ok());
        assert!(validate_preview_target("file:///etc/passwd", CONTRACT).is_err());
        // Assembled at runtime so this file contains no literal
        // credential-shaped URL for secret scanners to flag.
        let cred_url = format!("https://{}:{}@rpc.example.com", "user", "pass");
        assert!(validate_preview_target(&cred_url, CONTRACT).is_err());
        assert!(validate_preview_target("not a url", CONTRACT).is_err());
        assert!(validate_preview_target("https://rpc.example.com", "0x0").is_err());
        assert!(validate_preview_target("https://rpc.example.com", "zzzz").is_err());
    }

    /// One-shot local HTTP server returning `body` (test double for
    /// the RPC endpoint; no external network).
    async fn serve_once(body: Vec<u8>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 8192];
            let _ = sock.read(&mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn dispatch_preview_requires_real_result() {
        let client = reqwest::Client::new();
        let att = TelemetryAttestation::now("n", 1, 1.0);
        // 200 + {} is not a successful preview.
        let url = serve_once(b"{}".to_vec()).await;
        assert!(dispatch_preview(&client, &url, CONTRACT, &att, PREVIEW_TIMEOUT)
            .await
            .is_err());
        // Proper eth_call result passes.
        let url = serve_once(
            br#"{"jsonrpc":"2.0","id":1,"result":"0x"}"#.to_vec(),
        )
        .await;
        assert!(dispatch_preview(&client, &url, CONTRACT, &att, PREVIEW_TIMEOUT)
            .await
            .is_ok());
        // RPC error object fails.
        let url = serve_once(
            br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"revert"}}"#
                .to_vec(),
        )
        .await;
        assert!(dispatch_preview(&client, &url, CONTRACT, &att, PREVIEW_TIMEOUT)
            .await
            .is_err());
    }

    #[tokio::test]
    async fn dispatch_preview_caps_response_body() {
        let client = reqwest::Client::new();
        let att = TelemetryAttestation::now("n", 1, 1.0);
        let url = serve_once(vec![b'a'; MAX_RPC_RESPONSE_BYTES + 1]).await;
        let res = dispatch_preview(&client, &url, CONTRACT, &att, PREVIEW_TIMEOUT).await;
        assert!(res.is_err());
    }

    #[tokio::test]
    async fn terminate_interrupts_in_flight_preview() {
        // Silent endpoint + 10s preview timeout: terminate() must
        // still stop the pipeline promptly.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let bridge = StateBridgeSync::new(format!("http://{addr}"), CONTRACT);
        let (tx, rx) = mpsc::channel::<TelemetryAttestation>(8);
        let handle = bridge.spawn_pipeline(rx);
        tx.send(TelemetryAttestation::now("n", 1, 1.0)).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        bridge.terminate();
        tokio::time::timeout(std::time::Duration::from_secs(3), handle)
            .await
            .expect("terminate() waited out the in-flight preview timeout")
            .unwrap();
    }
}
