use super::*;
use rustls::pki_types::ServerName;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::process::Command;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use uuid::Uuid;

pub(crate) const SERVER_NAME: &str = "core.whatsapp.orkestr.invalid";

/// Short-lived synthetic PKI: a Core CA and server certificate, a leaf CA and
/// leaf client certificate, and a self-signed stranger.
pub(crate) struct Pki {
    pub dir: PathBuf,
}

impl Pki {
    pub fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("whatsapp-listener-{}", Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let pki = Self { dir };
        pki.authority("core-ca");
        pki.authority("leaf-ca");
        pki.issue(
            "core",
            "core-ca",
            &format!("subjectAltName=DNS:{SERVER_NAME}\nextendedKeyUsage=serverAuth\n"),
        );
        pki.issue("leaf", "leaf-ca", "extendedKeyUsage=clientAuth\n");
        pki.authority("stranger");
        pki
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn openssl(&self, args: &[&str]) {
        let status = Command::new("openssl")
            .args(args)
            .current_dir(&self.dir)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("openssl is required for the synthetic PKI");
        assert!(status.success(), "openssl {args:?}");
    }

    fn key(&self, name: &str) {
        let key = format!("{name}.key");
        self.openssl(&[
            "genpkey",
            "-algorithm",
            "EC",
            "-pkeyopt",
            "ec_paramgen_curve:P-256",
            "-out",
            &key,
        ]);
        std::fs::set_permissions(self.path(&key), std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    fn authority(&self, name: &str) {
        self.key(name);
        self.openssl(&[
            "req",
            "-x509",
            "-new",
            "-key",
            &format!("{name}.key"),
            "-out",
            &format!("{name}.pem"),
            "-days",
            "1",
            "-subj",
            &format!("/CN=synthetic-{name}"),
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,digitalSignature",
        ]);
    }

    fn issue(&self, name: &str, authority: &str, extensions: &str) {
        self.key(name);
        std::fs::write(
            self.path(&format!("{name}.ext")),
            format!("basicConstraints=CA:FALSE\n{extensions}"),
        )
        .unwrap();
        self.openssl(&[
            "req",
            "-new",
            "-key",
            &format!("{name}.key"),
            "-out",
            &format!("{name}.csr"),
            "-subj",
            &format!("/CN=synthetic-{name}"),
        ]);
        self.openssl(&[
            "x509",
            "-req",
            "-in",
            &format!("{name}.csr"),
            "-CA",
            &format!("{authority}.pem"),
            "-CAkey",
            &format!("{authority}.key"),
            "-CAcreateserial",
            "-out",
            &format!("{name}.pem"),
            "-days",
            "1",
            "-extfile",
            &format!("{name}.ext"),
        ]);
    }

    /// Lowercase hexadecimal SHA-256 of a certificate's DER, as Core enrolls it.
    pub fn fingerprint(&self, name: &str) -> String {
        let der = CertificateDer::from_pem_file(self.path(&format!("{name}.pem"))).unwrap();
        format!("{:x}", Sha256::digest(der.as_ref()))
    }

    pub fn listener(&self, socket: &Path) -> ListenerConfig {
        ListenerConfig {
            socket: socket.to_path_buf(),
            certificate_chain: self.path("core.pem"),
            private_key: self.path("core.key"),
            client_ca: self.path("leaf-ca.pem"),
        }
    }

    /// A leaf connection authenticated with `client`, or none.
    pub async fn connect(
        &self,
        socket: &Path,
        client: Option<&str>,
    ) -> io::Result<tokio_rustls::client::TlsStream<UnixStream>> {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_file(self.path("core-ca.pem")).unwrap())
            .unwrap();
        let builder = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots);
        let config = match client {
            Some(name) => builder
                .with_client_auth_cert(
                    vec![CertificateDer::from_pem_file(self.path(&format!("{name}.pem"))).unwrap()],
                    PrivateKeyDer::from_pem_file(self.path(&format!("{name}.key"))).unwrap(),
                )
                .unwrap(),
            None => builder.with_no_client_auth(),
        };
        let stream = UnixStream::connect(socket).await?;
        let mut tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect(ServerName::try_from(SERVER_NAME).unwrap(), stream)
            .await?;
        // TLS 1.3 reports a refused client certificate after the handshake.
        tls.flush().await?;
        Ok(tls)
    }
}

impl Drop for Pki {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(crate) async fn call<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    stream: &mut S,
    method: &str,
    value: Value,
    bytes: &[u8],
) -> io::Result<Value> {
    let request =
        serde_json::to_vec(&json!({"kind":"request","id":"fixture","method":method,"value":value}))
            .unwrap();
    stream.write_u32(request.len() as u32).await?;
    stream.write_u32(bytes.len() as u32).await?;
    stream.write_all(&request).await?;
    stream.write_all(bytes).await?;
    stream.flush().await?;
    let size = stream.read_u32().await? as usize;
    assert_eq!(stream.read_u32().await?, 0);
    let mut response = vec![0; size];
    stream.read_exact(&mut response).await?;
    Ok(serde_json::from_slice(&response).unwrap())
}

#[tokio::test]
async fn listener_requires_a_leaf_certificate_from_the_client_ca() {
    let pki = Pki::new();
    let store = Store::open(&pki.path("core.sqlite3")).await.unwrap();
    let socket = pki.path("leaf.sock");
    let listener = WhatsAppListener::bind(&pki.listener(&socket), store)
        .await
        .unwrap();
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, SOCKET_MODE);

    for client in [None, Some("stranger")] {
        let refused = async {
            let mut tls = pki.connect(&socket, client).await?;
            call(
                &mut tls,
                "grant_session",
                json!({"account_id":"fixture-sender"}),
                &[],
            )
            .await
        };
        assert!(refused.await.is_err(), "{client:?} must be refused");
    }
    // An authenticated leaf without an enrolled account gets a refusal frame.
    let mut tls = pki.connect(&socket, Some("leaf")).await.unwrap();
    let refused = call(
        &mut tls,
        "grant_session",
        json!({"account_id":"fixture-sender"}),
        &[],
    )
    .await
    .unwrap();
    assert_eq!(refused["ok"], false);
    drop(tls);
    listener.shutdown().await;
    assert!(!socket.exists());
}

#[tokio::test]
async fn listener_refuses_shared_keys_and_foreign_files_at_the_socket_path() {
    let pki = Pki::new();
    let store = Store::open(&pki.path("core.sqlite3")).await.unwrap();
    let socket = pki.path("leaf.sock");
    std::fs::write(&socket, b"not a socket").unwrap();
    assert_eq!(
        WhatsAppListener::bind(&pki.listener(&socket), store.clone())
            .await
            .err()
            .map(|error| error.kind()),
        Some(ErrorKind::AlreadyExists)
    );
    std::fs::remove_file(&socket).unwrap();
    std::fs::set_permissions(pki.path("core.key"), std::fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(
        WhatsAppListener::bind(&pki.listener(&socket), store)
            .await
            .err()
            .map(|error| error.kind()),
        Some(ErrorKind::PermissionDenied)
    );
    assert!(!socket.exists());
}
