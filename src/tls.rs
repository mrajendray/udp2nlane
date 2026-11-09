//! TLS for the wss lane transport: rustls with the ring provider (no aws-lc, no C build). The server loads PEM files or generates a self-signed certificate (kept next to
//! the key file so the pin survives restarts) and prints its SHA-256 pin; the client verifies with a pin (`-tls-pin`) or a CA file (`-tls-ca`).
//! TLS only lets the connection look like and pass as HTTPS: the lane identity is still the Ed25519 handshake inside, so a right certificate alone never admits anyone.
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{
    ring, verify_tls12_signature, verify_tls13_signature, CryptoProvider, WebPkiSupportedAlgorithms,
};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{
    ClientConfig, DigitallySignedStruct, Error, RootCertStore, ServerConfig, SignatureScheme,
};
use sha2::{Digest, Sha256};
use std::sync::Arc;

fn provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

pub fn pin_of(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// (config, pin of the certificate it serves). Files given: they are used, and created (self-signed) when both are missing. None: files next to `key_file`.
pub fn server_config(
    cert: Option<&str>,
    key: Option<&str>,
    key_file: &str,
) -> Result<(Arc<ServerConfig>, String), String> {
    let (cp, kp) = match (cert, key) {
        (Some(c), Some(k)) => (c.to_string(), k.to_string()),
        (None, None) => (format!("{key_file}.tls.crt"), format!("{key_file}.tls.key")),
        _ => return Err("-tls-cert and -tls-key go together".into()),
    };
    if !std::path::Path::new(&cp).exists() && !std::path::Path::new(&kp).exists() {
        let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
            .map_err(|e| e.to_string())?;
        std::fs::write(&cp, ck.cert.pem()).map_err(|e| format!("{cp}: {e}"))?;
        std::fs::write(&kp, ck.key_pair.serialize_pem()).map_err(|e| format!("{kp}: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&kp, std::fs::Permissions::from_mode(0o600));
        }
        eprintln!("[tls] generated a self-signed certificate: {cp} / {kp}");
    }
    let chain: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(&cp)
        .map_err(|e| format!("{cp}: {e}"))?
        .collect::<Result<_, _>>()
        .map_err(|e| format!("{cp}: {e}"))?;
    let first = chain
        .first()
        .ok_or_else(|| format!("{cp}: no certificate"))?;
    let pin = pin_of(first.as_ref());
    let key = PrivateKeyDer::from_pem_file(&kp).map_err(|e| format!("{kp}: {e}"))?;
    let cfg = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|e| e.to_string())?;
    Ok((Arc::new(cfg), pin))
}

#[derive(Debug)]
struct PinVerifier {
    pin: String,
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for PinVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _inter: &[CertificateDer<'_>],
        _name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        if pin_of(end_entity.as_ref()) == self.pin {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(Error::General(
                "server certificate does not match -tls-pin".into(),
            ))
        }
    }
    fn verify_tls12_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(m, c, d, &self.algs)
    }
    fn verify_tls13_signature(
        &self,
        m: &[u8],
        c: &CertificateDer<'_>,
        d: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

pub fn client_config(pin: Option<&str>, ca: Option<&str>) -> Result<Arc<ClientConfig>, String> {
    let b = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;
    let cfg = match (pin, ca) {
        (Some(p), _) => {
            let p = p.trim().to_ascii_lowercase().replace(':', "");
            if p.len() != 64 || !p.bytes().all(|c| c.is_ascii_hexdigit()) {
                return Err("-tls-pin: expected 64 hex digits (SHA-256 of the certificate)".into());
            }
            b.dangerous()
                .with_custom_certificate_verifier(Arc::new(PinVerifier {
                    pin: p,
                    algs: provider().signature_verification_algorithms,
                }))
                .with_no_client_auth()
        }
        (None, Some(f)) => {
            let mut roots = RootCertStore::empty();
            for c in CertificateDer::pem_file_iter(f).map_err(|e| format!("{f}: {e}"))? {
                roots
                    .add(c.map_err(|e| format!("{f}: {e}"))?)
                    .map_err(|e| e.to_string())?;
            }
            b.with_root_certificates(roots).with_no_client_auth()
        }
        (None, None) => return Err("wss needs -tls-pin HEX or -tls-ca FILE".into()),
    };
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn pair(client_pin: Option<String>) -> Result<Vec<u8>, String> {
        let dir = std::env::temp_dir().join(format!(
            "u2n-tls-{}-{}",
            std::process::id(),
            client_pin.is_some() as u8
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let kf = dir.join("k").to_string_lossy().into_owned();
        let (sc, pin) = server_config(None, None, &kf)?;
        let (sc2, pin2) = server_config(None, None, &kf)?; // second start loads the same files: same pin
        assert_eq!(pin, pin2);
        drop(sc2);
        let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = ln.local_addr().unwrap();
        let acc = tokio_rustls::TlsAcceptor::from(sc);
        let srv = tokio::spawn(async move {
            let (c, _) = ln.accept().await.unwrap();
            if let Ok(mut t) = acc.accept(c).await {
                let mut b = [0u8; 5];
                t.read_exact(&mut b).await.unwrap();
                t.write_all(&b).await.unwrap();
                t.flush().await.unwrap();
            }
        });
        let cc = client_config(Some(&client_pin.unwrap_or(pin)), None)?;
        let c = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut t = tokio_rustls::TlsConnector::from(cc)
            .connect(ServerName::try_from("localhost").unwrap(), c)
            .await
            .map_err(|e| e.to_string())?;
        t.write_all(b"hello").await.unwrap();
        t.flush().await.unwrap();
        let mut b = vec![0u8; 5];
        t.read_exact(&mut b).await.map_err(|e| e.to_string())?;
        let _ = srv.await;
        Ok(b)
    }

    #[tokio::test]
    async fn pinned_connection_works_and_a_wrong_pin_is_refused() {
        assert_eq!(pair(None).await.unwrap(), b"hello");
        assert!(pair(Some("00".repeat(32))).await.is_err());
    }
}
