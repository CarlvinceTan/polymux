//! The private key behind one agent identity, and the signatures it gives.
//! Go's agent (`x/crypto/ssh`) serves Ed25519, RSA and ECDSA (P-256, P-384, P-521)
//! keys; this module parses the same OpenSSH and PEM encodings and signs the same
//! way, including the RSA algorithm a client asks for in the sign flags.

use super::{Cursor, put_string};
use base64::Engine as _;
use p256::ecdsa::signature::Signer as _;
use ring::signature::{Ed25519KeyPair, KeyPair as _};
use rsa::{
    BigUint, Pkcs1v15Sign, RsaPrivateKey,
    pkcs1::DecodeRsaPrivateKey as _,
    pkcs8::DecodePrivateKey as _,
    traits::{PrivateKeyParts as _, PublicKeyParts as _},
};
use sha1::{Digest as _, Sha1};
use sha2::{Sha256, Sha512};

const RSA_SHA2_256: u32 = 2;
const RSA_SHA2_512: u32 = 4;

#[derive(Clone)]
pub(super) enum Material {
    Ed25519 { seed: [u8; 32], public: [u8; 32] },
    Rsa(Box<RsaPrivateKey>),
    P256(p256::ecdsa::SigningKey),
    P384(p384::ecdsa::SigningKey),
    P521(p521::ecdsa::SigningKey),
}

/// An SSH mpint: big-endian, no leading zeros, a zero byte when the top bit is set.
fn put_mpint(out: &mut Vec<u8>, value: &[u8]) {
    let start = value.iter().position(|b| *b != 0).unwrap_or(value.len());
    let value = &value[start..];
    if value.first().is_some_and(|b| b & 0x80 != 0) {
        let mut padded = vec![0];
        padded.extend_from_slice(value);
        put_string(out, &padded);
    } else {
        put_string(out, value);
    }
}

fn point(key: &impl EncodedPoint) -> Vec<u8> {
    key.point()
}

trait EncodedPoint {
    fn point(&self) -> Vec<u8>;
}

macro_rules! encoded_point {
    ($($key:ty),*) => {$(
        impl EncodedPoint for $key {
            fn point(&self) -> Vec<u8> {
                self.verifying_key().to_encoded_point(false).as_bytes().to_vec()
            }
        }
    )*};
}
encoded_point!(p256::ecdsa::SigningKey, p384::ecdsa::SigningKey);

impl EncodedPoint for p521::ecdsa::SigningKey {
    fn point(&self) -> Vec<u8> {
        p521::ecdsa::VerifyingKey::from(self)
            .to_encoded_point(false)
            .as_bytes()
            .to_vec()
    }
}

impl Material {
    /// The algorithm name an SSH public key blob starts with.
    pub(super) fn algorithm(&self) -> &'static str {
        match self {
            Self::Ed25519 { .. } => "ssh-ed25519",
            Self::Rsa(_) => "ssh-rsa",
            Self::P256(_) => "ecdsa-sha2-nistp256",
            Self::P384(_) => "ecdsa-sha2-nistp384",
            Self::P521(_) => "ecdsa-sha2-nistp521",
        }
    }

    /// The public key as SSH writes it.
    pub(super) fn blob(&self) -> Vec<u8> {
        let mut blob = Vec::new();
        put_string(&mut blob, self.algorithm().as_bytes());
        match self {
            Self::Ed25519 { public, .. } => put_string(&mut blob, public),
            Self::Rsa(key) => {
                put_mpint(&mut blob, &key.e().to_bytes_be());
                put_mpint(&mut blob, &key.n().to_bytes_be());
            }
            Self::P256(key) => {
                put_string(&mut blob, b"nistp256");
                put_string(&mut blob, &point(key));
            }
            Self::P384(key) => {
                put_string(&mut blob, b"nistp384");
                put_string(&mut blob, &point(key));
            }
            Self::P521(key) => {
                put_string(&mut blob, b"nistp521");
                put_string(&mut blob, &point(key));
            }
        }
        blob
    }

    /// The signature SSH carries in a sign response, or nothing when the flags ask
    /// for what the key cannot give. Only RSA has a choice of algorithm.
    pub(super) fn sign(&self, data: &[u8], flags: u32) -> Option<Vec<u8>> {
        let (algorithm, signature) = match self {
            Self::Rsa(key) => {
                let (algorithm, signed) = match flags {
                    0 => (
                        "ssh-rsa",
                        key.sign(Pkcs1v15Sign::new::<Sha1>(), &Sha1::digest(data)),
                    ),
                    RSA_SHA2_256 => (
                        "rsa-sha2-256",
                        key.sign(Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(data)),
                    ),
                    RSA_SHA2_512 => (
                        "rsa-sha2-512",
                        key.sign(Pkcs1v15Sign::new::<Sha512>(), &Sha512::digest(data)),
                    ),
                    _ => return None,
                };
                (algorithm, signed.ok()?)
            }
            _ if flags != 0 => return None,
            Self::Ed25519 { seed, public } => {
                let pair = Ed25519KeyPair::from_seed_and_public_key(seed, public).ok()?;
                ("ssh-ed25519", pair.sign(data).as_ref().to_vec())
            }
            Self::P256(key) => {
                let signature: p256::ecdsa::Signature = key.sign(data);
                ("ecdsa-sha2-nistp256", pair_of(&signature.to_bytes()))
            }
            Self::P384(key) => {
                let signature: p384::ecdsa::Signature = key.sign(data);
                ("ecdsa-sha2-nistp384", pair_of(&signature.to_bytes()))
            }
            Self::P521(key) => {
                let signature: p521::ecdsa::Signature = key.sign(data);
                ("ecdsa-sha2-nistp521", pair_of(&signature.to_bytes()))
            }
        };
        let mut signed = Vec::new();
        put_string(&mut signed, algorithm.as_bytes());
        put_string(&mut signed, &signature);
        Some(signed)
    }
}

/// An ECDSA signature as SSH writes it: the two halves as mpints in one string.
fn pair_of(fixed: &[u8]) -> Vec<u8> {
    let (r, s) = fixed.split_at(fixed.len() / 2);
    let mut inner = Vec::new();
    put_mpint(&mut inner, r);
    put_mpint(&mut inner, s);
    inner
}

/// An unencrypted private key in OpenSSH or PEM form, with its own comment if it
/// carries one. Encrypted keys cannot sign through the socket, as in Go.
pub(super) fn parse(text: &str) -> Option<(Material, String)> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let label = lines
        .next()?
        .strip_prefix("-----BEGIN ")?
        .strip_suffix("-----")?
        .to_owned();
    let mut body = String::new();
    let mut ended = false;
    for line in lines {
        if line.starts_with("-----END ") {
            ended = true;
            break;
        }
        // A legacy passphrase-protected PEM has headers; Go reports it as locked.
        if line.contains(':') {
            return None;
        }
        body.push_str(line);
    }
    if !ended {
        return None;
    }
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .ok()?;
    match label.as_str() {
        "OPENSSH PRIVATE KEY" => openssh(&der),
        "RSA PRIVATE KEY" => Some((
            Material::Rsa(Box::new(RsaPrivateKey::from_pkcs1_der(&der).ok()?)),
            String::new(),
        )),
        "EC PRIVATE KEY" => Some((sec1(&der)?, String::new())),
        "PRIVATE KEY" => Some((pkcs8(&der)?, String::new())),
        _ => None,
    }
}

fn sec1(der: &[u8]) -> Option<Material> {
    if let Ok(key) = p256::SecretKey::from_sec1_der(der) {
        return Some(Material::P256(key.into()));
    }
    if let Ok(key) = p384::SecretKey::from_sec1_der(der) {
        return Some(Material::P384(key.into()));
    }
    let key = p521::SecretKey::from_sec1_der(der).ok()?;
    p521_signer(&key)
}

fn p521_signer(key: &p521::SecretKey) -> Option<Material> {
    p521::ecdsa::SigningKey::from_bytes(&key.to_bytes())
        .ok()
        .map(Material::P521)
}

fn pkcs8(der: &[u8]) -> Option<Material> {
    if let Ok(key) = RsaPrivateKey::from_pkcs8_der(der) {
        return Some(Material::Rsa(Box::new(key)));
    }
    if let Ok(key) = p256::ecdsa::SigningKey::from_pkcs8_der(der) {
        return Some(Material::P256(key));
    }
    if let Ok(key) = p384::ecdsa::SigningKey::from_pkcs8_der(der) {
        return Some(Material::P384(key));
    }
    if let Ok(key) = p521::SecretKey::from_pkcs8_der(der) {
        return p521_signer(&key);
    }
    // Ed25519 PKCS#8: the fixed header, then the 32 byte seed.
    const HEADER: [u8; 16] = [
        0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let seed: [u8; 32] = der.strip_prefix(&HEADER)?.try_into().ok()?;
    let pair = Ed25519KeyPair::from_seed_unchecked(&seed).ok()?;
    Some(Material::Ed25519 {
        seed,
        public: pair.public_key().as_ref().try_into().ok()?,
    })
}

fn left_pad(value: &[u8], width: usize) -> Option<Vec<u8>> {
    let start = value.iter().position(|b| *b != 0).unwrap_or(value.len());
    let value = &value[start..];
    let mut out = vec![0; width.checked_sub(value.len())?];
    out.extend_from_slice(value);
    Some(out)
}

fn openssh(raw: &[u8]) -> Option<(Material, String)> {
    let magic = b"openssh-key-v1\0";
    let mut cursor = Cursor::new(raw.strip_prefix(magic.as_slice())?);
    let cipher = cursor.string()?;
    let kdf = cursor.string()?;
    let _options = cursor.string()?;
    if cipher != b"none" || kdf != b"none" || cursor.u32()? != 1 {
        return None;
    }
    let _public = cursor.string()?;
    let mut cursor = Cursor::new(cursor.string()?);
    if cursor.u32()? != cursor.u32()? {
        return None;
    }
    let algorithm = cursor.string()?;
    let material = match algorithm {
        b"ssh-ed25519" => {
            let public = cursor.string()?;
            let secret = cursor.string()?;
            if public.len() != 32 || secret.len() != 64 || secret[32..] != *public {
                return None;
            }
            Material::Ed25519 {
                seed: secret[..32].try_into().ok()?,
                public: public.try_into().ok()?,
            }
        }
        b"ssh-rsa" => {
            let mut next = || cursor.string().map(BigUint::from_bytes_be);
            let (n, e, d, _iqmp, p, q) = (next()?, next()?, next()?, next()?, next()?, next()?);
            let key = RsaPrivateKey::from_components(n, e, d, vec![p, q]).ok()?;
            key.validate().ok()?;
            Material::Rsa(Box::new(key))
        }
        b"ecdsa-sha2-nistp256" | b"ecdsa-sha2-nistp384" | b"ecdsa-sha2-nistp521" => {
            let _curve = cursor.string()?;
            let q = cursor.string()?;
            let d = cursor.string()?;
            let material = match algorithm {
                b"ecdsa-sha2-nistp256" => {
                    Material::P256(p256::ecdsa::SigningKey::from_slice(&left_pad(d, 32)?).ok()?)
                }
                b"ecdsa-sha2-nistp384" => {
                    Material::P384(p384::ecdsa::SigningKey::from_slice(&left_pad(d, 48)?).ok()?)
                }
                _ => Material::P521(p521::ecdsa::SigningKey::from_slice(&left_pad(d, 66)?).ok()?),
            };
            // The stored point must belong to the stored scalar.
            let derived = match &material {
                Material::P256(key) => point(key),
                Material::P384(key) => point(key),
                Material::P521(key) => point(key),
                _ => return None,
            };
            if derived != q {
                return None;
            }
            material
        }
        _ => return None,
    };
    let comment = String::from_utf8_lossy(cursor.string().unwrap_or_default()).into_owned();
    Some((material, comment))
}
