use std::{error::Error, fs::File, io::BufReader, path::Path, sync::Arc};
use tokio_rustls::{TlsAcceptor, rustls};

pub(crate) fn open(db: &Path) -> Result<TlsAcceptor, Box<dyn Error + Send + Sync>> {
    let db = db.canonicalize()?;
    let dir = db.parent().ok_or("missing fixture database directory")?;
    let open = |name: &str| {
        let file = dir.join("devices").join(name);
        if file.canonicalize()? != file {
            return Err(std::io::Error::other(
                "TLS files must be inside the fixture directory",
            ));
        }
        File::open(file).map(BufReader::new)
    };
    let chain =
        rustls_pemfile::certs(&mut open("fixture-chain.pem")?).collect::<Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut open("fixture-key.pem")?)?
        .ok_or("missing fixture TLS key")?;
    let mut config =
        rustls::ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
            .with_no_client_auth()
            .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(TlsAcceptor::from(Arc::new(config)))
}
