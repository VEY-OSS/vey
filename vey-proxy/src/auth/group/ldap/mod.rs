/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::collections::hash_map::Entry;
use std::sync::Arc;

use ahash::AHashMap;
use arc_swap::ArcSwapOption;
use arcstr::ArcStr;
use jiff::Timestamp;

use vey_types::auth::{Password, UserAuthError};
use vey_types::metrics::{MetricTagMap, NodeName};

use super::BaseUserGroup;
use crate::auth::{UnmanagedUserMap, User, UserContext, UserType};
use crate::config::auth::{LdapUserGroupConfig, UserGroupConfig};

mod protocol;
use protocol::{LdapMessageReceiver, SimpleBindRequestEncoder};

mod pool;
use pool::{LdapAuthPool, LdapAuthPoolHandle};

pub(crate) struct LdapUserGroup {
    base: BaseUserGroup<LdapUserGroupConfig>,
    pool_handle: LdapAuthPoolHandle,
    unmanaged_users: Arc<UnmanagedUserMap>,
}

impl LdapUserGroup {
    pub(super) fn base(&self) -> &BaseUserGroup<LdapUserGroupConfig> {
        &self.base
    }

    pub(super) fn foreach_user<F>(&self, mut f: F)
    where
        F: FnMut(&str, &Arc<User>),
    {
        self.base.foreach_user(&mut f);
        let unmanaged_users = self.unmanaged_users.lock().unwrap();
        for (name, user) in unmanaged_users.iter() {
            f(name, user);
        }
    }

    pub(super) fn clone_config(&self) -> LdapUserGroupConfig {
        (*self.base.config).clone()
    }

    fn new(base: BaseUserGroup<LdapUserGroupConfig>) -> anyhow::Result<Self> {
        let pool_handle = LdapAuthPool::create(base.config.clone())?;
        Ok(LdapUserGroup {
            base,
            pool_handle,
            unmanaged_users: Arc::new(UnmanagedUserMap::new(AHashMap::new())),
        })
    }

    pub(super) async fn new_with_config(config: LdapUserGroupConfig) -> anyhow::Result<Arc<Self>> {
        let base = BaseUserGroup::new_with_config(config).await?;
        Self::new(base).map(Arc::new)
    }

    pub(super) fn reload(&self, config: LdapUserGroupConfig) -> anyhow::Result<Arc<Self>> {
        let base = self.base.reload(config)?;
        let group = Self::new(base)?;
        if let Some(unmanaged_user_config) = &group.base.config.unmanaged_user {
            let datetime_now = Timestamp::now();
            let mut new_unmanaged_users = self.unmanaged_users.lock().unwrap().clone();
            new_unmanaged_users.retain(|name, _| group.base.get_named_user(name).is_none());
            for user in new_unmanaged_users.values_mut() {
                *user = Arc::new(user.new_for_reload(unmanaged_user_config, &datetime_now)?);
            }
            for user in new_unmanaged_users.values() {
                user.commit_reload_shared_state();
            }
            *group.unmanaged_users.lock().unwrap() = new_unmanaged_users;
        }
        Ok(Arc::new(group))
    }

    pub(super) async fn check_user_with_password(
        &self,
        username: &str,
        password: &Password,
        server_name: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Result<UserContext, UserAuthError> {
        match &self.base.config.unmanaged_user {
            Some(unmanaged_user_config) => {
                self.pool_handle
                    .check_username_password(username, password)
                    .await?;

                if let Some((user, user_type)) = self.base.get_named_user(username) {
                    return UserContext::new_with_local_policy(
                        Some(username.into()),
                        user,
                        user_type,
                        server_name,
                        server_extra_tags,
                    );
                }

                let mut ht = self.unmanaged_users.lock().unwrap();
                match ht.entry(username.into()) {
                    Entry::Occupied(o) => {
                        let user = o.get().clone();
                        UserContext::new_with_local_policy(
                            Some(username.into()),
                            user.clone(),
                            UserType::Unmanaged,
                            server_name,
                            server_extra_tags,
                        )
                    }
                    Entry::Vacant(v) => {
                        let username = ArcStr::from(username);

                        let user = User::new_unmanaged(
                            &username,
                            self.base.config.basic_config().name(),
                            unmanaged_user_config,
                        )
                        .map_err(|_| UserAuthError::NoSuchUser)?;
                        let user = Arc::new(user);

                        v.insert(user.clone());

                        UserContext::new_with_local_policy(
                            Some(username),
                            user.clone(),
                            UserType::Unmanaged,
                            server_name,
                            server_extra_tags,
                        )
                    }
                }
            }
            None => {
                if let Some((user, user_type)) = self.base.get_user(username) {
                    self.pool_handle
                        .check_username_password(username, password)
                        .await?;
                    UserContext::new_with_local_policy(
                        Some(username.into()),
                        user,
                        user_type,
                        server_name,
                        server_extra_tags,
                    )
                } else {
                    Err(UserAuthError::NoSuchUser)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use arc_swap::ArcSwapOption;
    use saphyr::{LoadableYamlNode, Yaml};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use vey_types::auth::{Password, UserAuthError};
    use vey_types::metrics::NodeName;

    use super::*;
    use crate::config::auth::LdapUserGroupConfig;

    #[derive(Clone, Copy)]
    enum MockBindAction {
        Success,
        Denied,
        Hang,
        HangThenSuccess,
    }

    async fn spawn_mock_ldap(action: MockBindAction) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let nth = accepted.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    loop {
                        let Ok(n) = stream.read(&mut buf).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        if n < 5 || buf[0] != 0x30 || buf[2] != 0x02 {
                            continue;
                        }
                        // Unbind is 0x42; ignore it and keep the connection.
                        if n >= 6 && buf[5] == 0x42 {
                            continue;
                        }
                        let message_id = buf[4];
                        let hang = match action {
                            MockBindAction::Hang => true,
                            MockBindAction::HangThenSuccess => nth == 0,
                            MockBindAction::Success | MockBindAction::Denied => false,
                        };
                        if hang {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            return;
                        }
                        let result_code = match action {
                            MockBindAction::Denied => 0x31,
                            _ => 0x00,
                        };
                        let response = [
                            0x30,
                            0x0c,
                            0x02,
                            0x01,
                            message_id,
                            0x61,
                            0x07,
                            0x0a,
                            0x01,
                            result_code,
                            0x04,
                            0x00,
                            0x04,
                            0x00,
                        ];
                        if stream.write_all(&response).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    async fn ldap_group(name: &str, port: u16) -> Arc<LdapUserGroup> {
        let yaml = format!(
            concat!(
                "name: {name}\n",
                "ldap_url: ldap://127.0.0.1:{port}/dc=example,dc=com\n",
                "response_timeout: 200ms\n",
                "queue_wait_timeout: 3s\n",
                "connection_pool:\n",
                "  min_idle_count: 1\n",
                "  max_idle_count: 2\n",
                "static_users:\n",
                "  - name: alice\n",
            ),
            name = name,
            port = port,
        );
        let docs = Yaml::load_from_str(&yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        let config = LdapUserGroupConfig::parse(map, None).unwrap();
        LdapUserGroup::new_with_config(config).await.unwrap()
    }

    async fn check_alice(group: &LdapUserGroup) -> Result<(), UserAuthError> {
        let server = NodeName::new_static("test-server");
        let tags = Arc::new(ArcSwapOption::new(None));
        let password = Password::from_original("secret").unwrap();
        group
            .check_user_with_password("alice", &password, &server, &tags)
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn bind_success_accepts_user() {
        let port = spawn_mock_ldap(MockBindAction::Success).await;
        let group = ldap_group("ldap-bind-ok", port).await;
        check_alice(&group).await.unwrap();
    }

    #[tokio::test]
    async fn bind_denied_is_token_not_match() {
        let port = spawn_mock_ldap(MockBindAction::Denied).await;
        let group = ldap_group("ldap-bind-denied", port).await;
        assert!(matches!(
            check_alice(&group).await,
            Err(UserAuthError::TokenNotMatch)
        ));
    }

    #[tokio::test]
    async fn bind_response_timeout_is_remote_timeout() {
        let port = spawn_mock_ldap(MockBindAction::Hang).await;
        let group = ldap_group("ldap-bind-timeout", port).await;
        assert!(matches!(
            check_alice(&group).await,
            Err(UserAuthError::RemoteTimeout)
        ));
    }

    #[tokio::test]
    async fn bind_response_timeout_retries_once() {
        let port = spawn_mock_ldap(MockBindAction::HangThenSuccess).await;
        let group = ldap_group("ldap-bind-retry", port).await;
        check_alice(&group).await.unwrap();
    }

    #[tokio::test]
    async fn reload_keeps_cached_unmanaged_user() {
        let port = spawn_mock_ldap(MockBindAction::Success).await;
        let yaml = format!(
            concat!(
                "name: ldap-unmanaged-reload\n",
                "ldap_url: ldap://127.0.0.1:{port}/dc=example,dc=com\n",
                "connection_pool:\n",
                "  min_idle_count: 1\n",
                "  max_idle_count: 2\n",
                "unmanaged_user:\n",
                "  name: unmanaged\n",
                "  request_max_alive: 22\n",
            ),
            port = port,
        );
        let docs = Yaml::load_from_str(&yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        let config = LdapUserGroupConfig::parse(map, None).unwrap();
        let group = LdapUserGroup::new_with_config(config).await.unwrap();
        let server = NodeName::new_static("test-server");
        let tags = Arc::new(ArcSwapOption::new(None));
        let password = Password::from_original("secret").unwrap();

        group
            .check_user_with_password("bob", &password, &server, &tags)
            .await
            .unwrap();

        let reload_yaml = format!(
            concat!(
                "name: ldap-unmanaged-reload\n",
                "ldap_url: ldap://127.0.0.1:{port}/dc=example,dc=com\n",
                "connection_pool:\n",
                "  min_idle_count: 1\n",
                "  max_idle_count: 2\n",
                "unmanaged_user:\n",
                "  name: unmanaged\n",
                "  request_max_alive: 44\n",
            ),
            port = port,
        );
        let docs = Yaml::load_from_str(&reload_yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        let reload_config = LdapUserGroupConfig::parse(map, None).unwrap();
        let group = group.reload(reload_config).unwrap();

        let mut names = Vec::new();
        group.foreach_user(|name, _| names.push(name.to_owned()));
        assert_eq!(names, vec!["bob".to_owned()]);

        let unmanaged = group
            .check_user_with_password("bob", &password, &server, &tags)
            .await
            .unwrap();
        assert_eq!(unmanaged.user_config().request_alive_max, 44);
    }
}
