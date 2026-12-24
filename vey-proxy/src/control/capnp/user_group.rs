/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::rc::Rc;
use std::str::FromStr;

use anyhow::anyhow;

use vey_types::metrics::NodeName;

use vey_proxy_proto::user_group_capnp::user_group_control;

use super::set_operation_result;
use crate::auth::UserGroup;

pub(super) struct UserGroupControlImpl {
    user_group: UserGroup,
}

impl UserGroupControlImpl {
    pub(super) fn new_client(name: &str) -> anyhow::Result<user_group_control::Client> {
        let name =
            NodeName::from_str(name).map_err(|e| anyhow!("invalid user group name {name}: {e}"))?;
        let user_group =
            crate::auth::get(&name).ok_or_else(|| anyhow!("no user group {name} found"))?;
        Ok(capnp_rpc::new_client(UserGroupControlImpl { user_group }))
    }
}

impl user_group_control::Server for UserGroupControlImpl {
    async fn list_static_user(
        self: Rc<Self>,
        _params: user_group_control::ListStaticUserParams,
        mut results: user_group_control::ListStaticUserResults,
    ) -> capnp::Result<()> {
        let v = self.user_group.all_static_users();
        let mut builder = results.get().init_result(v.len() as u32);
        for (i, name) in v.into_iter().enumerate() {
            builder.set(i as u32, name);
        }
        Ok(())
    }

    async fn list_dynamic_user(
        self: Rc<Self>,
        _params: user_group_control::ListDynamicUserParams,
        mut results: user_group_control::ListDynamicUserResults,
    ) -> capnp::Result<()> {
        let v = self.user_group.all_dynamic_users();
        let mut builder = results.get().init_result(v.len() as u32);
        for (i, name) in v.iter().enumerate() {
            builder.set(i as u32, name);
        }
        Ok(())
    }

    async fn publish_dynamic_user(
        self: Rc<Self>,
        params: user_group_control::PublishDynamicUserParams,
        mut results: user_group_control::PublishDynamicUserResults,
    ) -> capnp::Result<()> {
        let user_group = self.user_group.clone();
        let contents = params.get()?.get_contents()?.to_str()?;
        let r = user_group.publish_dynamic_users(contents).await;
        set_operation_result(results.get().init_result(), r);
        Ok(())
    }
}
