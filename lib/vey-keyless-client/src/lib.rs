/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

mod error;
pub use error::KeylessClientError;

mod config;
pub use config::{KeylessClientConfig, KeylessPoolConfig, MultiplexedConnectionConfig};

mod connection;
pub use connection::{
    BoxKeylessReader, BoxKeylessWriter, KeylessConnector, KeylessStreamConnector,
    KeylessUpstreamConnection, MultiplexedConnection,
};

mod pool;
pub use pool::{
    KeylessAliveConnectionGuard, KeylessConnectionPool, KeylessConnectionPoolHandle,
    KeylessPoolRequest, KeylessPoolScaleHandle, KeylessPoolStats, KeylessReadyChannelGuard,
};

mod client;
pub use client::KeylessClient;

mod provider;
pub use provider::KeylessExternalKeyProvider;

#[cfg(feature = "yaml")]
pub mod global;
