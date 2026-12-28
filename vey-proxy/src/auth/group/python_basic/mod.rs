/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::collections::hash_map::Entry;
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use ahash::AHashMap;
use anyhow::anyhow;
use arc_swap::ArcSwapOption;
use arcstr::ArcStr;
use jiff::Timestamp;
use pyo3::prelude::*;
use pyo3::types::PyTuple;

use vey_types::auth::{Password, UserAuthError};
use vey_types::metrics::{MetricTagMap, NodeName};

use super::BaseUserGroup;
use crate::auth::{UnmanagedUserMap, User, UserContext, UserType};
use crate::config::auth::{PythonBasicUserGroupConfig, UserGroupConfig};

const FN_NAME_CHECK_PASSWORD: &str = "check_password";

const VAR_NAME_FILE: &str = "__file__";

pub(crate) struct PythonBasicUserGroup {
    base: BaseUserGroup<PythonBasicUserGroupConfig>,
    unmanaged_users: Arc<UnmanagedUserMap>,
}

impl PythonBasicUserGroup {
    pub(super) fn base(&self) -> &BaseUserGroup<PythonBasicUserGroupConfig> {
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

    pub(super) fn clone_config(&self) -> PythonBasicUserGroupConfig {
        (*self.base.config).clone()
    }

    pub(super) async fn new_with_config(
        config: PythonBasicUserGroupConfig,
    ) -> anyhow::Result<Arc<Self>> {
        let base = BaseUserGroup::new_with_config(config).await?;
        Ok(Arc::new(PythonBasicUserGroup {
            base,
            unmanaged_users: Arc::new(UnmanagedUserMap::new(AHashMap::new())),
        }))
    }

    pub(super) fn reload(&self, config: PythonBasicUserGroupConfig) -> anyhow::Result<Arc<Self>> {
        let base = self.base.reload(config)?;
        let group = PythonBasicUserGroup {
            base,
            unmanaged_users: Arc::new(UnmanagedUserMap::new(AHashMap::new())),
        };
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
                self.do_python_check(username, password).await?;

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
                    self.do_python_check(username, password).await?;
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

    async fn do_python_check(
        &self,
        username: &str,
        password: &Password,
    ) -> Result<(), UserAuthError> {
        if crate::auth::cache::has_valid_password(
            self.base.config.basic_config().name(),
            username,
            password,
        ) {
            return Ok(());
        }

        let script = self.base.config.script_file.clone();

        let result = tokio::time::timeout(
            self.base.config.check_timeout,
            call_python_check_password(script, username.to_owned(), password.clone()),
        )
        .await;

        match result {
            Ok(Ok(true)) => {
                crate::auth::cache::save_user_password(
                    self.base.config.basic_config().name(),
                    self.base.config.cache_user_count,
                    username.to_owned(),
                    password.clone(),
                    self.base.config.cache_expire_time,
                );
                Ok(())
            }
            Ok(Ok(false)) => Err(UserAuthError::TokenNotMatch),
            Ok(Err(_)) => Err(UserAuthError::RemoteError),
            Err(_) => Err(UserAuthError::RemoteTimeout),
        }
    }
}

async fn call_python_check_password(
    script: PathBuf,
    username: String,
    password: Password,
) -> anyhow::Result<bool> {
    let code = load_code_as_cstring(&script).await?;
    let password_str = password.as_original().to_string();

    let handle = vey_daemon::runtime::main_handle()
        .ok_or_else(|| anyhow::anyhow!("no main runtime handle set"))?;
    handle
        .spawn_blocking(move || {
            Python::attach(|py| {
                let code = load_py_code(py, code, &script)?;

                let check_password = code.getattr(FN_NAME_CHECK_PASSWORD).map_err(|e| {
                    anyhow!(
                        "no {FN_NAME_CHECK_PASSWORD} function found in script {}: {e:?}",
                        script.display(),
                    )
                })?;

                let args =
                PyTuple::new(py, [username.as_str(), password_str.as_str()]).map_err(|e| {
                    anyhow!(
                        "failed to construct param tuple for {}::{FN_NAME_CHECK_PASSWORD}(): {e:?}",
                        script.display()
                    )
                })?;

                let result: bool = check_password
                .call1(args)
                .map_err(|e| {
                    anyhow!(
                        "failed to call {}::{FN_NAME_CHECK_PASSWORD}(): {e:?}",
                        script.display()
                    )
                })?
                .extract()
                .map_err(|e| {
                    anyhow!(
                        "failed to extract bool value from {}::{FN_NAME_CHECK_PASSWORD}(): {e:?}",
                        script.display(),
                    )
                })?;

                Ok(result)
            })
        })
        .await
        .map_err(|e| anyhow!("join blocking task error: {e}"))?
}

async fn load_code_as_cstring(path: &Path) -> anyhow::Result<CString> {
    let code = tokio::fs::read_to_string(path)
        .await
        .map_err(|e| anyhow!("failed to read in content of file {}: {e}", path.display()))?;
    CString::new(code.into_bytes()).map_err(|e| anyhow!("failed to convert code to CString: {e}"))
}

fn load_py_code<'py>(
    py: Python<'py>,
    code: CString,
    path: &Path,
) -> anyhow::Result<Bound<'py, PyModule>> {
    let code = PyModule::from_code(py, &code, c"", c"").map_err(|e| {
        anyhow!(
            "failed to load code from script file {}: {e}",
            path.display(),
        )
    })?;
    code.setattr(VAR_NAME_FILE, path.display().to_string())
        .map_err(|e| anyhow!("failed to set {VAR_NAME_FILE} to {}: {e}", path.display()))?;
    Ok(code)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arc_swap::ArcSwapOption;
    use saphyr::{LoadableYamlNode, Yaml};
    use vey_types::auth::{Password, UserAuthError};
    use vey_types::metrics::NodeName;
    use vey_yaml::YamlDocPosition;

    use super::*;
    use crate::config::auth::PythonBasicUserGroupConfig;

    fn ensure_main_runtime() {
        static START: std::sync::Once = std::sync::Once::new();
        START.call_once(|| {
            let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
            std::thread::Builder::new()
                .name("vey-python-test-runtime".into())
                .spawn(move || {
                    let rt = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()
                        .expect("python test runtime");
                    rt.block_on(async move {
                        vey_daemon::runtime::set_main_handle();
                        ready_tx.send(()).expect("python test runtime ready");
                        std::future::pending::<()>().await;
                    });
                })
                .expect("spawn python test runtime");
            ready_rx.recv().expect("python test runtime ready");
        });
    }

    #[tokio::test]
    async fn verified_user_without_local_config_uses_unmanaged_template() {
        ensure_main_runtime();

        let dir = std::env::temp_dir().join(format!("vey-python-unmanaged-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("check.py");
        std::fs::write(
            &script,
            "def check_password(username, password):\n    return password == 'secret'\n",
        )
        .unwrap();

        let yaml = format!(
            concat!(
                "name: python-unmanaged-test\n",
                "type: python_basic\n",
                "script: {}\n",
                "static_users:\n",
                "  - name: gauss\n",
                "    request_max_alive: 33\n",
                "anonymous_user:\n",
                "  name: anonymous\n",
                "  request_max_alive: 11\n",
                "unmanaged_user:\n",
                "  name: unmanaged\n",
                "  request_max_alive: 22\n",
            ),
            script.display()
        );
        let docs = Yaml::load_from_str(&yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        let config = PythonBasicUserGroupConfig::parse(
            map,
            Some(YamlDocPosition {
                path: dir.join("main.yaml"),
                index: 0,
            }),
        )
        .unwrap();
        let group = PythonBasicUserGroup::new_with_config(config).await.unwrap();
        let server = NodeName::new_static("test-server");
        let tags = Arc::new(ArcSwapOption::new(None));
        let password = Password::from_original("secret").unwrap();

        let unmanaged = group
            .check_user_with_password("ldap-user", &password, &server, &tags)
            .await
            .unwrap();
        assert_eq!(unmanaged.user_name().as_str(), "ldap-user");
        assert_eq!(unmanaged.user_config().request_alive_max, 22);

        let mut names = Vec::new();
        group.foreach_user(|name, _| names.push(name.to_owned()));
        names.sort();
        assert_eq!(
            names,
            vec![
                "anonymous".to_owned(),
                "gauss".to_owned(),
                "ldap-user".to_owned()
            ]
        );

        let named = group
            .check_user_with_password("gauss", &password, &server, &tags)
            .await
            .unwrap();
        assert_eq!(named.user_name().as_str(), "gauss");
        assert_eq!(named.user_config().request_alive_max, 33);

        let bad = Password::from_original("wrong").unwrap();
        assert!(matches!(
            group
                .check_user_with_password("ldap-user", &bad, &server, &tags)
                .await,
            Err(UserAuthError::TokenNotMatch)
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reload_keeps_cached_unmanaged_user() {
        ensure_main_runtime();

        let dir = std::env::temp_dir().join(format!(
            "vey-python-unmanaged-reload-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("check.py");
        std::fs::write(
            &script,
            "def check_password(username, password):\n    return password == 'secret'\n",
        )
        .unwrap();

        let yaml = format!(
            concat!(
                "name: python-unmanaged-reload\n",
                "type: python_basic\n",
                "script: {}\n",
                "unmanaged_user:\n",
                "  name: unmanaged\n",
                "  request_max_alive: 22\n",
            ),
            script.display()
        );
        let docs = Yaml::load_from_str(&yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        let config = PythonBasicUserGroupConfig::parse(
            map,
            Some(YamlDocPosition {
                path: dir.join("main.yaml"),
                index: 0,
            }),
        )
        .unwrap();
        let group = PythonBasicUserGroup::new_with_config(config).await.unwrap();
        let server = NodeName::new_static("test-server");
        let tags = Arc::new(ArcSwapOption::new(None));
        let password = Password::from_original("secret").unwrap();

        group
            .check_user_with_password("ldap-user", &password, &server, &tags)
            .await
            .unwrap();

        let reload_yaml = format!(
            concat!(
                "name: python-unmanaged-reload\n",
                "type: python_basic\n",
                "script: {}\n",
                "unmanaged_user:\n",
                "  name: unmanaged\n",
                "  request_max_alive: 44\n",
            ),
            script.display()
        );
        let docs = Yaml::load_from_str(&reload_yaml).unwrap();
        let Yaml::Mapping(map) = &docs[0] else {
            panic!("expected map");
        };
        let reload_config = PythonBasicUserGroupConfig::parse(
            map,
            Some(YamlDocPosition {
                path: dir.join("main.yaml"),
                index: 0,
            }),
        )
        .unwrap();
        let group = group.reload(reload_config).unwrap();

        let mut names = Vec::new();
        group.foreach_user(|name, _| names.push(name.to_owned()));
        assert_eq!(names, vec!["ldap-user".to_owned()]);

        let unmanaged = group
            .check_user_with_password("ldap-user", &password, &server, &tags)
            .await
            .unwrap();
        assert_eq!(unmanaged.user_config().request_alive_max, 44);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
