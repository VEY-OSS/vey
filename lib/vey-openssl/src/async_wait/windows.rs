/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use atomic_waker::AtomicWaker;
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::System::Threading::{
    INFINITE, RegisterWaitForSingleObject, UnregisterWaitEx, WT_EXECUTEONLYONCE,
};

use crate::ffi::OsslAsyncFd;

/// Waits on OpenSSL `OSSL_ASYNC_FD` values, which are Win32 `HANDLE`s.
///
/// Engines signal an auto-reset event. Each signal is consumed once
/// (`WT_EXECUTEONLYONCE`) and the next `poll_ready` arms the following wait.
pub(crate) struct WaitSet {
    tracked: Vec<Tracked>,
}

// SAFETY: `OsslAsyncFd` is an opaque Win32 HANDLE. This set never dereferences
// it, and the kernel object can be waited on from any thread.
unsafe impl Send for WaitSet {}
unsafe impl Sync for WaitSet {}

struct WaitState {
    ready: AtomicBool,
    waker: AtomicWaker,
}

struct Tracked {
    handle: OsslAsyncFd,
    registration: Option<Registration>,
    state: Arc<WaitState>,
}

struct Registration {
    wait: OsslAsyncFd,
    state: Arc<WaitState>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        // `state` keeps the callback context alive until unregister returns.
        // `INVALID_HANDLE_VALUE` waits until an in-flight callback returns.
        // A one-shot wait that already completed makes this call fail, which
        // means the callback is finished and the state can be dropped.
        let _state = &self.state;
        unsafe {
            UnregisterWaitEx(self.wait, INVALID_HANDLE_VALUE);
        }
    }
}

impl WaitSet {
    pub(crate) fn new() -> Self {
        Self {
            tracked: Vec::with_capacity(1),
        }
    }

    pub(crate) fn track(&mut self, fd: OsslAsyncFd) -> io::Result<()> {
        if !valid_handle(fd) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid openssl async wait handle",
            ));
        }
        if self.tracked.iter().any(|tracked| tracked.handle == fd) {
            return Ok(());
        }
        let state = Arc::new(WaitState {
            ready: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        });
        let registration = Some(Registration::arm(fd, &state)?);
        self.tracked.push(Tracked {
            handle: fd,
            registration,
            state,
        });
        Ok(())
    }

    pub(crate) fn untrack(&mut self, fd: OsslAsyncFd) {
        self.tracked.retain(|tracked| tracked.handle != fd);
    }

    pub(crate) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        for tracked in &mut self.tracked {
            tracked.state.waker.register(cx.waker());
            if take_ready(&tracked.state) {
                tracked.registration = None;
                return Poll::Ready(Ok(()));
            }
            if tracked.registration.is_none() {
                tracked.registration = Some(Registration::arm(tracked.handle, &tracked.state)?);
                if take_ready(&tracked.state) {
                    tracked.registration = None;
                    return Poll::Ready(Ok(()));
                }
            }
        }
        Poll::Pending
    }
}

impl Registration {
    fn arm(handle: OsslAsyncFd, state: &Arc<WaitState>) -> io::Result<Self> {
        let mut wait: OsslAsyncFd = std::ptr::null_mut();
        // SAFETY: `handle` is an engine-owned waitable HANDLE. `state` stays
        // alive until `UnregisterWaitEx` returns, which is after the callback.
        let ok = unsafe {
            RegisterWaitForSingleObject(
                &mut wait,
                handle,
                Some(on_signaled),
                Arc::as_ptr(state).cast::<core::ffi::c_void>(),
                INFINITE,
                WT_EXECUTEONLYONCE,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Registration {
            wait,
            state: Arc::clone(state),
        })
    }
}

fn take_ready(state: &WaitState) -> bool {
    state.ready.swap(false, Ordering::AcqRel)
}

fn valid_handle(handle: OsslAsyncFd) -> bool {
    !handle.is_null() && handle != INVALID_HANDLE_VALUE
}

unsafe extern "system" fn on_signaled(ctx: *mut core::ffi::c_void, _timer_or_wait: u8) {
    let state = unsafe { &*ctx.cast::<WaitState>() };
    state.ready.store(true, Ordering::Release);
    state.waker.wake();
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::task::Poll;

    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::SetEvent;

    unsafe extern "system" {
        fn CreateEventW(
            event_attributes: *const core::ffi::c_void,
            manual_reset: i32,
            initial_state: i32,
            name: *const u16,
        ) -> OsslAsyncFd;
    }

    use super::*;

    #[test]
    fn signaled_event_wakes_wait_set() {
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        assert!(valid_handle(event));

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut waits = WaitSet::new();
            waits.track(event).unwrap();
            let wait = poll_fn(|cx| waits.poll_ready(cx));
            tokio::pin!(wait);

            // Register the waker once, then signal from this task. The callback
            // runs on the Windows thread pool and wakes the runtime.
            std::future::poll_fn(|cx| {
                let _ = wait.as_mut().poll(cx);
                Poll::Ready(())
            })
            .await;
            assert_eq!(unsafe { SetEvent(event) }, 1);
            wait.await.unwrap();
            drop(waits);
        });
        unsafe {
            CloseHandle(event);
        }
    }
}
