//! Bitcoin connection and block-observer settings.

use std::{
    fmt,
    num::{NonZeroU32, NonZeroU64},
};

use serde::{Deserialize, Serialize};
use strata_retry::RetryConfig;

use crate::retry::RequestRetryConfig;

const DEFAULT_REQUEST_TIMEOUT_S: u64 = 30;
const DEFAULT_POLL_INTERVAL_S: u64 = 10;
const DEFAULT_BLOCKS_PER_BATCH: u32 = 64;
const DEFAULT_REORG_SAFE_DEPTH: u32 = 6;

/// Bitcoin Core RPC connection settings.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BitcoinConfig {
    /// JSON-RPC endpoint, without embedded credentials.
    rpc_url: String,

    /// Bitcoin Core RPC username.
    rpc_user: String,

    /// Bitcoin Core RPC password.
    rpc_password: String,

    /// Timeout for an individual RPC attempt.
    #[serde(default = "default_request_timeout_s")]
    request_timeout_s: NonZeroU64,

    /// Bounded RPC request retries.
    #[serde(default)]
    retry: RequestRetryConfig,
}

impl BitcoinConfig {
    pub fn rpc_url(&self) -> &str {
        &self.rpc_url
    }

    pub fn rpc_user(&self) -> &str {
        &self.rpc_user
    }

    pub fn rpc_password(&self) -> &str {
        &self.rpc_password
    }

    pub fn request_timeout_s(&self) -> u64 {
        self.request_timeout_s.get()
    }

    pub fn retry_policy(&self) -> RetryConfig {
        self.retry.policy()
    }
}

impl fmt::Debug for BitcoinConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BitcoinConfig")
            .field("rpc_url", &self.rpc_url)
            .field("rpc_user", &"[REDACTED]")
            .field("rpc_password", &"[REDACTED]")
            .field("request_timeout_s", &self.request_timeout_s)
            .field("retry", &self.retry)
            .finish()
    }
}

/// Bitcoin block-observer settings.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BitcoinObserverConfig {
    /// Canonical-chain reconciliation interval.
    #[serde(default = "default_poll_interval_s")]
    poll_interval_s: NonZeroU64,

    /// Maximum blocks processed per batch.
    #[serde(default = "default_blocks_per_batch")]
    blocks_per_batch: NonZeroU32,

    /// Maximum reorganization depth, in blocks, that observation can roll back.
    #[serde(default = "default_reorg_safe_depth")]
    reorg_safe_depth: NonZeroU32,
}

impl BitcoinObserverConfig {
    pub fn poll_interval_s(&self) -> u64 {
        self.poll_interval_s.get()
    }

    pub fn blocks_per_batch(&self) -> u32 {
        self.blocks_per_batch.get()
    }

    pub fn reorg_safe_depth(&self) -> NonZeroU32 {
        self.reorg_safe_depth
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_blocks_per_batch(mut self, blocks_per_batch: NonZeroU32) -> Self {
        self.blocks_per_batch = blocks_per_batch;
        self
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn with_reorg_safe_depth(mut self, reorg_safe_depth: NonZeroU32) -> Self {
        self.reorg_safe_depth = reorg_safe_depth;
        self
    }
}

fn default_request_timeout_s() -> NonZeroU64 {
    NonZeroU64::new(DEFAULT_REQUEST_TIMEOUT_S).expect("nonzero timeout")
}

fn default_poll_interval_s() -> NonZeroU64 {
    NonZeroU64::new(DEFAULT_POLL_INTERVAL_S).expect("nonzero interval")
}

fn default_blocks_per_batch() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_BLOCKS_PER_BATCH).expect("nonzero batch")
}

fn default_reorg_safe_depth() -> NonZeroU32 {
    NonZeroU32::new(DEFAULT_REORG_SAFE_DEPTH).expect("nonzero reorganization depth")
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::{BitcoinConfig, BitcoinObserverConfig};

    fn make_bitcoin_toml() -> &'static str {
        r#"rpc_url = "http://127.0.0.1:18443"
rpc_user = "test-rpc-user"
rpc_password = "test-rpc-password""#
    }

    #[test]
    fn bitcoin_config_parses_request_overrides() {
        let input = format!(
            "{}\nrequest_timeout_s = 7\n[retry]\nmax_retries = 1\nbase_delay_ms = 10\nmax_delay_ms = 20",
            make_bitcoin_toml()
        );
        let config: BitcoinConfig = toml::from_str(&input).expect("Bitcoin connection settings");

        assert_eq!(config.rpc_url(), "http://127.0.0.1:18443");
        assert_eq!(config.request_timeout_s(), 7);
        let retry = config.retry_policy();
        assert_eq!(retry.max_retries, 1);
        assert_eq!(retry.base_delay_ms, 10);
        assert_eq!(retry.max_delay_ms, 20);
    }

    #[test]
    fn bitcoin_config_uses_request_defaults() {
        let config: BitcoinConfig = toml::from_str(make_bitcoin_toml()).expect("Bitcoin config");
        assert_eq!(config.request_timeout_s(), 30);
        let retry = config.retry_policy();
        assert_eq!(retry.max_retries, 3);
        assert_eq!(retry.base_delay_ms, 2_000);
        assert_eq!(retry.max_delay_ms, 5_000);
    }

    #[test]
    fn bitcoin_config_rejects_unknown_fields() {
        let input = format!("{}\nunexpected = true", make_bitcoin_toml());
        let error = toml::from_str::<BitcoinConfig>(&input).expect_err("unknown connection field");
        assert!(error.to_string().contains("unknown field `unexpected`"));
    }

    #[test]
    fn bitcoin_config_preserves_credentials() {
        let config: BitcoinConfig = toml::from_str(make_bitcoin_toml()).expect("Bitcoin config");
        let serialized = toml::to_string(&config).expect("serialize Bitcoin config");
        let restored: BitcoinConfig = toml::from_str(&serialized).expect("restore Bitcoin config");
        assert_eq!(restored.rpc_user(), "test-rpc-user");
        assert_eq!(restored.rpc_password(), "test-rpc-password");
    }

    #[test]
    fn bitcoin_config_redacts_credentials_in_debug() {
        let config: BitcoinConfig = toml::from_str(make_bitcoin_toml()).expect("Bitcoin config");
        let debug = format!("{config:?}");
        assert!(!debug.contains(config.rpc_user()));
        assert!(!debug.contains(config.rpc_password()));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn bitcoin_config_requires_username() {
        let input = r#"rpc_url = "http://127.0.0.1:18443"
rpc_password = "test-rpc-password""#;
        let error = toml::from_str::<BitcoinConfig>(input).expect_err("missing username");
        assert!(error.to_string().contains("missing field `rpc_user`"));
    }

    #[test]
    fn bitcoin_config_requires_password() {
        let input = r#"rpc_url = "http://127.0.0.1:18443"
rpc_user = "test-rpc-user""#;
        let error = toml::from_str::<BitcoinConfig>(input).expect_err("missing password");
        assert!(error.to_string().contains("missing field `rpc_password`"));
    }

    #[test]
    fn bitcoin_config_rejects_zero_request_timeout() {
        let input = format!("{}\nrequest_timeout_s = 0", make_bitcoin_toml());
        assert!(toml::from_str::<BitcoinConfig>(&input).is_err());
    }

    #[test]
    fn bitcoin_observer_config_uses_scan_defaults() {
        let config: BitcoinObserverConfig = toml::from_str("").expect("observer defaults");
        assert_eq!(config.poll_interval_s(), 10);
        assert_eq!(config.blocks_per_batch(), 64);
        assert_eq!(
            config.reorg_safe_depth(),
            NonZeroU32::new(6).expect("nonzero depth")
        );
    }

    #[test]
    fn bitcoin_observer_config_preserves_scan_overrides() {
        let config: BitcoinObserverConfig =
            toml::from_str("poll_interval_s = 2\nblocks_per_batch = 8\nreorg_safe_depth = 12")
                .expect("observer overrides");
        assert_eq!(config.poll_interval_s(), 2);
        assert_eq!(config.blocks_per_batch(), 8);
        assert_eq!(
            config.reorg_safe_depth(),
            NonZeroU32::new(12).expect("nonzero depth")
        );
    }

    #[test]
    fn bitcoin_observer_config_rejects_unknown_fields() {
        let error = toml::from_str::<BitcoinObserverConfig>("unexpected = true")
            .expect_err("unknown observer field");
        assert!(error.to_string().contains("unknown field `unexpected`"));
    }

    #[test]
    fn bitcoin_observer_config_rejects_zero_poll_interval() {
        assert!(toml::from_str::<BitcoinObserverConfig>("poll_interval_s = 0").is_err());
    }

    #[test]
    fn bitcoin_observer_config_rejects_zero_batch_size() {
        assert!(toml::from_str::<BitcoinObserverConfig>("blocks_per_batch = 0").is_err());
    }

    #[test]
    fn bitcoin_observer_config_rejects_zero_reorg_depth() {
        assert!(toml::from_str::<BitcoinObserverConfig>("reorg_safe_depth = 0").is_err());
    }
}
