/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use vey_dpi::{Protocol, ProtocolInspectError, ProtocolInspectionConfig, ProtocolInspector};

fn detect(data: &[u8]) -> Protocol {
    let mut inspector = ProtocolInspector::default();
    let config = ProtocolInspectionConfig::default();
    inspector
        .check_client_initial_data(&config, 443, data)
        .unwrap()
}

fn client_hello(legacy: [u8; 2], supported_versions: Option<&[u8]>) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&legacy);
    body.extend_from_slice(&[0u8; 32]);
    body.push(0);
    body.extend_from_slice(&[0x00, 0x02, 0x00, 0x2f]);
    body.extend_from_slice(&[0x01, 0x00]);
    if let Some(versions) = supported_versions {
        let mut ext = Vec::new();
        ext.extend_from_slice(&[0x00, 0x2b]);
        let ext_len = (1 + versions.len()) as u16;
        ext.extend_from_slice(&ext_len.to_be_bytes());
        ext.push(versions.len() as u8);
        ext.extend_from_slice(versions);
        body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        body.extend_from_slice(&ext);
    }

    let mut handshake = vec![0x01, 0x00, 0x00, body.len() as u8];
    handshake.extend_from_slice(&body);

    let mut record = vec![0x16, 0x03, 0x01];
    record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
    record.extend_from_slice(&handshake);
    record
}

#[test]
fn handshake_version_tls10_without_modern_supported_versions_is_tls_legacy() {
    assert_eq!(
        detect(&client_hello([0x03, 0x01], None)),
        Protocol::TlsLegacy
    );
}

#[test]
fn handshake_version_tls11_without_modern_supported_versions_is_tls_legacy() {
    assert_eq!(
        detect(&client_hello([0x03, 0x02], None)),
        Protocol::TlsLegacy
    );
}

#[test]
fn handshake_version_ssl30_without_modern_supported_versions_is_ssl_legacy() {
    assert_eq!(
        detect(&client_hello([0x03, 0x00], None)),
        Protocol::SslLegacy
    );
}

#[test]
fn handshake_version_tlcp_without_modern_supported_versions_is_tls_tlcp() {
    assert_eq!(detect(&client_hello([0x01, 0x01], None)), Protocol::TlsTlcp);
}

#[test]
fn tls10_legacy_version_with_tls13_supported_versions_is_tls_modern() {
    assert_eq!(
        detect(&client_hello([0x03, 0x01], Some(&[0x03, 0x04, 0x03, 0x03]))),
        Protocol::TlsModern
    );
}

#[test]
fn tls10_legacy_version_with_tls12_supported_versions_is_tls_modern() {
    assert_eq!(
        detect(&client_hello([0x03, 0x01], Some(&[0x03, 0x03]))),
        Protocol::TlsModern
    );
}

#[test]
fn tls10_legacy_version_with_only_tls10_supported_versions_is_tls_legacy() {
    assert_eq!(
        detect(&client_hello([0x03, 0x01], Some(&[0x03, 0x01]))),
        Protocol::TlsLegacy
    );
}

#[test]
fn truncated_tls10_client_hello_needs_more_data() {
    let mut inspector = ProtocolInspector::default();
    let config = ProtocolInspectionConfig::default();
    const DATA: &[u8] = b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x01";
    let err = inspector
        .check_client_initial_data(&config, 443, DATA)
        .unwrap_err();
    std::assert_matches!(err, ProtocolInspectError::NeedMoreData(_));
}

#[test]
fn truncated_tls12_client_hello_needs_more_data() {
    let mut inspector = ProtocolInspector::default();
    let config = ProtocolInspectionConfig::default();
    const DATA: &[u8] = b"\x16\x03\x01\x02\x00\x01\x00\x01\xfc\x03\x03";
    let err = inspector
        .check_client_initial_data(&config, 443, DATA)
        .unwrap_err();
    std::assert_matches!(err, ProtocolInspectError::NeedMoreData(_));
}

#[test]
fn port443_demo() {
    assert_eq!(
        detect(&client_hello([0x03, 0x03], None)),
        Protocol::TlsModern
    );
}

#[test]
fn fragmented_tls12_client_hello_is_tls_modern() {
    let hello = client_hello([0x03, 0x03], None);
    let split = 9;
    let mut first = Vec::from(&hello[..split]);
    let rest = &hello[split..];
    first[3] = 0;
    first[4] = (split - 5) as u8;

    let mut second = vec![0x16, 0x03, 0x01];
    second.extend_from_slice(&(rest.len() as u16).to_be_bytes());
    second.extend_from_slice(rest);

    let mut inspector = ProtocolInspector::default();
    let config = ProtocolInspectionConfig::default();
    assert!(
        inspector
            .check_client_initial_data(&config, 443, &first)
            .is_err()
    );
    first.extend_from_slice(&second);
    assert_eq!(
        inspector
            .check_client_initial_data(&config, 443, &first)
            .unwrap(),
        Protocol::TlsModern
    );
}

#[test]
fn fragmented_tls10_hello_with_tls13_supported_versions_is_tls_modern() {
    let hello = client_hello([0x03, 0x01], Some(&[0x03, 0x04]));
    let split = 9;
    let mut first = Vec::from(&hello[..split]);
    let rest = &hello[split..];
    // First record header claims only the bytes we keep in this fragment.
    first[3] = 0;
    first[4] = (split - 5) as u8;

    let mut second = vec![0x16, 0x03, 0x01];
    second.extend_from_slice(&(rest.len() as u16).to_be_bytes());
    second.extend_from_slice(rest);

    let mut inspector = ProtocolInspector::default();
    let config = ProtocolInspectionConfig::default();
    assert!(
        inspector
            .check_client_initial_data(&config, 443, &first)
            .is_err()
    );
    first.extend_from_slice(&second);
    assert_eq!(
        inspector
            .check_client_initial_data(&config, 443, &first)
            .unwrap(),
        Protocol::TlsModern
    );
}
