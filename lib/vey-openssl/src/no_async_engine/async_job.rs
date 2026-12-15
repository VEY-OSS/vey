/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

//! Stand-ins for the OpenSSL ASYNC engine on backends that do not have it.
//!
//! BoringSSL and AWS-LC serve external private keys through
//! `SSL_PRIVATE_KEY_METHOD`. There is no async-job pool.

use openssl::error::ErrorStack;

pub fn async_is_capable() -> bool {
    false
}

pub fn async_thread_init(_max_size: usize, _init_size: usize) -> Result<(), ErrorStack> {
    Ok(())
}

pub fn async_thread_init_from_env() -> Result<(), ErrorStack> {
    Ok(())
}

pub fn async_thread_cleanup() {}
