/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::path::Path;

use anyhow::anyhow;
use saphyr::Yaml;

mod graphviz;
pub use graphviz::graphviz_graph;

mod mermaid;
pub use mermaid::mermaid_graph;

mod plantuml;
pub use plantuml::plantuml_graph;

pub(crate) mod audit;
pub(crate) mod auth;
pub(crate) mod escaper;
pub(crate) mod log;
pub(crate) mod resolver;
pub(crate) mod server;
pub(crate) mod site;

pub fn load(program_name: &str) -> anyhow::Result<&'static Path> {
    let config_file =
        vey_daemon::opts::config_file().ok_or_else(|| anyhow!("no config file set"))?;

    // allow multiple docs, and treat them as the same
    vey_yaml::foreach_doc(config_file, |_, doc| match doc {
        Yaml::Mapping(map) => load_doc(map, program_name),
        _ => Err(anyhow!("yaml doc root should be hash")),
    })?;

    Ok(config_file)
}

fn clear_all() {
    escaper::clear();
    audit::clear();
    auth::clear();
    site::clear();
    server::clear();
    resolver::clear();
}

pub(crate) async fn reload() -> anyhow::Result<()> {
    tokio::task::spawn_blocking(reload_blocking)
        .await
        .map_err(|e| anyhow!("failed to join reload task: {e}"))?
}

fn reload_blocking() -> anyhow::Result<()> {
    clear_all();
    if let Some(conf_file) = vey_daemon::opts::config_file() {
        // allow multiple docs, and treat them as the same
        vey_yaml::foreach_doc(conf_file, |_, doc| match doc {
            Yaml::Mapping(map) => reload_doc(map),
            _ => Err(anyhow!("yaml doc root should be hash")),
        })?;
    }
    Ok(())
}

fn reload_doc(map: &saphyr::Mapping) -> anyhow::Result<()> {
    let conf_dir = vey_daemon::opts::config_dir()
        .ok_or_else(|| anyhow!("no valid config dir has been set"))?;
    vey_yaml::foreach_kv(map, |k, v| match vey_yaml::key::normalize(k).as_str() {
        "runtime" | "worker" | "log" | "stat" | "controller" | "keyless" => Ok(()),
        "escaper" => escaper::load_all(v, conf_dir),
        "server" => server::load_all(v, conf_dir),
        "resolver" => resolver::load_all(v, conf_dir),
        "user" | "user_group" => auth::load_all(v, conf_dir),
        "auditor" => audit::load_all(v, conf_dir),
        "site_group" => site::load_all(v, conf_dir),
        _ => Err(anyhow!("invalid key {k} in main conf")),
    })?;
    Ok(())
}

fn load_doc(map: &saphyr::Mapping, program_name: &str) -> anyhow::Result<()> {
    let conf_dir = vey_daemon::opts::config_dir()
        .ok_or_else(|| anyhow!("no valid config dir has been set"))?;
    vey_yaml::foreach_kv(map, |k, v| match vey_yaml::key::normalize(k).as_str() {
        "runtime" => vey_daemon::runtime::config::load(v),
        "worker" => vey_daemon::runtime::config::load_worker(v),
        "log" => log::load(v, conf_dir, program_name),
        "stat" => vey_daemon::stat::config::load(v, program_name),
        "controller" => vey_daemon::control::config::load(v),
        "keyless" => vey_keyless_client::global::load_config(v, Some(conf_dir)),
        "escaper" => escaper::load_all(v, conf_dir),
        "server" => server::load_all(v, conf_dir),
        "resolver" => resolver::load_all(v, conf_dir),
        "user" | "user_group" => auth::load_all(v, conf_dir),
        "auditor" => audit::load_all(v, conf_dir),
        "site_group" => site::load_all(v, conf_dir),
        _ => Err(anyhow!("invalid key {k} in main conf")),
    })?;
    Ok(())
}
