/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use anyhow::{Context, anyhow};
use serde_json::Value;

use vey_types::net::ConnectionPoolConfig;

pub fn update_connection_pool_config(
    config: &mut ConnectionPoolConfig,
    value: &Value,
) -> anyhow::Result<()> {
    if let Value::Object(map) = value {
        for (k, v) in map {
            match crate::key::normalize(k).as_str() {
                "check_interval" => {
                    let interval = crate::humanize::as_duration(v)
                        .context(format!("invalid humanize duration value for key {k}"))?;
                    config.set_check_interval(interval);
                }
                "max_idle_count" => {
                    let count = crate::value::as_usize(v)?;
                    config.set_max_idle_count(count);
                }
                "min_idle_count" => {
                    let count = crate::value::as_usize(v)?;
                    config.set_min_idle_count(count);
                }
                "idle_timeout" => {
                    let timeout = crate::humanize::as_duration(v)
                        .context(format!("invalid humanize duration value for key {k}"))?;
                    config.set_idle_timeout(timeout);
                }
                _ => return Err(anyhow!("invalid key {k}")),
            }
        }
        Ok(())
    } else {
        Err(anyhow!(
            "json value type for 'ConnectionPoolConfig' should be 'map'"
        ))
    }
}

pub fn as_connection_pool_config(value: &Value) -> anyhow::Result<ConnectionPoolConfig> {
    let mut config = ConnectionPoolConfig::default();
    update_connection_pool_config(&mut config, value)?;
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn as_connection_pool_config_ok() {
        let value = json!({
            "check_interval": "30s",
            "max_idle_count": 100,
            "min_idle_count": 10,
            "idle_timeout": "5m"
        });
        let config = as_connection_pool_config(&value).unwrap();
        assert_eq!(config.check_interval().as_secs(), 30);
        assert_eq!(config.max_idle_count(), 100);
        assert_eq!(config.min_idle_count(), 10);
        assert_eq!(config.idle_timeout().as_secs(), 300);

        let value = json!({
            "max_idle_count": 50,
            "idle_timeout": "1h"
        });
        let config = as_connection_pool_config(&value).unwrap();
        assert_eq!(config.max_idle_count(), 50);
        assert_eq!(config.idle_timeout().as_secs(), 3600);

        let value = json!({
            "CHECK_INTERVAL": "15s",
            "MAX_IDLE_COUNT": 200
        });
        let config = as_connection_pool_config(&value).unwrap();
        assert_eq!(config.check_interval().as_secs(), 15);
        assert_eq!(config.max_idle_count(), 200);

        let value = json!({
            "min_idle_count": 0,
            "idle_timeout": "0s"
        });
        let config = as_connection_pool_config(&value).unwrap();
        assert_eq!(config.min_idle_count(), 0);
        assert_eq!(config.idle_timeout().as_secs(), 0);
    }

    #[test]
    fn as_connection_pool_config_err() {
        let value = json!({ "invalid_key": "value" });
        assert!(as_connection_pool_config(&value).is_err());

        let value = json!(["array_item"]);
        assert!(as_connection_pool_config(&value).is_err());

        let value = json!("just a string");
        assert!(as_connection_pool_config(&value).is_err());

        let value = json!({ "check_interval": "30seconds" });
        assert!(as_connection_pool_config(&value).is_err());

        let value = json!({ "max_idle_count": -10 });
        assert!(as_connection_pool_config(&value).is_err());
    }
}
