/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::time::Duration;

use bytes::BufMut;
use http::{HeaderName, Version};

use super::HttpFieldParser;
use super::HttpKnownHeaderName;
use super::http_names;

/// Parsed HTTP/1.0 `Keep-Alive` header (`timeout` / `max`).
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct KeepAliveValue {
    timeout: Option<u64>,
    max: Option<u64>,
}

impl KeepAliveValue {
    #[inline]
    pub fn timeout(&self) -> Option<Duration> {
        self.timeout.map(Duration::from_secs)
    }

    #[inline]
    pub fn max(&self) -> Option<u64> {
        self.max
    }

    #[inline]
    pub fn is_exhausted(&self) -> bool {
        self.max == Some(0)
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.timeout.is_none() && self.max.is_none()
    }

    /// Fill unset `timeout` / `max` from `other`. Set fields on `self` win.
    #[inline]
    pub fn or_from(self, other: Self) -> Self {
        KeepAliveValue {
            timeout: self.timeout.or(other.timeout),
            max: self.max.or(other.max),
        }
    }

    /// One fewer remaining use after taking an idle connection.
    #[inline]
    pub fn decrement_max(self) -> Self {
        KeepAliveValue {
            timeout: self.timeout,
            max: self.max.map(|n| n.saturating_sub(1)),
        }
    }

    #[inline]
    pub fn decrement_max_mut(&mut self) {
        *self = self.decrement_max();
    }

    pub fn parse(&mut self, buf: &[u8]) {
        for item in buf.as_generic_item_list() {
            let param = item.value();
            let Some(eq) = memchr::memchr(b'=', param) else {
                continue;
            };
            let name = param[..eq].trim_ascii();
            let value = param[eq + 1..].trim_ascii();
            if name.is_empty() || value.is_empty() {
                continue;
            }
            let Some(n) = std::str::from_utf8(value).ok().and_then(|s| s.parse().ok()) else {
                continue;
            };
            match name {
                b if b.eq_ignore_ascii_case(b"timeout") => self.timeout = Some(n),
                b if b.eq_ignore_ascii_case(b"max") => self.max = Some(n),
                _ => {}
            }
        }
    }

    pub fn write(&self, name: &[u8], buf: &mut Vec<u8>) {
        if self.is_empty() {
            return;
        }
        buf.put_slice(name);
        buf.put_slice(b": ");
        let mut num_buf = std::fmt::NumBuffer::new();
        let mut first = true;
        if let Some(timeout) = self.timeout {
            buf.put_slice(b"timeout=");
            buf.put_slice(timeout.format_into(&mut num_buf).as_bytes());
            first = false;
        }
        if let Some(max) = self.max {
            if !first {
                buf.put_slice(b", ");
            }
            buf.put_slice(b"max=");
            buf.put_slice(max.format_into(&mut num_buf).as_bytes());
        }
        buf.put_slice(b"\r\n");
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionPersistence {
    KeepAlive,
    Close,
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct ConnectionValue {
    persistence: Option<ConnectionPersistence>,
    upgrade: bool,
    extra: Vec<HeaderName>,
    keep_alive_name: HttpKnownHeaderName<http_names::KEEP_ALIVE>,
    keepalive: KeepAliveValue,
}

impl ConnectionValue {
    #[inline]
    pub fn keep_alive(&self, version: Version) -> bool {
        match self.persistence {
            Some(ConnectionPersistence::KeepAlive) => true,
            Some(ConnectionPersistence::Close) => false,
            None => version == Version::HTTP_11,
        }
    }

    #[inline]
    pub fn close(&self, version: Version) -> bool {
        !self.keep_alive(version)
    }

    #[inline]
    pub fn upgrade(&self) -> bool {
        self.upgrade
    }

    /// Header names listed on `Connection` besides keep-alive / close / upgrade / TE,
    /// and besides content-length / transfer-encoding / host.
    #[inline]
    pub fn extra_headers(&self) -> &[HeaderName] {
        &self.extra
    }

    #[inline]
    pub fn keep_alive_header(&self) -> KeepAliveValue {
        self.keepalive
    }

    pub fn clear_keep_alive_header(&mut self) {
        self.keep_alive_name.clear();
        self.keepalive = KeepAliveValue::default();
    }

    pub fn parse(&mut self, buf: &[u8]) {
        for item in buf.as_generic_item_list() {
            let token = item.value();
            match token[0] {
                b'K' | b'k' if token.eq_ignore_ascii_case(b"keep-alive") => {
                    if self.persistence != Some(ConnectionPersistence::Close) {
                        self.persistence = Some(ConnectionPersistence::KeepAlive);
                    }
                    continue;
                }
                b'C' | b'c' if token.eq_ignore_ascii_case(b"close") => {
                    self.persistence = Some(ConnectionPersistence::Close);
                    continue;
                }
                b'U' | b'u' if token.eq_ignore_ascii_case(b"upgrade") => {
                    self.upgrade = true;
                    continue;
                }
                b'T' | b't' if token.eq_ignore_ascii_case(b"te") => {
                    // Listed only when we actually emit TE (see write).
                    continue;
                }
                b'C' | b'c' if token.eq_ignore_ascii_case(b"content-length") => {
                    continue;
                }
                b'T' | b't' if token.eq_ignore_ascii_case(b"transfer-encoding") => {
                    continue;
                }
                b'H' | b'h' if token.eq_ignore_ascii_case(b"host") => {
                    continue;
                }
                _ => {}
            }
            if let Ok(h) = HeaderName::from_bytes(token) {
                self.extra.push(h);
            }
        }
    }

    pub fn parse_keep_alive(&mut self, name: &[u8], value: &[u8]) {
        self.keep_alive_name.receive(name);
        self.keepalive.parse(value);
    }

    pub fn write_for_rsp(&self, name: &[u8], keep_alive: bool, buf: &mut Vec<u8>) {
        self.write_inner(name, keep_alive, None, buf);
    }

    pub fn write_for_req(
        &self,
        name: &[u8],
        keep_alive: bool,
        te: Option<&[u8]>,
        buf: &mut Vec<u8>,
    ) {
        self.write_inner(name, keep_alive, te, buf);
    }

    fn write_inner(&self, name: &[u8], keep_alive: bool, te: Option<&[u8]>, buf: &mut Vec<u8>) {
        let ka_name = self.keep_alive_name.as_bytes();
        buf.put_slice(name);
        buf.put_slice(b": ");
        if self.upgrade {
            buf.put_slice(b"upgrade");
        } else if keep_alive {
            buf.put_slice(ka_name);
        } else {
            buf.put_slice(b"Close");
        }
        if let Some(te) = te {
            buf.put_slice(b", ");
            buf.put_slice(te);
        }
        for h in &self.extra {
            buf.put_slice(b", ");
            buf.put_slice(h.as_str().as_bytes());
        }
        buf.put_slice(b"\r\n");
        if keep_alive && !self.upgrade {
            self.keepalive.write(ka_name, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_timeout_and_max() {
        let mut v = KeepAliveValue::default();
        v.parse(b"timeout=5, max=1000");
        assert_eq!(v.timeout(), Some(Duration::from_secs(5)));
        assert_eq!(v.max(), Some(1000));

        v.parse(b"MAX=2, TIMEOUT=15");
        assert_eq!(v.timeout(), Some(Duration::from_secs(15)));
        assert_eq!(v.max(), Some(2));
    }

    #[test]
    fn parse_ignores_unknown_and_invalid() {
        let mut v = KeepAliveValue::default();
        v.parse(b"foo=bar, timeout=abc, max=");
        assert!(v.is_empty());
        v.parse(b"timeout=0");
        assert_eq!(v.timeout(), Some(Duration::ZERO));
    }

    #[test]
    fn or_from_fills_unset_and_keeps_set() {
        let mut header = KeepAliveValue::default();
        header.parse(b"max=10");
        let mut leftover = KeepAliveValue::default();
        leftover.parse(b"timeout=5, max=3");
        let merged = header.or_from(leftover);
        assert_eq!(merged.timeout(), Some(Duration::from_secs(5)));
        assert_eq!(merged.max(), Some(10));

        let merged = KeepAliveValue::default().or_from(leftover);
        assert_eq!(merged.timeout(), Some(Duration::from_secs(5)));
        assert_eq!(merged.max(), Some(3));
    }

    #[test]
    fn decrement_max_saturates_at_zero() {
        let mut v = KeepAliveValue::default();
        v.parse(b"timeout=5, max=1");
        let v = v.decrement_max();
        assert_eq!(v.timeout(), Some(Duration::from_secs(5)));
        assert_eq!(v.max(), Some(0));
        assert_eq!(v.decrement_max().max(), Some(0));

        assert!(KeepAliveValue::default().decrement_max().is_empty());

        let mut in_place = KeepAliveValue::default();
        in_place.parse(b"max=1");
        in_place.decrement_max_mut();
        assert_eq!(in_place.max(), Some(0));
    }

    #[test]
    fn write_omits_empty() {
        let mut buf = Vec::new();
        KeepAliveValue::default().write(&http_names::KEEP_ALIVE, &mut buf);
        assert!(buf.is_empty());

        let mut v = KeepAliveValue::default();
        v.parse(b"timeout=5, max=10");
        v.write(&http_names::KEEP_ALIVE, &mut buf);
        assert_eq!(buf, b"Keep-Alive: timeout=5, max=10\r\n");
    }

    #[test]
    fn connection_value_parse_and_write() {
        let mut v = ConnectionValue::default();
        v.parse(b"Keep-Alive, TE, upgrade");
        assert!(v.keep_alive(Version::HTTP_10));
        assert!(!v.close(Version::HTTP_10));
        assert!(v.upgrade());

        let mut buf = Vec::new();
        v.write_for_rsp(&http_names::CONNECTION, true, &mut buf);
        assert_eq!(buf, b"Connection: upgrade\r\n");

        buf.clear();
        v.write_for_req(&http_names::CONNECTION, true, Some(b"TE"), &mut buf);
        assert_eq!(buf, b"Connection: upgrade, TE\r\n");

        v.parse(b"close, keep-alive, Foo");
        assert!(v.close(Version::HTTP_11));
        assert!(!v.keep_alive(Version::HTTP_11));
        assert_eq!(v.extra_headers(), &[HeaderName::from_static("foo")]);
        v.parse(b"keep-alive");
        assert!(v.close(Version::HTTP_11));
        assert!(!v.keep_alive(Version::HTTP_11));

        let mut framing = ConnectionValue::default();
        framing.parse(b"Keep-Alive, Content-Length, Transfer-Encoding, Host, Foo");
        assert!(framing.keep_alive(Version::HTTP_11));
        assert_eq!(framing.extra_headers(), &[HeaderName::from_static("foo")]);
        buf.clear();
        framing.write_for_req(b"Connection", true, None, &mut buf);
        assert_eq!(buf, b"Connection: Keep-Alive, foo\r\n");

        let mut ordered = ConnectionValue::default();
        ordered.parse(b"keep-alive, close");
        assert!(ordered.close(Version::HTTP_11));
        assert!(!ordered.keep_alive(Version::HTTP_11));
        let empty = ConnectionValue::default();
        assert!(empty.keep_alive(Version::HTTP_11));
        assert!(!empty.keep_alive(Version::HTTP_10));
        buf.clear();
        v.write_for_req(b"connection", false, Some(b"te"), &mut buf);
        assert_eq!(buf, b"connection: upgrade, te, foo\r\n");
    }

    #[test]
    fn an_upgrade_keeps_other_hop_by_hop_headers() {
        let mut v = ConnectionValue::default();
        v.parse(b"Keep-Alive, Upgrade, Foo");
        v.parse_keep_alive(&http_names::KEEP_ALIVE, b"timeout=5");
        let mut buf = Vec::new();
        v.write_for_rsp(&http_names::CONNECTION, true, &mut buf);
        assert_eq!(buf, b"Connection: upgrade, foo\r\n");

        buf.clear();
        v.write_for_rsp(&http_names::CONNECTION, false, &mut buf);
        assert_eq!(buf, b"Connection: upgrade, foo\r\n");
    }

    #[test]
    fn write_emits_keep_alive_header_only_when_open() {
        let mut v = ConnectionValue::default();
        v.parse_keep_alive(&http_names::KEEP_ALIVE, b"timeout=5, max=10");

        let mut buf = Vec::new();
        v.write_for_rsp(&http_names::CONNECTION, true, &mut buf);
        assert_eq!(
            buf,
            b"Connection: Keep-Alive\r\nKeep-Alive: timeout=5, max=10\r\n"
        );

        buf.clear();
        v.write_for_rsp(&http_names::CONNECTION, false, &mut buf);
        assert_eq!(buf, b"Connection: Close\r\n");

        let mut v = ConnectionValue::default();
        v.parse_keep_alive(b"keep-alive", b"timeout=5");
        buf.clear();
        v.write_for_rsp(&http_names::CONNECTION, true, &mut buf);
        assert_eq!(buf, b"Connection: keep-alive\r\nkeep-alive: timeout=5\r\n");
    }
}
