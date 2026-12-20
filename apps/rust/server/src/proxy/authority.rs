//! Go's `authority.go`: the per-process CA commands trust, and the leaf
//! certificates it issues for each intercepted host.

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType,
};
use std::{
    collections::HashMap,
    net::IpAddr,
    str::FromStr,
    sync::{Arc, Mutex},
};
use time::{Duration, OffsetDateTime};
use tokio_rustls::rustls::{
    self, ServerConfig, pki_types::CertificateDer, server::ResolvesServerCert, sign::CertifiedKey,
};

/// A CA only the commands given its PEM file trust.
pub(crate) struct Authority {
    ca: CertificateDer<'static>,
    params: CertificateParams,
    key: KeyPair,
    pem: String,
    leaves: Mutex<HashMap<String, Arc<ServerConfig>>>,
}

impl Authority {
    pub(crate) fn new() -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let now = OffsetDateTime::now_utc();
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let mut params = CertificateParams::default();
        params
            .distinguished_name
            .push(DnType::CommonName, "Polymux secret proxy");
        params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        params.not_before = now - Duration::hours(1);
        params.not_after = now + Duration::days(365);
        let cert = params.self_signed(&key)?;
        Ok(Self {
            ca: cert.der().clone(),
            params,
            key,
            pem: cert.pem(),
            leaves: Mutex::new(HashMap::new()),
        })
    }

    /// The CA certificate commands load, PEM encoded.
    pub(crate) fn pem(&self) -> &str {
        &self.pem
    }

    #[cfg(test)]
    pub(crate) fn der(&self) -> CertificateDer<'static> {
        self.ca.clone()
    }

    /// The cached TLS config for a host, issued on first use.
    pub(crate) fn leaf(&self, host: &str) -> Option<Arc<ServerConfig>> {
        let mut leaves = self.leaves.lock().unwrap();
        if let Some(config) = leaves.get(host) {
            return Some(Arc::clone(config));
        }
        let config = self.issue(host).ok()?;
        leaves.insert(host.to_owned(), Arc::clone(&config));
        Some(config)
    }

    fn issue(
        &self,
        host: &str,
    ) -> Result<Arc<ServerConfig>, Box<dyn std::error::Error + Send + Sync>> {
        let (leaf, key) = self.sign(host)?;
        let key = rustls::pki_types::PrivateKeyDer::from(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
        );
        let sign = rustls::crypto::ring::sign::any_ecdsa_type(&key)?;
        let mut config = ServerConfig::builder_with_provider(crate::tls::provider())
            .with_protocol_versions(&[&rustls::version::TLS12, &rustls::version::TLS13])?
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Single(CertifiedKey::new(
                vec![leaf, self.ca.clone()],
                sign,
            ))));
        // Go forces the tunnelled connection to speak HTTP/1.1.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// A leaf certificate for a host and the private key that belongs to it.
    fn sign(
        &self,
        host: &str,
    ) -> Result<(CertificateDer<'static>, KeyPair), Box<dyn std::error::Error + Send + Sync>> {
        let now = OffsetDateTime::now_utc();
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, host);
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.not_before = now - Duration::hours(1);
        params.not_after = now + Duration::days(90);
        params.subject_alt_names = vec![match IpAddr::from_str(host) {
            Ok(ip) => SanType::IpAddress(ip),
            Err(_) => SanType::DnsName(host.try_into()?),
        }];
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?;
        let issuer = Issuer::from_params(&self.params, &self.key);
        let leaf = params.signed_by(&key, &issuer)?;
        Ok((leaf.der().clone(), key))
    }
}

/// One host's leaf certificate.
#[derive(Debug)]
struct Single(CertifiedKey);

impl ResolvesServerCert for Single {
    fn resolve(
        &self,
        _: tokio_rustls::rustls::server::ClientHello<'_>,
    ) -> Option<Arc<CertifiedKey>> {
        Some(Arc::new(self.0.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use x509_parser::parse_x509_certificate;

    #[test]
    fn issues_a_leaf_that_chains_to_the_ca() {
        let authority = Authority::new().unwrap();
        let der = authority.der();
        let (_, ca) = parse_x509_certificate(&der).unwrap();
        assert!(ca.is_ca());
        let (leaf, _) = authority.sign("example.test").unwrap();
        let (_, leaf) = parse_x509_certificate(&leaf).unwrap();
        assert_eq!(leaf.subject().to_string(), "CN=example.test");
        assert_eq!(leaf.issuer(), ca.subject());
        assert!(leaf.verify_signature(Some(ca.public_key())).is_ok());
        // An IP host becomes an IP SAN, and the same host reuses the cached leaf.
        let (ip, _) = authority.sign("127.0.0.1").unwrap();
        let (_, parsed) = parse_x509_certificate(&ip).unwrap();
        assert_eq!(parsed.subject().to_string(), "CN=127.0.0.1");
        assert!(Arc::ptr_eq(
            &authority.leaf("example.test").unwrap(),
            &authority.leaf("example.test").unwrap()
        ));
    }
}
