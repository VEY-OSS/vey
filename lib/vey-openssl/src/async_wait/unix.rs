/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::io;
use std::os::fd::RawFd;
use std::task::{Context, Poll};

use tokio::io::Interest;
use tokio::io::unix::AsyncFd;

use crate::ffi::OsslAsyncFd;

pub(crate) struct WaitSet {
    tracked: Vec<AsyncFd<RawFd>>,
}

impl WaitSet {
    pub(crate) fn new() -> Self {
        Self {
            tracked: Vec::with_capacity(1),
        }
    }

    pub(crate) fn track(&mut self, fd: OsslAsyncFd) -> io::Result<()> {
        if self.tracked.iter().any(|v| *v.get_ref() == fd) {
            return Ok(());
        }
        // SAFETY: OpenSSL just reported `fd` as an added async wait descriptor.
        // It stays open until `untrack` drops this `AsyncFd`, and
        // `RawFd::as_raw_fd` returns that same value.
        let async_fd = unsafe { AsyncFd::register_with_interest(fd, Interest::READABLE) }?;
        self.tracked.push(async_fd);
        Ok(())
    }

    pub(crate) fn untrack(&mut self, fd: OsslAsyncFd) {
        self.tracked.retain(|v| fd != *v.get_ref());
    }

    /// A readable fd has its cached readiness cleared so the next wait observes
    /// a new edge after OpenSSL drains the descriptor.
    pub(crate) fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        for fd in &mut self.tracked {
            match fd.poll_read_ready(cx) {
                Poll::Pending => {}
                Poll::Ready(Ok(mut guard)) => {
                    guard.clear_ready();
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            }
        }
        Poll::Pending
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;

    use super::*;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .unwrap()
    }

    #[test]
    fn read_ready_is_not_cached_after_the_byte_is_consumed() {
        let rt = runtime();
        rt.block_on(async {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            for fd in fds {
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                assert!(flags >= 0);
                assert_eq!(
                    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
                    0
                );
            }
            let read_fd = fds[0];
            let write_fd = fds[1];
            assert_eq!(unsafe { libc::write(write_fd, b"x".as_ptr().cast(), 1) }, 1);

            let mut waits = WaitSet::new();
            waits.track(read_fd).unwrap();
            poll_fn(|cx| waits.poll_ready(cx)).await.unwrap();

            let mut buf = [0u8; 1];
            assert_eq!(
                unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), 1) },
                1
            );

            let polled = poll_fn(|cx| Poll::Ready(waits.poll_ready(cx))).await;
            std::assert_matches!(polled, Poll::Pending);

            drop(waits);
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
        });
    }

    #[test]
    fn untrack_then_retrack_same_fd_and_deduplicate() {
        let rt = runtime();
        rt.block_on(async {
            let mut fds = [0; 2];
            assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
            for fd in fds {
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                assert!(flags >= 0);
                assert_eq!(
                    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) },
                    0
                );
            }
            let read_fd = fds[0];
            let write_fd = fds[1];

            let mut waits = WaitSet::new();
            waits.track(read_fd).unwrap();
            // Duplicate track must be a no-op instead of failing epoll registration.
            waits.track(read_fd).unwrap();
            assert_eq!(waits.tracked.len(), 1);

            // Simulate del + add of the same fd number after an engine reopens it.
            waits.untrack(read_fd);
            waits.track(read_fd).unwrap();
            assert_eq!(waits.tracked.len(), 1);

            assert_eq!(unsafe { libc::write(write_fd, b"x".as_ptr().cast(), 1) }, 1);
            poll_fn(|cx| waits.poll_ready(cx)).await.unwrap();

            drop(waits);
            unsafe {
                libc::close(read_fd);
                libc::close(write_fd);
            }
        });
    }
}
