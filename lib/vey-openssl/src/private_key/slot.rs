/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::cell::Cell;
use std::io;
use std::ptr;
use std::task::{Context, Poll};
#[cfg(not(any(libressl, boringssl, awslc)))]
use std::thread::ThreadId;

use super::PrivateKeyOperation;

thread_local! {
    static CURRENT_SLOT: Cell<*mut ExternalKeySlot> = const { Cell::new(ptr::null_mut()) };
}

struct ScopeGuard {
    prev: *mut ExternalKeySlot,
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        CURRENT_SLOT.with(|c| c.set(self.prev));
    }
}

enum SlotState {
    Idle,
    Running {
        op: Box<dyn PrivateKeyOperation>,
        buf: Vec<u8>,
        #[cfg(not(any(libressl, boringssl, awslc)))]
        job_thread: Option<ThreadId>,
    },
    Completed {
        result: io::Result<Vec<u8>>,
        #[cfg(not(any(libressl, boringssl, awslc)))]
        job_thread: Option<ThreadId>,
    },
}

pub(crate) struct ExternalKeySlot {
    state: SlotState,
}

impl Default for ExternalKeySlot {
    fn default() -> Self {
        ExternalKeySlot {
            state: SlotState::Idle,
        }
    }
}

impl ExternalKeySlot {
    #[inline]
    pub(crate) fn is_running(&self) -> bool {
        matches!(self.state, SlotState::Running { .. })
    }

    #[cfg(not(any(libressl, boringssl, awslc)))]
    #[inline]
    pub(crate) fn has_paused_job(&self) -> bool {
        match &self.state {
            SlotState::Idle => false,
            SlotState::Running { job_thread, .. } | SlotState::Completed { job_thread, .. } => {
                job_thread.is_some()
            }
        }
    }

    #[cfg(not(any(libressl, boringssl, awslc)))]
    pub(crate) fn check_same_thread(&self) -> io::Result<()> {
        let tid = match &self.state {
            SlotState::Idle => return Ok(()),
            SlotState::Running { job_thread, .. } | SlotState::Completed { job_thread, .. } => {
                *job_thread
            }
        };
        if let Some(expected) = tid
            && expected != std::thread::current().id()
        {
            return Err(io::Error::other(
                "openssl async private key job resumed on a different OS thread",
            ));
        }
        Ok(())
    }

    #[cfg(not(any(libressl, boringssl, awslc)))]
    pub(crate) fn is_on_paused_thread(&self) -> bool {
        let tid = match &self.state {
            SlotState::Idle => None,
            SlotState::Running { job_thread, .. } | SlotState::Completed { job_thread, .. } => {
                *job_thread
            }
        };
        matches!(tid, Some(expected) if expected == std::thread::current().id())
    }

    #[cfg(not(any(libressl, boringssl, awslc)))]
    pub(crate) fn abort_paused(&mut self, err: io::Error) {
        let job_thread = match &self.state {
            SlotState::Idle => None,
            SlotState::Running { job_thread, .. } | SlotState::Completed { job_thread, .. } => {
                *job_thread
            }
        };
        self.state = SlotState::Completed {
            result: Err(err),
            job_thread,
        };
    }

    pub(crate) fn enter_scope<R>(&mut self, f: impl FnOnce() -> R) -> R {
        let ptr = self as *mut ExternalKeySlot;
        let prev = CURRENT_SLOT.with(|c| c.replace(ptr));
        let _guard = ScopeGuard { prev };
        f()
    }

    pub(crate) fn poll_complete(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.state {
            SlotState::Running { op, buf, .. } => match op.poll_complete(cx, buf) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(res) => {
                    let prev = std::mem::replace(&mut self.state, SlotState::Idle);
                    match prev {
                        SlotState::Running {
                            mut buf,
                            #[cfg(not(any(libressl, boringssl, awslc)))]
                            job_thread,
                            ..
                        } => {
                            let result = match res {
                                Ok(n) if n <= buf.len() => {
                                    buf.truncate(n);
                                    Ok(buf)
                                }
                                Ok(n) => Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    format!(
                                        "private key operation returned {n} bytes exceeding buffer {}",
                                        buf.len()
                                    ),
                                )),
                                Err(e) => Err(e),
                            };
                            self.state = SlotState::Completed {
                                result,
                                #[cfg(not(any(libressl, boringssl, awslc)))]
                                job_thread,
                            };
                        }
                        _ => unreachable!(),
                    }
                    Poll::Ready(())
                }
            },
            SlotState::Idle | SlotState::Completed { .. } => Poll::Ready(()),
        }
    }

    #[cfg(any(boringssl, awslc))]
    pub(crate) fn start(
        &mut self,
        op: Box<dyn PrivateKeyOperation>,
        max_out: usize,
    ) -> io::Result<()> {
        if !matches!(self.state, SlotState::Idle) {
            return Err(io::Error::other(
                "private key operation already in progress",
            ));
        }
        self.state = SlotState::Running {
            op,
            buf: vec![0u8; max_out],
        };
        Ok(())
    }

    #[cfg(not(any(libressl, boringssl, awslc)))]
    pub(crate) fn start_paused(
        &mut self,
        op: Box<dyn PrivateKeyOperation>,
        max_out: usize,
        job_thread: ThreadId,
    ) -> io::Result<()> {
        if !matches!(self.state, SlotState::Idle) {
            return Err(io::Error::other(
                "private key operation already in progress",
            ));
        }
        self.state = SlotState::Running {
            op,
            buf: vec![0u8; max_out],
            job_thread: Some(job_thread),
        };
        Ok(())
    }

    #[cfg(not(libressl))]
    pub(crate) fn take_completed(&mut self) -> Option<io::Result<Vec<u8>>> {
        if matches!(self.state, SlotState::Completed { .. }) {
            let prev = std::mem::replace(&mut self.state, SlotState::Idle);
            if let SlotState::Completed { result, .. } = prev {
                return Some(result);
            }
        }
        None
    }
}

#[cfg(not(libressl))]
pub(crate) fn with_current_slot<R>(f: impl FnOnce(&mut ExternalKeySlot) -> R) -> Option<R> {
    let ptr = CURRENT_SLOT.with(Cell::get);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: `CURRENT_SLOT` is only non-null while `ExternalKeySlot::enter_scope`
    // is active on the current OS thread, which holds `&mut ExternalKeySlot`.
    Some(f(unsafe { &mut *ptr }))
}
