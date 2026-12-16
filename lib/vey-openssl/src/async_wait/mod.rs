/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::mem;

use libc::c_int;
use openssl::error::ErrorStack;

use crate::ffi::OsslAsyncFd;

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::WaitSet;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::WaitSet;

pub(crate) fn read_changed_fds(
    mut query: impl FnMut(*mut OsslAsyncFd, *mut usize, *mut OsslAsyncFd, *mut usize) -> c_int,
) -> Result<(Vec<OsslAsyncFd>, Vec<OsslAsyncFd>), ErrorStack> {
    let mut add_count = 0usize;
    let mut del_count = 0usize;
    if query(
        std::ptr::null_mut(),
        &mut add_count,
        std::ptr::null_mut(),
        &mut del_count,
    ) != 1
    {
        return Err(ErrorStack::get());
    }
    let mut add = blank_fds(add_count);
    let mut del = blank_fds(del_count);
    if query(
        add.as_mut_ptr(),
        &mut add_count,
        del.as_mut_ptr(),
        &mut del_count,
    ) != 1
    {
        return Err(ErrorStack::get());
    }
    add.truncate(add_count);
    del.truncate(del_count);
    Ok((add, del))
}

fn blank_fds(count: usize) -> Vec<OsslAsyncFd> {
    // SAFETY: `OsslAsyncFd` is a `c_int` or a `HANDLE` (`*mut c_void`).
    vec![unsafe { mem::zeroed() }; count]
}
