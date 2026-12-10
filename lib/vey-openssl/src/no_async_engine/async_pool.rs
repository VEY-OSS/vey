/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Stand-in for the OpenSSL async-job pool on backends that do not have the
//! ASYNC engine. Pool settings are ignored. No threads are started.

use std::num::NonZeroUsize;

fn ignore_pool_config() -> anyhow::Result<()> {
    log::warn!("openssl async job pool is not supported");
    Ok(())
}

pub fn set_async_job_pool_thread_number(_num: NonZeroUsize) -> anyhow::Result<()> {
    ignore_pool_config()
}

pub fn set_async_job_pool_init_size(_size: usize) -> anyhow::Result<()> {
    ignore_pool_config()
}

pub fn set_async_job_pool_max_size(_size: usize) -> anyhow::Result<()> {
    ignore_pool_config()
}
