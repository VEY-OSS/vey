/*
 * SPDX-License-Identifier: Apache-2.0
 * SPDX-FileCopyrightText: 2023-2025 ByteDance and/or its affiliates.
 * SPDX-FileCopyrightText: 2026 VEY-OSS Developers.
 */

use anyhow::anyhow;
use openssl::pkey::{PKey, Private};
use openssl::ssl::SslContextBuilder;
use openssl::x509::X509;
use vey_openssl::SslContextPrivateKeyExt;

use super::OpensslSessionIdContext;

#[derive(Default, Clone, Debug, Eq, PartialEq)]
pub struct OpensslCertificatePair {
    leaf_cert: Vec<u8>,
    chain_certs: Vec<Vec<u8>>,
    key: Vec<u8>,
    use_external_key: bool,
}

impl OpensslCertificatePair {
    pub fn check(&mut self) -> anyhow::Result<()> {
        if self.leaf_cert.is_empty() {
            return Err(anyhow!("no certificate set"));
        }
        if self.key.is_empty() && !self.use_external_key {
            return Err(anyhow!("no private key set"));
        }
        Ok(())
    }

    pub fn leaf_cert(&self) -> &[u8] {
        &self.leaf_cert
    }

    pub fn chain_certs(&self) -> &[Vec<u8>] {
        &self.chain_certs
    }

    pub fn private_key(&self) -> &[u8] {
        &self.key
    }

    pub fn use_external_key(&self) -> bool {
        self.use_external_key
    }

    pub fn set_use_external_key(&mut self, enable: bool) {
        self.use_external_key = enable;
    }

    pub fn is_set(&self) -> bool {
        !self.leaf_cert.is_empty()
    }

    pub fn set_certificates(&mut self, certs: Vec<X509>) -> anyhow::Result<()> {
        let certs_len = certs.len();

        let mut certs_iter = certs.into_iter();
        let leaf_cert = certs_iter
            .next()
            .ok_or_else(|| anyhow!("no certificate found"))?;
        let leaf_cert_der = leaf_cert
            .to_der()
            .map_err(|e| anyhow!("failed to encode client certificate: {e}"))?;
        self.leaf_cert = leaf_cert_der;

        let mut chain_certs = Vec::with_capacity(certs_len);
        for (i, cert) in certs_iter.enumerate() {
            let bytes = cert
                .to_der()
                .map_err(|e| anyhow!("failed to encode client chain certificate #{i}: {e}"))?;
            chain_certs.push(bytes);
        }
        self.chain_certs = chain_certs;

        Ok(())
    }

    pub fn set_private_key(&mut self, key: PKey<Private>) -> anyhow::Result<()> {
        let key_der = key
            .private_key_to_der()
            .map_err(|e| anyhow!("failed to encode private key: {e}"))?;
        self.key = key_der;
        Ok(())
    }

    pub fn add_to_client_ssl_context(
        &self,
        ssl_builder: &mut SslContextBuilder,
    ) -> anyhow::Result<()> {
        if self.use_external_key {
            return Err(anyhow!(
                "external private key is not supported on client ssl context"
            ));
        }
        let leaf_cert = X509::from_der(self.leaf_cert.as_slice()).unwrap();
        ssl_builder
            .set_certificate(&leaf_cert)
            .map_err(|e| anyhow!("failed to set certificate: {e}"))?;

        self.add_to_ssl_context(ssl_builder)
    }

    pub fn add_to_server_ssl_context(
        &self,
        ssl_builder: &mut SslContextBuilder,
        id_ctx: &mut OpensslSessionIdContext,
    ) -> anyhow::Result<()> {
        let leaf_cert = X509::from_der(self.leaf_cert.as_slice()).unwrap();
        id_ctx
            .add_cert(&leaf_cert)
            .map_err(|e| anyhow!("failed to add cert to session id context: {e}"))?;

        if self.use_external_key {
            let private_key = if self.key.is_empty() {
                None
            } else {
                Some(PKey::private_key_from_der(self.key.as_slice()).unwrap())
            };
            ssl_builder
                .set_certificate_with_external_key(&leaf_cert, private_key)
                .map_err(|e| anyhow!("failed to set certificate with external key: {e}"))?;
            return self.add_chain_certs(ssl_builder);
        }
        ssl_builder
            .set_certificate(&leaf_cert)
            .map_err(|e| anyhow!("failed to set certificate: {e}"))?;
        self.add_to_ssl_context(ssl_builder)
    }

    fn add_chain_certs(&self, ssl_builder: &mut SslContextBuilder) -> anyhow::Result<()> {
        for (i, cert) in self.chain_certs.iter().enumerate() {
            let chain_cert = X509::from_der(cert.as_slice()).unwrap();
            ssl_builder
                .add_extra_chain_cert(chain_cert)
                .map_err(|e| anyhow!("failed to add chain certificate #{i}: {e}"))?;
        }
        Ok(())
    }

    fn add_to_ssl_context(&self, ssl_builder: &mut SslContextBuilder) -> anyhow::Result<()> {
        self.add_chain_certs(ssl_builder)?;
        let key = PKey::private_key_from_der(self.key.as_slice()).unwrap();
        ssl_builder
            .set_private_key(&key)
            .map_err(|e| anyhow!("failed to set private key: {e}"))?;
        Ok(())
    }
}
