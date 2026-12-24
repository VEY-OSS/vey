/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use std::fmt::{self, Write};

/// LDAP DN attribute value, displayed with RFC 4514 escaping.
pub struct DnValue<S>(S);

impl<S> DnValue<S> {
    pub fn new(value: S) -> Self {
        DnValue(value)
    }
}

impl<S: AsRef<str>> fmt::Display for DnValue<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.0.as_ref();
        let last = value.chars().count().saturating_sub(1);
        for (i, c) in value.chars().enumerate() {
            match c {
                ',' | '+' | '"' | '\\' | '<' | '>' | ';' => {
                    f.write_char('\\')?;
                    f.write_char(c)?;
                }
                '#' if i == 0 => f.write_str("\\#")?,
                ' ' if i == 0 || i == last => f.write_str("\\ ")?,
                _ => f.write_char(c)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dn_value_escapes_special_characters() {
        assert_eq!(DnValue::new("jdoe").to_string(), "jdoe");
        assert_eq!(
            DnValue::new("admin,ou=Other").to_string(),
            "admin\\,ou=Other"
        );
        assert_eq!(DnValue::new("a+b").to_string(), "a\\+b");
        assert_eq!(DnValue::new("a\"b").to_string(), "a\\\"b");
        assert_eq!(DnValue::new("a\\b").to_string(), "a\\\\b");
        assert_eq!(DnValue::new("a<b>c").to_string(), "a\\<b\\>c");
        assert_eq!(DnValue::new("a;b").to_string(), "a\\;b");
        assert_eq!(DnValue::new("#lead").to_string(), "\\#lead");
        assert_eq!(DnValue::new("hash#mid").to_string(), "hash#mid");
        assert_eq!(DnValue::new(" lead").to_string(), "\\ lead");
        assert_eq!(DnValue::new("trail ").to_string(), "trail\\ ");
        assert_eq!(DnValue::new("in mid").to_string(), "in mid");
        assert_eq!(DnValue::new(" ").to_string(), "\\ ");
    }
}
