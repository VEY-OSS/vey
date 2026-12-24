/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use anyhow::Context;
use serde_json::Value;

use vey_types::acl::{AclAction, AclUserAgentRule};

use super::AclRuleJsonParser;

impl AclRuleJsonParser for AclUserAgentRule {
    #[inline]
    fn get_default_found_action(&self) -> AclAction {
        AclAction::Forbid
    }

    #[inline]
    fn set_missed_action(&mut self, action: AclAction) {
        self.set_missed_action(action);
    }

    fn add_rule_for_action(&mut self, action: AclAction, value: &Value) -> anyhow::Result<()> {
        let ua_name = crate::value::as_ascii(value)
            .context("user-agent name should be valid ascii string")?;
        self.add_ua_name(ua_name.as_str(), action);
        Ok(())
    }
}

pub fn as_user_agent_rule(value: &Value) -> anyhow::Result<AclUserAgentRule> {
    let mut builder = AclUserAgentRule::new(AclAction::Permit);
    builder.parse(value)?;
    Ok(builder)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn list_form_forbids_matched_user_agent() {
        let rule = as_user_agent_rule(&json!(["curl", "wget"])).unwrap();

        let (found, action) = rule.check("curl/8.0.0");
        assert!(found);
        assert_eq!(action, AclAction::Forbid);

        let (found, action) = rule.check("Mozilla/5.0");
        assert!(!found);
        assert_eq!(action, AclAction::Permit);
    }

    #[test]
    fn map_form_keeps_explicit_actions() {
        let rule = as_user_agent_rule(&json!({
            "default": "forbid",
            "permit": ["Mozilla"]
        }))
        .unwrap();

        let (found, action) = rule.check("Mozilla/5.0");
        assert!(found);
        assert_eq!(action, AclAction::Permit);

        let (found, action) = rule.check("curl/8.0.0");
        assert!(!found);
        assert_eq!(action, AclAction::Forbid);
    }
}
