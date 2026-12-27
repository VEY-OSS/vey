/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::net::SocketAddr;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

use ahash::AHashMap;
use anyhow::anyhow;
use arc_swap::{ArcSwap, ArcSwapOption};
use arcstr::ArcStr;
use jiff::Timestamp;
use log::{info, warn};
use tokio::sync::{Mutex, mpsc, oneshot};
use uuid::Uuid;

use vey_types::auth::{Password, UserAuthError};
use vey_types::metrics::{MetricTagMap, NodeName};

use super::{User, UserContext, UserType, source};
use crate::config::auth::{AnyUserGroupConfig, UserConfig, UserGroupConfig};

mod basic;
pub(crate) use basic::BasicUserGroup;

mod facts;
pub(crate) use facts::FactsUserGroup;

mod ldap;
pub(crate) use ldap::LdapUserGroup;

#[cfg(feature = "python")]
mod python_basic;
#[cfg(feature = "python")]
pub(crate) use python_basic::PythonBasicUserGroup;

#[derive(Clone)]
pub(crate) enum UserGroup {
    Basic(Arc<BasicUserGroup>),
    Facts(Arc<FactsUserGroup>),
    Ldap(Arc<LdapUserGroup>),
    #[cfg(feature = "python")]
    PythonBasic(Arc<PythonBasicUserGroup>),
}

impl UserGroup {
    pub(crate) fn r#type(&self) -> &'static str {
        match self {
            UserGroup::Basic(v) => v.base().r#type(),
            UserGroup::Facts(v) => v.base().r#type(),
            UserGroup::Ldap(v) => v.base().r#type(),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().r#type(),
        }
    }

    pub(crate) fn name(&self) -> &NodeName {
        match self {
            UserGroup::Basic(v) => v.base().name(),
            UserGroup::Facts(v) => v.base().name(),
            UserGroup::Ldap(v) => v.base().name(),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().name(),
        }
    }

    pub(super) fn clone_config(&self) -> AnyUserGroupConfig {
        match self {
            UserGroup::Basic(v) => {
                let c = v.clone_config();
                AnyUserGroupConfig::Basic(c)
            }
            UserGroup::Facts(v) => {
                let c = v.clone_config();
                AnyUserGroupConfig::Facts(c)
            }
            UserGroup::Ldap(v) => {
                let c = v.clone_config();
                AnyUserGroupConfig::Ldap(c)
            }
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => {
                let c = v.clone_config();
                AnyUserGroupConfig::PythonBasic(c)
            }
        }
    }

    pub(super) fn new_no_config(name: &NodeName) -> Self {
        let group = BasicUserGroup::new_no_config(name);
        UserGroup::Basic(group)
    }

    pub(super) async fn new_with_config(config: AnyUserGroupConfig) -> anyhow::Result<Self> {
        match config {
            AnyUserGroupConfig::Basic(c) => {
                let group = BasicUserGroup::new_with_config(c).await?;
                Ok(UserGroup::Basic(group))
            }
            AnyUserGroupConfig::Facts(c) => {
                let group = FactsUserGroup::new_with_config(c).await?;
                Ok(UserGroup::Facts(group))
            }
            AnyUserGroupConfig::Ldap(c) => {
                let group = LdapUserGroup::new_with_config(c).await?;
                Ok(UserGroup::Ldap(group))
            }
            #[cfg(feature = "python")]
            AnyUserGroupConfig::PythonBasic(c) => {
                let group = PythonBasicUserGroup::new_with_config(c).await?;
                Ok(UserGroup::PythonBasic(group))
            }
        }
    }

    pub(super) fn reload(&self, config: AnyUserGroupConfig) -> anyhow::Result<Self> {
        match (self, config) {
            (UserGroup::Basic(g), AnyUserGroupConfig::Basic(c)) => {
                let group = g.reload(c)?;
                Ok(UserGroup::Basic(group))
            }
            (UserGroup::Facts(g), AnyUserGroupConfig::Facts(c)) => {
                let group = g.reload(c)?;
                Ok(UserGroup::Facts(group))
            }
            (UserGroup::Ldap(g), AnyUserGroupConfig::Ldap(c)) => {
                let group = g.reload(c)?;
                Ok(UserGroup::Ldap(group))
            }
            #[cfg(feature = "python")]
            (UserGroup::PythonBasic(g), AnyUserGroupConfig::PythonBasic(c)) => {
                let group = g.reload(c)?;
                Ok(UserGroup::PythonBasic(group))
            }
            (_, config) => Err(anyhow!(
                "reload user group {} type {} to {} is invalid",
                config.name(),
                self.r#type(),
                config.r#type(),
            )),
        }
    }

    pub(super) fn stop_fetch_job(&self) {
        match self {
            UserGroup::Basic(v) => v.base().stop_fetch_job(),
            UserGroup::Facts(v) => v.base().stop_fetch_job(),
            UserGroup::Ldap(v) => v.base().stop_fetch_job(),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().stop_fetch_job(),
        }
    }

    pub(crate) fn allow_anonymous(&self, client_addr: SocketAddr) -> bool {
        match self {
            UserGroup::Basic(v) => v.base().allow_anonymous(client_addr),
            UserGroup::Facts(v) => v.base().allow_anonymous(client_addr),
            UserGroup::Ldap(v) => v.base().allow_anonymous(client_addr),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().allow_anonymous(client_addr),
        }
    }

    pub(crate) fn get_anonymous_user(&self) -> Option<(Arc<User>, UserType)> {
        match self {
            UserGroup::Basic(v) => v.base().get_anonymous_user(),
            UserGroup::Facts(v) => v.base().get_anonymous_user(),
            UserGroup::Ldap(v) => v.base().get_anonymous_user(),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().get_anonymous_user(),
        }
    }

    pub(crate) fn get_named_user(&self, username: &str) -> Option<(Arc<User>, UserType)> {
        match self {
            UserGroup::Basic(v) => v.base().get_named_user(username),
            UserGroup::Facts(v) => v.base().get_named_user(username),
            UserGroup::Ldap(v) => v.base().get_named_user(username),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().get_named_user(username),
        }
    }

    pub(crate) fn tenant_user(&self, name: &NodeName) -> Option<(Arc<User>, UserType)> {
        if name.is_empty() {
            return None;
        }
        self.get_named_user(name.as_str())
    }

    pub(crate) fn foreach_user<F>(&self, f: F)
    where
        F: FnMut(&str, &Arc<User>),
    {
        match self {
            UserGroup::Basic(v) => v.base().foreach_user(f),
            UserGroup::Facts(v) => v.base().foreach_user(f),
            UserGroup::Ldap(v) => v.foreach_user(f),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.foreach_user(f),
        }
    }

    pub(crate) fn all_static_users(&self) -> Vec<&str> {
        match self {
            UserGroup::Basic(v) => v.base().all_static_users(),
            UserGroup::Facts(v) => v.base().all_static_users(),
            UserGroup::Ldap(v) => v.base().all_static_users(),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().all_static_users(),
        }
    }

    pub(crate) fn all_dynamic_users(&self) -> Vec<String> {
        match self {
            UserGroup::Basic(v) => v.base().all_dynamic_users(),
            UserGroup::Facts(v) => v.base().all_dynamic_users(),
            UserGroup::Ldap(v) => v.base().all_dynamic_users(),
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().all_dynamic_users(),
        }
    }

    pub(crate) async fn publish_dynamic_users(&self, contents: &str) -> anyhow::Result<()> {
        match self {
            UserGroup::Basic(v) => v.base().publish_dynamic_users(contents).await,
            UserGroup::Facts(v) => v.base().publish_dynamic_users(contents).await,
            UserGroup::Ldap(v) => v.base().publish_dynamic_users(contents).await,
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => v.base().publish_dynamic_users(contents).await,
        }
    }

    pub(super) async fn save_dynamic_users(
        &self,
        contents: &str,
        dynamic_config: Vec<UserConfig>,
        dynamic_key: Uuid,
    ) -> anyhow::Result<()> {
        match self {
            UserGroup::Basic(v) => {
                v.base()
                    .save_dynamic_users(contents, dynamic_config, Some(dynamic_key))
                    .await
            }
            UserGroup::Facts(v) => {
                v.base()
                    .save_dynamic_users(contents, dynamic_config, Some(dynamic_key))
                    .await?;
                v.rebuild_match_table();
                Ok(())
            }
            UserGroup::Ldap(v) => {
                v.base()
                    .save_dynamic_users(contents, dynamic_config, Some(dynamic_key))
                    .await
            }
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => {
                v.base()
                    .save_dynamic_users(contents, dynamic_config, Some(dynamic_key))
                    .await
            }
        }
    }

    pub(crate) async fn check_user_with_password(
        &self,
        username: &str,
        password: &Password,
        server_name: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Result<UserContext, UserAuthError> {
        match self {
            UserGroup::Basic(v) => v.base().check_user_with_password(
                username,
                password,
                server_name,
                server_extra_tags,
            ),
            UserGroup::Facts(_) => Err(UserAuthError::NoSuchUser),
            UserGroup::Ldap(v) => {
                v.check_user_with_password(username, password, server_name, server_extra_tags)
                    .await
            }
            #[cfg(feature = "python")]
            UserGroup::PythonBasic(v) => {
                v.check_user_with_password(username, password, server_name, server_extra_tags)
                    .await
            }
        }
    }
}

struct BaseUserGroup<T: UserGroupConfig> {
    config: Arc<T>,
    static_users: Arc<AHashMap<ArcStr, Arc<User>>>,
    dynamic_key: Uuid,
    dynamic_users: Arc<ArcSwap<AHashMap<ArcStr, Arc<User>>>>,
    /// Held from the start of a dynamic fetch until memory and the cache file are updated.
    /// Publish uses the same lock, so an in-flight fetch cannot overwrite a newer publish.
    dynamic_update_lock: Arc<Mutex<()>>,
    /// the job for dynamic fetch
    fetch_quit_sender: Option<mpsc::Sender<()>>,
    // the job for user expire check
    check_quit_sender: Option<oneshot::Sender<()>>,
    anonymous_user: Option<Arc<User>>,
}

impl<T: UserGroupConfig> Drop for BaseUserGroup<T> {
    fn drop(&mut self) {
        if let Some(sender) = self.check_quit_sender.take() {
            let _ = sender.send(());
        }
    }
}

impl<T> BaseUserGroup<T>
where
    T: UserGroupConfig + Send + Sync + 'static,
{
    fn r#type(&self) -> &'static str {
        self.config.r#type()
    }

    fn name(&self) -> &NodeName {
        self.config.basic_config().name()
    }

    fn new_without_users(config: T) -> Self {
        BaseUserGroup {
            config: Arc::new(config),
            static_users: Arc::new(AHashMap::new()),
            dynamic_key: Uuid::new_v4(),
            dynamic_users: Arc::new(ArcSwap::from_pointee(AHashMap::new())),
            dynamic_update_lock: Arc::new(Mutex::new(())),
            fetch_quit_sender: None,
            check_quit_sender: None,
            anonymous_user: None,
        }
    }

    async fn new_with_config(config: T) -> anyhow::Result<Self> {
        let basic_config = config.basic_config();

        let datetime_now = Timestamp::now();
        let mut users = AHashMap::new();
        for (username, user_config) in &basic_config.static_users {
            let user = User::new(basic_config.name(), user_config, &datetime_now)?;
            users.insert(username.clone(), Arc::new(user));
        }

        let anonymous_user = match &basic_config.anonymous_user {
            Some(user_config) => {
                let user = User::new(basic_config.name(), user_config, &datetime_now)?;
                Some(Arc::new(user))
            }
            None => None,
        };

        let mut group = Self::new_without_users(config);
        let basic_config = group.config.basic_config();

        group.static_users = Arc::new(users);
        if let Some(source) = &basic_config.dynamic_source {
            match source::load_initial_users(basic_config, source).await {
                Ok(cached_users) => {
                    if cached_users.is_empty() {
                        info!(
                            "no cached users found in user-group {}",
                            basic_config.name()
                        );
                    } else {
                        group.dynamic_users.store(Arc::new(cached_users));
                    }
                }
                Err(e) => warn!(
                    "failed to load cached dynamic users for user-group {}: {e:?}",
                    basic_config.name(),
                ),
            }
        }

        group.anonymous_user = anonymous_user;

        group.fetch_quit_sender = Some(source::new_fetch_job(
            group.config.clone(),
            group.dynamic_key,
            Arc::clone(&group.dynamic_update_lock),
        ));
        group.check_quit_sender = Some(source::new_check_job(
            basic_config.refresh_interval,
            group.static_users.clone(),
            group.dynamic_users.clone(),
            group.anonymous_user.clone(),
        ));

        Ok(group)
    }

    fn reload(&self, config: T) -> anyhow::Result<Self> {
        let basic_config = config.basic_config();

        let datetime_now = Timestamp::now();
        let mut static_users = AHashMap::new();
        for (username, user_config) in &basic_config.static_users {
            let user = if let Some(user) = self.static_users.get(username) {
                user.new_for_reload(user_config, &datetime_now)?
            } else {
                User::new(basic_config.name(), user_config, &datetime_now)?
            };
            static_users.insert(username.clone(), Arc::new(user));
        }

        let anonymous_user = match &basic_config.anonymous_user {
            Some(user_config) => {
                let user = if let Some(old) = &self.anonymous_user {
                    old.new_for_reload(user_config, &datetime_now)?
                } else {
                    User::new(basic_config.name(), user_config, &datetime_now)?
                };
                Some(Arc::new(user))
            }
            None => None,
        };

        for user in static_users.values() {
            user.commit_reload_shared_state();
        }
        if let Some(user) = &anonymous_user {
            user.commit_reload_shared_state();
        }

        let mut dynamic_users = AHashMap::new();
        if self.config.basic_config().dynamic_source.is_some()
            && basic_config.dynamic_source.is_some()
        {
            // keep old dynamic users, even if the source may change
            let users = self.dynamic_users.load();
            for (username, user) in users.iter() {
                dynamic_users.insert(username.clone(), Arc::clone(user));
            }
        }

        let mut group = Self::new_without_users(config);
        let basic_config = group.config.basic_config();

        group.static_users = Arc::new(static_users);
        if !dynamic_users.is_empty() {
            group.dynamic_users.store(Arc::new(dynamic_users));
        }

        group.anonymous_user = anonymous_user;

        group.fetch_quit_sender = Some(source::new_fetch_job(
            group.config.clone(),
            group.dynamic_key,
            Arc::clone(&group.dynamic_update_lock),
        ));
        group.check_quit_sender = Some(source::new_check_job(
            basic_config.refresh_interval,
            group.static_users.clone(),
            group.dynamic_users.clone(),
            group.anonymous_user.clone(),
        ));

        Ok(group)
    }

    async fn publish_dynamic_users(&self, contents: &str) -> anyhow::Result<()> {
        let _guard = self.dynamic_update_lock.lock().await;
        let doc = serde_json::Value::from_str(contents)
            .map_err(|e| anyhow!("the published contents is not valid json: {e}"))?;
        let users = UserConfig::parse_json_many(&doc)?;
        self.save_dynamic_users(contents, users, None).await
    }

    async fn save_dynamic_users(
        &self,
        contents: &str,
        dynamic_config: Vec<UserConfig>,
        dynamic_key: Option<Uuid>,
    ) -> anyhow::Result<()> {
        if let Some(key) = dynamic_key
            && key != self.dynamic_key
        {
            return Ok(());
        }

        let basic_config = self.config.basic_config();
        // we should avoid corrupt write at process exit
        if !basic_config.dynamic_cache.is_empty()
            && let Some(Err(e)) = crate::control::run_protected_io(write_dynamic_user_cache(
                &basic_config.dynamic_cache,
                contents,
            ))
            .await
        {
            warn!(
                "failed to cache dynamic users to file {} ({e:?}), this may lead to auth error during restart",
                basic_config.dynamic_cache.display()
            );
        }

        let datetime_now = Timestamp::now();
        let old_dynamic_users = self.dynamic_users.load();
        let mut new_dynamic_users = AHashMap::new();
        for user_config in dynamic_config {
            let user_config = Arc::new(user_config);
            let username = user_config.name();
            let user = if let Some(old_user) = old_dynamic_users.get(username) {
                old_user.new_for_reload(&user_config, &datetime_now)?
            } else {
                User::new(basic_config.name(), &user_config, &datetime_now)?
            };
            new_dynamic_users.insert(username.clone(), Arc::new(user));
        }

        for user in new_dynamic_users.values() {
            user.commit_reload_shared_state();
        }

        self.dynamic_users.store(Arc::new(new_dynamic_users));
        Ok(())
    }

    fn allow_anonymous(&self, client_addr: SocketAddr) -> bool {
        let Some(user) = &self.anonymous_user else {
            return false;
        };
        if user.is_expired() || user.block_and_delay().is_some() {
            return false;
        }
        user.check_anonymous_client_addr(client_addr).is_ok()
    }

    fn get_anonymous_user(&self) -> Option<(Arc<User>, UserType)> {
        self.anonymous_user
            .as_ref()
            .map(|user| (user.clone(), UserType::Anonymous))
    }

    pub(super) fn get_named_user(&self, username: &str) -> Option<(Arc<User>, UserType)> {
        if let Some(user) = self.static_users.get(username) {
            return Some((Arc::clone(user), UserType::Static));
        }

        let dynamic_users = self.dynamic_users.load();
        dynamic_users
            .get(username)
            .map(|user| (Arc::clone(user), UserType::Dynamic))
    }

    fn get_user(&self, username: &str) -> Option<(Arc<User>, UserType)> {
        self.get_named_user(username)
            .or_else(|| self.get_anonymous_user())
    }

    fn stop_fetch_job(&self) {
        if let Some(sender) = &self.fetch_quit_sender {
            let _ = sender.try_send(());
        }
    }

    pub(super) fn foreach_user<F>(&self, mut f: F)
    where
        F: FnMut(&str, &Arc<User>),
    {
        self.foreach_static_user(&mut f);
        self.foreach_dynamic_user(&mut f);
        if let Some(user) = &self.anonymous_user {
            f(user.name(), user);
        }
    }

    fn foreach_static_user<F>(&self, mut f: F)
    where
        F: FnMut(&str, &Arc<User>),
    {
        for (name, user) in self.static_users.iter() {
            f(name, user);
        }
    }

    fn foreach_dynamic_user<F>(&self, mut f: F)
    where
        F: FnMut(&str, &Arc<User>),
    {
        let dynamic_users = self.dynamic_users.load();
        for (name, user) in dynamic_users.iter() {
            f(name, user);
        }
    }

    fn all_static_users(&self) -> Vec<&str> {
        self.static_users.keys().map(|k| k.as_ref()).collect()
    }

    fn all_dynamic_users(&self) -> Vec<String> {
        let dynamic_users = self.dynamic_users.load();
        dynamic_users
            .keys()
            .map(|k| k.as_str().to_owned())
            .collect()
    }

    fn check_user_with_password(
        &self,
        username: &str,
        password: &Password,
        server_name: &NodeName,
        server_extra_tags: &Arc<ArcSwapOption<MetricTagMap>>,
    ) -> Result<UserContext, UserAuthError> {
        let Some((user, user_type)) = self.get_user(username) else {
            return Err(UserAuthError::NoSuchUser);
        };
        let user_ctx = UserContext::new(
            Some(username.into()),
            user,
            user_type,
            server_name,
            server_extra_tags,
        );
        user_ctx.check_password(password.as_original())?;
        Ok(user_ctx)
    }
}

async fn write_dynamic_user_cache(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true);
    #[cfg(unix)]
    {
        options.mode(0o600);
    }
    let mut file = options.open(path).await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .await?;
    }
    file.set_len(0).await?;
    tokio::io::AsyncWriteExt::write_all(&mut file, contents.as_bytes()).await?;
    tokio::io::AsyncWriteExt::flush(&mut file).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use arc_swap::ArcSwapOption;
    use jiff::Timestamp;
    use saphyr::{LoadableYamlNode, Yaml};
    use vey_types::auth::UserAuthError;
    use vey_types::metrics::NodeName;
    use vey_types::net::OpensslClientConfigBuilder;

    use super::UserGroup;
    use super::basic::BasicUserGroup;
    use crate::auth::{UserContext, UserType};
    use crate::config::auth::{BasicUserGroupConfig, UserConfig, UserSiteConfig};

    fn parse_user(yaml: &str) -> UserConfig {
        let docs = Yaml::load_from_str(yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        UserConfig::parse_yaml(map, None).unwrap()
    }

    fn failing_tls_site() -> UserSiteConfig {
        let mut builder = OpensslClientConfigBuilder::default();
        builder.set_key_exchange_groups("not-a-real-curve".to_string());
        UserSiteConfig {
            id: NodeName::new_static("bad-site"),
            tls_client: Some(builder),
            ..Default::default()
        }
    }

    fn group_config(name: &NodeName, users: Vec<UserConfig>) -> BasicUserGroupConfig {
        let mut config = BasicUserGroupConfig::empty(name);
        for user in users {
            config
                .static_users
                .insert(user.name().clone(), Arc::new(user));
        }
        config
    }

    #[tokio::test]
    async fn failed_reload_keeps_earlier_user_block_state() {
        let name = NodeName::new_static("reload-share");
        let group = BasicUserGroup::new_with_config(group_config(
            &name,
            vec![parse_user("name: alice\n"), parse_user("name: bob\n")],
        ))
        .await
        .unwrap();

        let (alice, _) = group.base().get_named_user("alice").unwrap();
        let (bob_user, _) = group.base().get_named_user("bob").unwrap();
        assert!(!alice.is_blocked());
        assert!(!bob_user.is_blocked());

        let mut bob = parse_user("name: bob\nblock_and_delay: 1s\n");
        let site = failing_tls_site();
        bob.explicit_sites.insert(site.id.clone(), Arc::new(site));
        let reload = group_config(
            &name,
            vec![parse_user("name: alice\nblock_and_delay: 1s\n"), bob],
        );

        assert!(group.reload(reload).is_err());
        let (alice, _) = group.base().get_named_user("alice").unwrap();
        let (bob_user, _) = group.base().get_named_user("bob").unwrap();
        assert!(!alice.is_blocked());
        assert!(!bob_user.is_blocked());
    }

    #[tokio::test]
    async fn successful_reload_updates_shared_block_state() {
        let name = NodeName::new_static("reload-share-ok");
        let group =
            BasicUserGroup::new_with_config(group_config(&name, vec![parse_user("name: alice\n")]))
                .await
                .unwrap();

        let (alice, _) = group.base().get_named_user("alice").unwrap();
        assert!(!alice.is_blocked());

        let reload = group_config(
            &name,
            vec![parse_user("name: alice\nblock_and_delay: 1s\n")],
        );
        let reloaded = group.reload(reload).unwrap();
        assert!(alice.is_blocked());
        let (new_alice, _) = reloaded.base().get_named_user("alice").unwrap();
        assert!(new_alice.is_blocked());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dynamic_user_cache_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("vey-dynamic-cache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = dir.join("users.json");
        let _ = std::fs::remove_file(&cache);

        let name = NodeName::new_static("dynamic-cache-mode");
        let mut config = group_config(&name, vec![]);
        config.dynamic_cache = cache.clone();
        let group = BasicUserGroup::new_with_config(config).await.unwrap();

        group
            .base()
            .publish_dynamic_users(r#"[{"name":"alice"}]"#)
            .await
            .unwrap();
        let mode = std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o644)).unwrap();
        group
            .base()
            .publish_dynamic_users(r#"[{"name":"bob"}]"#)
            .await
            .unwrap();
        let mode = std::fs::metadata(&cache).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        let contents = std::fs::read_to_string(&cache).unwrap();
        assert!(contents.contains("bob"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn group_with_anonymous(name: &NodeName, anonymous: UserConfig) -> BasicUserGroupConfig {
        let mut config = group_config(name, vec![]);
        config.anonymous_user = Some(Arc::new(anonymous));
        config
    }

    fn localhost_addr() -> SocketAddr {
        "127.0.0.1:1".parse().unwrap()
    }

    fn anonymous_context(user: Arc<crate::auth::User>) -> Result<UserContext, UserAuthError> {
        UserContext::new_with_local_policy(
            None,
            user,
            UserType::Anonymous,
            &NodeName::new_static("test-server"),
            &Arc::new(ArcSwapOption::new(None)),
        )
    }

    #[tokio::test]
    async fn allow_anonymous_accepts_active_user() {
        let name = NodeName::new_static("anon-active");
        let group = BasicUserGroup::new_with_config(group_with_anonymous(
            &name,
            parse_user("name: anonymous\n"),
        ))
        .await
        .unwrap();
        assert!(group.base().allow_anonymous(localhost_addr()));
        let (user, _) = group.base().get_anonymous_user().unwrap();
        assert!(anonymous_context(user).is_ok());

        let mut names = Vec::new();
        UserGroup::Basic(group).foreach_user(|name, _| names.push(name.to_owned()));
        names.sort();
        assert_eq!(names, vec!["anonymous".to_owned()]);
    }

    #[tokio::test]
    async fn allow_anonymous_rejects_expired_user() {
        let name = NodeName::new_static("anon-expired");
        let mut anonymous = parse_user("name: anonymous\n");
        anonymous.set_expire_datetime(Timestamp::from_second(1).unwrap());
        let group = BasicUserGroup::new_with_config(group_with_anonymous(&name, anonymous))
            .await
            .unwrap();
        assert!(!group.base().allow_anonymous(localhost_addr()));
        let (user, _) = group.base().get_anonymous_user().unwrap();
        assert!(matches!(
            anonymous_context(user),
            Err(UserAuthError::ExpiredUser)
        ));
    }

    #[tokio::test]
    async fn allow_anonymous_rejects_blocked_user() {
        let name = NodeName::new_static("anon-blocked");
        let group = BasicUserGroup::new_with_config(group_with_anonymous(
            &name,
            parse_user("name: anonymous\nblock_and_delay: 1s\n"),
        ))
        .await
        .unwrap();
        assert!(!group.base().allow_anonymous(localhost_addr()));
        let (user, _) = group.base().get_anonymous_user().unwrap();
        assert!(matches!(
            anonymous_context(user),
            Err(UserAuthError::BlockedUser(_))
        ));
    }
}
