/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::sync::Arc;

use smallvec::SmallVec;

use vey_io_ext::{LimitedReaderStats, LimitedWriterStats};

use crate::auth::{UserUpstreamTrafficStats, UserUpstreamTrafficStatsList};

/// task related stats used at escaper side
pub(crate) trait FtpTaskRemoteControlStats {
    fn add_read_bytes(&self, size: u64);
    fn add_write_bytes(&self, size: u64);
}

pub(crate) type ArcFtpTaskRemoteControlStats = Arc<dyn FtpTaskRemoteControlStats + Send + Sync>;

impl FtpTaskRemoteControlStats for UserUpstreamTrafficStats {
    fn add_read_bytes(&self, size: u64) {
        self.io.tcp.add_in_bytes(size);
    }

    fn add_write_bytes(&self, size: u64) {
        self.io.tcp.add_out_bytes(size);
    }
}

/// task related stats used at escaper side
pub(crate) trait FtpTaskRemoteTransferStats {
    fn add_read_bytes(&self, size: u64);
    fn add_write_bytes(&self, size: u64);
}

pub(crate) type ArcFtpTaskRemoteTransferStats = Arc<dyn FtpTaskRemoteTransferStats + Send + Sync>;

impl FtpTaskRemoteTransferStats for UserUpstreamTrafficStats {
    fn add_read_bytes(&self, size: u64) {
        self.io.tcp.add_in_bytes(size);
    }

    fn add_write_bytes(&self, size: u64) {
        self.io.tcp.add_out_bytes(size);
    }
}

#[derive(Clone)]
pub(crate) struct FtpControlRemoteWrapperStats {
    all: SmallVec<[ArcFtpTaskRemoteControlStats; 4]>,
}

impl FtpControlRemoteWrapperStats {
    pub(crate) fn new(task: ArcFtpTaskRemoteControlStats) -> Self {
        let mut all = SmallVec::new();
        all.push(task);
        FtpControlRemoteWrapperStats { all }
    }

    pub(crate) fn with_escaper(mut self, escaper: ArcFtpTaskRemoteControlStats) -> Self {
        self.all.push(escaper);
        self
    }

    pub(crate) fn push_user_io_stats(&mut self, all: UserUpstreamTrafficStatsList) {
        for s in all {
            self.all.push(s);
        }
    }
}

impl LimitedReaderStats for FtpControlRemoteWrapperStats {
    fn add_read_bytes(&self, size: usize) {
        let size = size as u64;
        self.all.iter().for_each(|stats| stats.add_read_bytes(size));
    }
}

impl LimitedWriterStats for FtpControlRemoteWrapperStats {
    fn add_write_bytes(&self, size: usize) {
        let size = size as u64;
        self.all
            .iter()
            .for_each(|stats| stats.add_write_bytes(size));
    }
}

#[derive(Clone)]
pub(crate) struct FtpTransferRemoteWrapperStats {
    all: SmallVec<[ArcFtpTaskRemoteTransferStats; 4]>,
}

impl FtpTransferRemoteWrapperStats {
    pub(crate) fn new(task: ArcFtpTaskRemoteTransferStats) -> Self {
        let mut all = SmallVec::new();
        all.push(task);
        FtpTransferRemoteWrapperStats { all }
    }

    pub(crate) fn with_escaper(mut self, escaper: ArcFtpTaskRemoteTransferStats) -> Self {
        self.all.push(escaper);
        self
    }

    pub(crate) fn push_user_io_stats(&mut self, all: UserUpstreamTrafficStatsList) {
        for s in all {
            self.all.push(s);
        }
    }
}

impl LimitedReaderStats for FtpTransferRemoteWrapperStats {
    fn add_read_bytes(&self, size: usize) {
        let size = size as u64;
        self.all.iter().for_each(|stats| stats.add_read_bytes(size));
    }
}

impl LimitedWriterStats for FtpTransferRemoteWrapperStats {
    fn add_write_bytes(&self, size: usize) {
        let size = size as u64;
        self.all
            .iter()
            .for_each(|stats| stats.add_write_bytes(size));
    }
}
