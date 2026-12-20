use rcgen::{
    CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair, KeyUsagePurpose,
    PKCS_ECDSA_P256_SHA256, PublicKeyData, SanType,
};
use ring::rand::{SecureRandom, SystemRandom};
use std::{
    error::Error,
    net::{Ipv4Addr, Ipv6Addr},
    sync::{Arc, Mutex},
};
use time::{Duration, OffsetDateTime};
use tokio_rustls::{
    TlsAcceptor,
    rustls::{
        self,
        pki_types::{CertificateDer, PrivateKeyDer},
        server::{ClientHello, ResolvesServerCert},
        sign::CertifiedKey,
    },
};
use x509_parser::{extensions::GeneralName, parse_x509_certificate};
use zeroize::Zeroizing;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

/// The ring crypto provider every TLS config uses.
// rustls deprecates ring for lacking post-quantum key exchange; leaving it is a separate change.
#[allow(deprecated)]
pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

#[cfg(unix)]
pub(crate) fn issue(host: &str) -> Result<polymux_store::Identity> {
    // Go refuses an identity that names no host, because no device could trust it.
    if host.is_empty() {
        return Err("device identity needs a concrete host".into());
    }
    let now = OffsetDateTime::now_utc();
    let year = now.year() + 5;
    // Match Go's AddDate: February 29 normalizes to March 1 in a non-leap year.
    let expiry = now.replace_year(year).or_else(|_| {
        now.replace_day(28)?
            .replace_year(year)
            .map(|date| date + Duration::days(1))
    })?;
    // Go names the identity after this host, so a device reaching it over the LAN
    // can verify the address it dialled.
    let mut params = CertificateParams::new(vec![host.to_owned()])?;
    params
        .distinguished_name
        .push(DnType::CommonName, "Polymux device identity");
    params.serial_number = Some(serial()?);
    params.not_before = now - Duration::minutes(1);
    params.not_after = expiry;
    params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let key = Zeroizing::new(KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?);
    let cert = params.self_signed(&*key)?;
    Ok((
        cert.pem().into_bytes(),
        Zeroizing::new(key.serialize_pem().into_bytes()),
    ))
}

fn serial() -> Result<rcgen::SerialNumber> {
    let mut serial = [0u8; 16];
    SystemRandom::new()
        .fill(&mut serial)
        .map_err(|_| std::io::Error::other("TLS serial randomness unavailable"))?;
    Ok(rcgen::SerialNumber::from_slice(&serial))
}

pub(crate) fn open(mut ca_pem: &[u8], mut key_pem: &[u8]) -> Result<TlsAcceptor> {
    let ca = rustls_pemfile::certs(&mut ca_pem)
        .next()
        .ok_or("missing device issuer")??;
    let key = Zeroizing::new(
        rustls_pemfile::pkcs8_private_keys(&mut key_pem)
            .next()
            .ok_or("missing device issuer PKCS#8 key")??,
    );
    let issuer = LeafIssuer::new(ca, &key)?;
    issuer.certificate(OffsetDateTime::now_utc)?;
    let mut config = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(issuer));
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}

#[derive(Debug)]
struct LeafIssuer {
    ca: CertificateDer<'static>,
    key: Zeroizing<KeyPair>,
    expires: OffsetDateTime,
    names: Vec<SanType>,
    cached: Mutex<Option<(OffsetDateTime, Arc<CertifiedKey>)>>,
}

impl LeafIssuer {
    fn new(
        ca: CertificateDer<'static>,
        key: &rustls::pki_types::PrivatePkcs8KeyDer<'_>,
    ) -> Result<Self> {
        let (remainder, parsed) =
            parse_x509_certificate(&ca).map_err(|_| "invalid device issuer certificate")?;
        let key = Zeroizing::new(KeyPair::from_pkcs8_der_and_sign_algo(
            key,
            &PKCS_ECDSA_P256_SHA256,
        )?);
        if !remainder.is_empty()
            || !parsed.is_ca()
            || parsed.issuer() != parsed.subject()
            || parsed.verify_signature(None).is_err()
            || parsed.public_key().raw != key.subject_public_key_info()
            || parsed
                .key_usage()?
                .is_some_and(|usage| !usage.value.key_cert_sign())
        {
            return Err("invalid device issuer certificate or key".into());
        }
        let expires = parsed.validity().not_after.to_datetime();
        let mut names = Vec::new();
        if let Some(sans) = parsed.subject_alternative_name()? {
            for name in &sans.value.general_names {
                match name {
                    GeneralName::DNSName(name) => names.push(SanType::DnsName((*name).try_into()?)),
                    GeneralName::IPAddress(ip) => {
                        let ip = match ip.len() {
                            4 => Ipv4Addr::from(<[u8; 4]>::try_from(*ip)?).into(),
                            16 => Ipv6Addr::from(<[u8; 16]>::try_from(*ip)?).into(),
                            _ => return Err("invalid device issuer IP SAN".into()),
                        };
                        names.push(SanType::IpAddress(ip));
                    }
                    _ => {}
                }
            }
        }
        Ok(Self {
            ca,
            key,
            expires,
            names,
            cached: Mutex::new(None),
        })
    }

    fn certificate(&self, clock: impl FnOnce() -> OffsetDateTime) -> Result<Arc<CertifiedKey>> {
        let mut cached = self.cached.lock().unwrap();
        let now = clock();
        if now >= self.expires {
            return Err("device identity expired; explicitly reset it and re-pair".into());
        }
        if let Some((expires, cert)) = &*cached
            && *expires - now > Duration::days(1)
        {
            return Ok(Arc::clone(cert));
        }
        let mut params = CertificateParams::default();
        params.serial_number = Some(serial()?);
        params
            .distinguished_name
            .push(DnType::CommonName, "Polymux device control");
        params.not_before = now - Duration::minutes(1);
        let expires = (now + Duration::days(90)).min(self.expires);
        params.not_after = OffsetDateTime::from_unix_timestamp(expires.unix_timestamp())?;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.subject_alt_names = self.names.clone();
        params.use_authority_key_identifier_extension = true;
        let expires = params.not_after;
        let key = Zeroizing::new(KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)?);
        let issuer = Issuer::from_ca_cert_der(&self.ca, &*self.key)?;
        let leaf = params.signed_by(&*key, &issuer)?;
        let der = Zeroizing::new(PrivateKeyDer::from(
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()),
        ));
        let sign = rustls::crypto::ring::sign::any_ecdsa_type(&der)?;
        let cert = Arc::new(CertifiedKey::new(
            vec![leaf.der().clone(), self.ca.clone()],
            sign,
        ));
        *cached = Some((expires, Arc::clone(&cert)));
        Ok(cert)
    }
}

impl ResolvesServerCert for LeafIssuer {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.certificate(OffsetDateTime::now_utc).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renews_at_threshold_and_refuses_expired_issuer() {
        let now = OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap();
        let mut params =
            CertificateParams::new(vec!["localhost".into(), "127.0.0.1".into()]).unwrap();
        params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        params.not_before = now - Duration::days(1);
        params.not_after = now + Duration::days(120);
        let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        let cert = params.self_signed(&key).unwrap();
        let wrong_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
        assert!(LeafIssuer::new(cert.der().clone(), &wrong_key.serialized_der().into()).is_err());
        let issuer = LeafIssuer::new(cert.der().clone(), &key.serialized_der().into()).unwrap();
        let first = issuer.certificate(|| now).unwrap();
        let threshold = now + Duration::days(89);
        assert!(Arc::ptr_eq(
            &first,
            &issuer
                .certificate(|| threshold - Duration::seconds(1))
                .unwrap()
        ));
        let renewed = issuer.certificate(|| threshold).unwrap();
        assert_ne!(first.cert[0], renewed.cert[0]);
        let (_, leaf) = parse_x509_certificate(&renewed.cert[0]).unwrap();
        assert_eq!(leaf.validity().not_after.to_datetime(), params.not_after);
        // The time checked for expiry must be sampled after acquiring the cache lock.
        assert!(
            issuer
                .certificate(|| {
                    assert!(matches!(
                        issuer.cached.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    params.not_after
                })
                .is_err()
        );
    }
}
