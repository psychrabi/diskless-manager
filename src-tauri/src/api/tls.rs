//! Optional HTTPS listener for the management UI.
//!
//! It serves the same router as the HTTP listener, which always stays up
//! because Windows report clients use it. Nothing here may stop the server: a
//! bad address, certificate, or key is logged and only HTTPS stays unavailable.

use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use anyhow::Context as _;
use chrono::Datelike;
use hyper_util::{
    rt::{TokioIo, TokioTimer},
    service::TowerToHyperService,
};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::{watch, OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};
use tokio_rustls::{
    rustls::{
        self,
        client::{danger::ServerCertVerifier, WebPkiServerVerifier},
        crypto::CryptoProvider,
        pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName, UnixTime},
        CertificateError, RootCertStore, ServerConfig,
    },
    server::TlsStream,
    TlsAcceptor,
};
use tower::Service;

const ADDRESS_VARIABLE: &str = "DISKLESS_HTTPS_ADDR";
const CERTIFICATE_VARIABLE: &str = "DISKLESS_HTTPS_CERT";
const KEY_VARIABLE: &str = "DISKLESS_HTTPS_KEY";

/// Holds the generated key and certificate together, so replacing the file is
/// atomic and can never leave a key that belongs to another certificate.
const GENERATED_FILE: &str = "https-self-signed.pem";
/// Apple platforms refuse certificates that are valid for longer.
const GENERATED_VALIDITY_DAYS: i64 = 825;
/// Replaced this long before it expires, while the old one still works.
const RENEW_BEFORE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// Far above any real certificate chain or key.
const MAX_PEM_BYTES: u64 = 1024 * 1024;

#[derive(Debug, PartialEq)]
struct HttpsConfig {
    addr: SocketAddr,
    /// Administrator-supplied certificate chain and key; generated when unset.
    files: Option<(PathBuf, PathBuf)>,
}

impl HttpsConfig {
    /// Returns `None` when HTTPS is not configured.
    fn from_variables(get: impl Fn(&str) -> Option<String>) -> anyhow::Result<Option<Self>> {
        let get = |name| get(name).filter(|value| !value.trim().is_empty());
        let files = match (get(CERTIFICATE_VARIABLE), get(KEY_VARIABLE)) {
            (Some(certificate), Some(key)) => Some((certificate.into(), key.into())),
            (None, None) => None,
            _ => anyhow::bail!("set both {CERTIFICATE_VARIABLE} and {KEY_VARIABLE}, or neither"),
        };
        let Some(addr) = get(ADDRESS_VARIABLE) else {
            anyhow::ensure!(
                files.is_none(),
                "a certificate is configured, but {ADDRESS_VARIABLE} is not set"
            );
            return Ok(None);
        };
        let addr = super::server::api_address(Some(&addr)).context(ADDRESS_VARIABLE)?;
        Ok(Some(Self { addr, files }))
    }
}

/// Serves `router` over HTTPS until shutdown, if the environment asks for it.
///
/// Every failure is logged and leaves the rest of the server running.
pub async fn run(
    router: axum::Router,
    data_dir: PathBuf,
    server_ip: String,
    shutdown: watch::Receiver<bool>,
) {
    let result = async {
        let Some(config) = HttpsConfig::from_variables(|name| std::env::var(name).ok())? else {
            return Ok(());
        };
        let listener = bind(config, data_dir, server_ip).await?;
        serve(listener, router, shutdown).await
    }
    .await;
    if let Err(error) = result {
        tracing::error!("HTTPS is unavailable; the HTTP listener is not affected: {error:#}");
    }
}

async fn bind(
    config: HttpsConfig,
    data_dir: PathBuf,
    server_ip: String,
) -> anyhow::Result<HttpsListener> {
    let (tls, renewal) = match config.files {
        Some((certificate, key)) => {
            let load = move || load_server_config(&certificate, &key);
            (blocking(load).await?, None)
        }
        None => {
            let mut renewal = Renewal {
                data_dir,
                server_ip,
                active: String::new(),
            };
            let generated = renewal.check().await?;
            generated.log_fingerprint();
            renewal.active.clone_from(&generated.fingerprint);
            (generated.config, Some(renewal))
        }
    };
    let tcp = super::server::bind_listener(config.addr).await?;
    tracing::info!("HTTPS listener bound to {}", tcp.local_addr()?);
    Ok(HttpsListener {
        tcp,
        tls: Arc::new(tls),
        renewal,
        limits: Limits::default(),
    })
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .context("loading the HTTPS certificate did not complete")?
}

/// Keeps the self-signed certificate current while the server runs.
struct Renewal {
    data_dir: PathBuf,
    server_ip: String,
    /// Fingerprint of the certificate in use.
    active: String,
}

impl Renewal {
    async fn check(&self) -> anyhow::Result<Generated> {
        let (data_dir, server_ip) = (self.data_dir.clone(), self.server_ip.clone());
        blocking(move || generated_server_config(&data_dir, &server_ip)).await
    }
}

#[derive(Clone, Copy)]
struct Limits {
    /// Open connections, including WebSockets. Further ones wait in the
    /// kernel's accept queue.
    connections: usize,
    /// Connections that have not finished the TLS handshake.
    handshakes: usize,
    handshake_timeout: Duration,
    /// Covers receiving a complete request header, so it also closes
    /// connections that stay idle between requests.
    header_timeout: Duration,
    renewal_interval: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            connections: 512,
            handshakes: 128,
            handshake_timeout: Duration::from_secs(10),
            header_timeout: Duration::from_secs(20),
            renewal_interval: Duration::from_secs(24 * 60 * 60),
        }
    }
}

struct HttpsListener {
    tcp: TcpListener,
    tls: Arc<ServerConfig>,
    /// Set for the generated certificate only.
    renewal: Option<Renewal>,
    limits: Limits,
}

/// Serves until shutdown, then lets active requests finish.
///
/// `axum::serve` is not used because it sets no Hyper timer, which leaves
/// peers that never complete a request header connected forever.
async fn serve(
    mut listener: HttpsListener,
    router: axum::Router,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let limits = listener.limits;
    let connections = Arc::new(Semaphore::new(limits.connections));
    let handshakes = Arc::new(Semaphore::new(limits.handshakes));
    let mut tasks = JoinSet::new();
    let mut renewal_timer = tokio::time::interval_at(
        tokio::time::Instant::now() + limits.renewal_interval,
        limits.renewal_interval,
    );
    loop {
        tokio::select! {
            () = stopped(&mut shutdown) => break,
            accepted = accept(&mut listener.tcp, &connections, &handshakes) => {
                let (stream, peer, open, handshaking) = accepted?;
                let tls = TlsAcceptor::from(listener.tls.clone());
                let (router, shutdown) = (router.clone(), shutdown.clone());
                tasks.spawn(async move {
                    let mut stopping = shutdown.clone();
                    let stream = tokio::select! {
                        () = stopped(&mut stopping) => return,
                        stream = handshake(tls, stream, peer, limits.handshake_timeout) => stream,
                    };
                    drop(handshaking);
                    if let Some(stream) = stream {
                        let stream = CountedStream { stream, _open: open };
                        serve_connection(stream, peer, router, limits.header_timeout, shutdown)
                            .await;
                    }
                });
            }
            Some(finished) = tasks.join_next() => {
                if let Err(error) = finished {
                    tracing::error!("HTTPS connection task failed: {error}");
                }
            }
            _ = renewal_timer.tick(), if listener.renewal.is_some() => {
                let Some(renewal) = &mut listener.renewal else { continue };
                match renewal.check().await {
                    // Also picks up a file replaced by someone else. Open
                    // connections keep the certificate they started with.
                    Ok(current) if current.fingerprint != renewal.active => {
                        current.log_fingerprint();
                        renewal.active = current.fingerprint;
                        listener.tls = Arc::new(current.config);
                    }
                    Ok(_) => {}
                    Err(error) => tracing::error!(
                        "could not renew the HTTPS certificate; keeping the current one: {error:#}"
                    ),
                }
            }
        }
    }
    drop(listener);
    while tasks.join_next().await.is_some() {}
    Ok(())
}

async fn stopped(shutdown: &mut watch::Receiver<bool>) {
    // An error means the sender is gone, which is also a shutdown.
    let _ = shutdown.wait_for(|stop| *stop).await;
}

/// Waits for both limits before taking a connection from the kernel.
async fn accept(
    tcp: &mut TcpListener,
    connections: &Arc<Semaphore>,
    handshakes: &Arc<Semaphore>,
) -> anyhow::Result<(
    TcpStream,
    SocketAddr,
    OwnedSemaphorePermit,
    OwnedSemaphorePermit,
)> {
    let open = connections.clone().acquire_owned().await?;
    let handshaking = handshakes.clone().acquire_owned().await?;
    // axum's TCP accept logs and retries its own errors.
    let (stream, peer) = axum::serve::Listener::accept(tcp).await;
    Ok((stream, peer, open, handshaking))
}

async fn handshake(
    tls: TlsAcceptor,
    stream: TcpStream,
    peer: SocketAddr,
    limit: Duration,
) -> Option<TlsStream<TcpStream>> {
    match tokio::time::timeout(limit, tls.accept(stream)).await {
        Ok(Ok(stream)) => Some(stream),
        // Routine: port scans, and browsers that have not accepted the
        // self-signed certificate yet.
        Ok(Err(error)) => {
            tracing::debug!(%peer, %error, "TLS handshake failed");
            None
        }
        Err(_) => {
            tracing::debug!(%peer, "TLS handshake timed out");
            None
        }
    }
}

async fn serve_connection(
    stream: CountedStream,
    peer: SocketAddr,
    router: axum::Router,
    header_timeout: Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    // Adds `ConnectInfo<SocketAddr>`, which rate limits and client checks use.
    let service = router
        .into_make_service_with_connect_info::<SocketAddr>()
        .call(peer)
        .await
        .unwrap_or_else(|error| match error {});
    // HTTP/1 only, like the HTTP listener. Hyper's version-detecting builder
    // would wait for the first bytes without a deadline.
    let connection = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service))
        .with_upgrades();
    let mut connection = std::pin::pin!(connection);
    let result = tokio::select! {
        result = connection.as_mut() => result,
        () = stopped(&mut shutdown) => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(error) = result {
        tracing::debug!(%peer, %error, "HTTPS connection closed");
    }
}

/// Holds a connection slot until the socket is dropped.
///
/// The slot belongs to the stream, not to the serving task, because a
/// WebSocket takes the stream over and outlives that task.
struct CountedStream {
    stream: TlsStream<TcpStream>,
    _open: OwnedSemaphorePermit,
}

impl AsyncRead for CountedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for CountedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(context, buffer)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffers: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(context, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

/// The same provider the HTTP client uses, so only one is linked.
///
/// rustls deprecates it only for lacking post-quantum key exchange. The
/// replacement would add a second cryptography library built from C.
#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn load_server_config(certificate: &Path, key: &Path) -> anyhow::Result<ServerConfig> {
    let pem = open_regular(certificate)
        .and_then(|(file, _)| read_bounded(file))
        .with_context(|| format!("cannot read certificate {}", certificate.display()))?;
    let chain = parse_chain(&pem)
        .with_context(|| format!("invalid certificate file {}", certificate.display()))?;
    let key_pem = read_private(key, service_uid())?;
    server_config(chain, &key_pem).with_context(|| {
        format!(
            "cannot use certificate {} with private key {}",
            certificate.display(),
            key.display()
        )
    })
}

fn parse_chain(pem: &[u8]) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let chain = CertificateDer::pem_slice_iter(pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| anyhow::anyhow!("the PEM data is damaged"))?;
    anyhow::ensure!(!chain.is_empty(), "it contains no PEM certificate");
    Ok(chain)
}

/// Errors never repeat the parser's message, which could quote the key.
fn server_config(
    chain: Vec<CertificateDer<'static>>,
    key_pem: &[u8],
) -> anyhow::Result<ServerConfig> {
    let key = PrivateKeyDer::from_pem_slice(key_pem)
        .map_err(|_| anyhow::anyhow!("the key file has no valid, unencrypted PEM private key"))?;
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// Opens a regular file without waiting, so a FIFO cannot block the caller.
/// The checks use the opened file, which cannot be swapped afterwards.
fn open_regular(path: &Path) -> anyhow::Result<(std::fs::File, std::fs::Metadata)> {
    use std::os::unix::fs::OpenOptionsExt;
    let flags = rustix::fs::OFlags::NONBLOCK | rustix::fs::OFlags::NOCTTY;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits() as i32)
        .open(path)?;
    let metadata = file.metadata()?;
    anyhow::ensure!(metadata.is_file(), "it is not a regular file");
    Ok((file, metadata))
}

fn read_bounded(file: std::fs::File) -> anyhow::Result<Vec<u8>> {
    let mut contents = Vec::new();
    file.take(MAX_PEM_BYTES + 1).read_to_end(&mut contents)?;
    anyhow::ensure!(
        contents.len() as u64 <= MAX_PEM_BYTES,
        "it is larger than {MAX_PEM_BYTES} bytes"
    );
    Ok(contents)
}

/// Reads a private key that only `service_uid` and root can access or change.
fn read_private(path: &Path, service_uid: u32) -> anyhow::Result<Vec<u8>> {
    use std::os::unix::fs::MetadataExt;
    let read = || {
        let (file, metadata) = open_regular(path)?;
        let (owner, mode) = (metadata.uid(), metadata.mode() & 0o777);
        anyhow::ensure!(
            owner == service_uid || owner == 0,
            "it belongs to user ID {owner}; it must belong to the server account or root"
        );
        anyhow::ensure!(
            mode & 0o077 == 0,
            "other accounts can access it (mode {mode:o}); run chmod 600 on it"
        );
        read_bounded(file)
    };
    read().with_context(|| format!("cannot read private key {}", path.display()))
}

fn service_uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

struct Generated {
    config: ServerConfig,
    fingerprint: String,
}

impl Generated {
    fn from_pem(pem: &[u8]) -> anyhow::Result<Self> {
        let chain = parse_chain(pem)?;
        let fingerprint = Sha256::digest(&chain[0])
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect::<Vec<_>>()
            .join(":");
        Ok(Self {
            config: server_config(chain, pem)?,
            fingerprint,
        })
    }

    /// Lets an administrator check the certificate behind a browser warning.
    fn log_fingerprint(&self) {
        tracing::info!(
            "Self-signed HTTPS certificate SHA-256 fingerprint: {}",
            self.fingerprint
        );
    }
}

/// Loads the self-signed certificate, creating it on first use and replacing
/// it when it is about to expire or does not cover the configured server IP.
fn generated_server_config(data_dir: &Path, server_ip: &str) -> anyhow::Result<Generated> {
    let path = data_dir.join(GENERATED_FILE);
    let server_ip = server_ip.trim().parse::<IpAddr>().ok();
    if server_ip.is_none() {
        tracing::warn!("no valid server IP is configured; the HTTPS certificate will not cover it");
    }

    let exists = path
        .try_exists()
        .with_context(|| format!("cannot inspect {}", path.display()))?;
    let reason = if exists {
        let pem = read_private(&path, service_uid())?;
        let renew_at = UnixTime::since_unix_epoch(
            Duration::from_secs(UnixTime::now().as_secs()) + RENEW_BEFORE,
        );
        let inspect = || {
            let chain = parse_chain(&pem)?;
            replacement_reason(&chain[0], server_ip, renew_at)
        };
        match inspect().with_context(|| damaged_message(&path))? {
            None => return Generated::from_pem(&pem).with_context(|| damaged_message(&path)),
            Some(reason) => reason,
        }
    } else {
        "none exists yet"
    };

    tracing::info!("Generating a self-signed HTTPS certificate: {reason}");
    let pem = generate(server_ip, chrono::Utc::now())?;
    store_private(&path, pem.as_bytes())?;
    Generated::from_pem(pem.as_bytes())
}

fn damaged_message(path: &Path) -> String {
    format!(
        "the generated HTTPS certificate {} is unusable; delete it and restart to create a new one",
        path.display()
    )
}

/// Why the self-signed certificate must be replaced by `now`, or `None` to keep it.
///
/// Verifying the certificate against itself covers its dates, names, and
/// integrity without a separate X.509 parser.
fn replacement_reason(
    certificate: &CertificateDer<'_>,
    server_ip: Option<IpAddr>,
    now: UnixTime,
) -> anyhow::Result<Option<&'static str>> {
    let mut roots = RootCertStore::empty();
    roots.add(certificate.clone().into_owned())?;
    let verifier =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider()).build()?;
    let name = match server_ip {
        Some(ip) => ServerName::from(ip),
        None => ServerName::try_from("localhost")?,
    };
    match verifier.verify_server_cert(certificate, &[], &name, &[], now) {
        Ok(_) => Ok(None),
        Err(rustls::Error::InvalidCertificate(
            CertificateError::Expired | CertificateError::ExpiredContext { .. },
        )) => Ok(Some("the previous one has expired or expires soon")),
        Err(rustls::Error::InvalidCertificate(
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. },
        )) => Ok(Some("the previous one does not cover the server IP")),
        // The server clock is behind. A new certificate would not help.
        Err(rustls::Error::InvalidCertificate(
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. },
        )) => {
            tracing::warn!("the HTTPS certificate is not valid yet; check the server clock");
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// Returns a PEM document with a new private key and its certificate.
fn generate(
    server_ip: Option<IpAddr>,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<String> {
    let mut names = vec!["localhost".to_string(), "127.0.0.1".into(), "::1".into()];
    let hostname = hostname::get()
        .ok()
        .and_then(|name| name.into_string().ok())
        .filter(|name| {
            matches!(
                ServerName::try_from(name.as_str()),
                Ok(ServerName::DnsName(_))
            )
        });
    for name in hostname
        .into_iter()
        .chain(server_ip.map(|ip| ip.to_string()))
    {
        if !names.contains(&name) {
            names.push(name);
        }
    }

    let mut params = rcgen::CertificateParams::new(names)?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "Diskless Manager");
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let date = |time: chrono::DateTime<chrono::Utc>| {
        rcgen::date_time_ymd(time.year(), time.month() as u8, time.day() as u8)
    };
    // Starting a day early tolerates browsers whose clock is slightly behind.
    let start = now - chrono::Duration::days(1);
    params.not_before = date(start);
    params.not_after = date(start + chrono::Duration::days(GENERATED_VALIDITY_DAYS));

    let key = rcgen::KeyPair::generate().context("cannot generate the HTTPS private key")?;
    let certificate = params
        .self_signed(&key)
        .context("cannot create the self-signed HTTPS certificate")?;
    Ok(format!("{}{}", key.serialize_pem(), certificate.pem()))
}

/// Atomically replaces `path` with a file only this account can access.
fn store_private(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    let store = || -> std::io::Result<()> {
        let directory = path.parent().unwrap_or(Path::new("."));
        // Temporary files are created with mode 0600, which the rename keeps.
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(contents)?;
        file.as_file().sync_all()?;
        file.persist(path)?;
        std::fs::File::open(directory)?.sync_all()
    };
    store().with_context(|| format!("cannot store {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::ConnectInfo, routing::get, Router};
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio_rustls::{client, rustls::ClientConfig, TlsConnector};

    const SERVER_IP: &str = "192.0.2.1";
    const UPGRADE: &[u8] =
        b"GET /ws HTTP/1.1\r\nHost: test\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
                  Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";

    fn variables(values: &[(&str, &str)]) -> anyhow::Result<Option<HttpsConfig>> {
        HttpsConfig::from_variables(|name| {
            values
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    fn stored_certificate(directory: &Path) -> CertificateDer<'static> {
        let pem = std::fs::read(directory.join(GENERATED_FILE)).unwrap();
        parse_chain(&pem).unwrap().remove(0)
    }

    struct TestServer {
        addr: SocketAddr,
        directory: tempfile::TempDir,
        shutdown: watch::Sender<bool>,
        task: tokio::task::JoinHandle<anyhow::Result<()>>,
    }

    async fn start(router: Router, adjust: impl FnOnce(&mut HttpsListener)) -> TestServer {
        let directory = tempfile::tempdir().unwrap();
        let config = HttpsConfig {
            addr: "127.0.0.1:0".parse().unwrap(),
            files: None,
        };
        let mut listener = bind(config, directory.path().into(), SERVER_IP.into())
            .await
            .unwrap();
        adjust(&mut listener);
        let addr = listener.tcp.local_addr().unwrap();
        let (shutdown, receiver) = watch::channel(false);
        TestServer {
            addr,
            directory,
            shutdown,
            task: tokio::spawn(serve(listener, router, receiver)),
        }
    }

    impl TestServer {
        async fn connect(&self) -> client::TlsStream<TcpStream> {
            let mut roots = RootCertStore::empty();
            roots
                .add(stored_certificate(self.directory.path()))
                .unwrap();
            let config = ClientConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
            let stream = TcpStream::connect(self.addr).await.unwrap();
            TlsConnector::from(Arc::new(config))
                .connect(ServerName::from(self.addr.ip()), stream)
                .await
                .expect("the generated certificate should be trusted and cover loopback")
        }

        async fn request(&self, method: &str, path: &str) -> (SocketAddr, String) {
            let mut stream = self.connect().await;
            let local = stream.get_ref().0.local_addr().unwrap();
            stream
                .write_all(
                    format!("{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                        .as_bytes(),
                )
                .await
                .unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            (local, response)
        }
    }

    async fn within<T>(future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(5), future)
            .await
            .expect("must not be blocked")
    }

    #[test]
    fn https_is_off_unless_an_address_is_configured() {
        assert_eq!(variables(&[]).unwrap(), None);
        assert_eq!(variables(&[(ADDRESS_VARIABLE, "")]).unwrap(), None);
        let config = variables(&[(ADDRESS_VARIABLE, "0.0.0.0:8443")])
            .unwrap()
            .unwrap();
        assert_eq!(config.addr, "0.0.0.0:8443".parse().unwrap());
        assert_eq!(config.files, None);
    }

    #[test]
    fn incomplete_or_invalid_settings_are_rejected() {
        let address = (ADDRESS_VARIABLE, "0.0.0.0:8443");
        for (values, expected) in [
            (vec![(ADDRESS_VARIABLE, "nonsense")], ADDRESS_VARIABLE),
            (vec![address, (CERTIFICATE_VARIABLE, "/c")], KEY_VARIABLE),
            (vec![address, (KEY_VARIABLE, "/k")], CERTIFICATE_VARIABLE),
            (
                vec![(CERTIFICATE_VARIABLE, "/c"), (KEY_VARIABLE, "/k")],
                ADDRESS_VARIABLE,
            ),
        ] {
            let error = variables(&values).unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
        }
    }

    #[tokio::test]
    async fn requests_over_tls_report_the_peer_address() {
        let router = Router::new().route(
            "/peer",
            get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move { peer.to_string() }),
        );
        let server = start(router, |_| {}).await;
        let (local, response) = within(server.request("GET", "/peer")).await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.ends_with(&local.to_string()), "{response}");
    }

    #[tokio::test]
    async fn websockets_work_over_tls() {
        use axum::extract::ws::{Message, WebSocketUpgrade};
        let router = Router::new().route(
            "/ws",
            get(|upgrade: WebSocketUpgrade| async {
                upgrade.on_upgrade(|mut socket| async move {
                    socket.send(Message::Text("hi".into())).await.unwrap();
                })
            }),
        );
        let server = start(router, |_| {}).await;
        let mut stream = server.connect().await;
        stream.write_all(UPGRADE).await.unwrap();
        let mut received = Vec::new();
        let frame = b"\x81\x02hi";
        while !received.windows(frame.len()).any(|bytes| bytes == frame) {
            assert_ne!(within(stream.read_buf(&mut received)).await.unwrap(), 0);
        }
        assert!(received.starts_with(b"HTTP/1.1 101"));
    }

    #[tokio::test]
    async fn a_silent_connection_does_not_block_others() {
        let server = start(Router::new().route("/", get(|| async { "ok" })), |_| {}).await;
        let _silent = TcpStream::connect(server.addr).await.unwrap();
        let (_, response) = within(server.request("GET", "/")).await;
        assert!(response.ends_with("ok"), "{response}");
    }

    #[tokio::test]
    async fn pending_handshakes_are_bounded_and_time_out() {
        let server = start(
            Router::new().route("/", get(|| async { "ok" })),
            |listener| {
                listener.limits.handshakes = 1;
                listener.limits.handshake_timeout = Duration::from_millis(300);
            },
        )
        .await;
        let started = std::time::Instant::now();
        let mut silent = TcpStream::connect(server.addr).await.unwrap();
        // The only slot is taken, so this request waits for the timeout.
        let (_, response) = within(server.request("GET", "/")).await;
        assert!(response.ends_with("ok"), "{response}");
        assert!(started.elapsed() >= Duration::from_millis(300));
        // The server closed the silent connection.
        assert_eq!(within(silent.read(&mut [0; 1])).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn incomplete_headers_are_closed_at_the_deadline() {
        let server = start(Router::new(), |listener| {
            listener.limits.header_timeout = Duration::from_millis(300);
        })
        .await;
        // Both a peer that says nothing and one that stops halfway.
        for sent in ["", "GET / HTTP/1.1\r\nHost: te"] {
            let mut stream = server.connect().await;
            stream.write_all(sent.as_bytes()).await.unwrap();
            let started = std::time::Instant::now();
            let mut rest = Vec::new();
            let _ = within(stream.read_to_end(&mut rest)).await;
            assert!(started.elapsed() >= Duration::from_millis(200), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn connections_are_bounded_until_an_upgraded_socket_closes() {
        use axum::extract::ws::WebSocketUpgrade;
        let router = Router::new().route("/", get(|| async { "ok" })).route(
            "/ws",
            get(|upgrade: WebSocketUpgrade| async {
                upgrade
                    .on_upgrade(|mut socket| async move { while socket.recv().await.is_some() {} })
            }),
        );
        let server = start(router, |listener| listener.limits.connections = 1).await;
        let mut socket = server.connect().await;
        socket.write_all(UPGRADE).await.unwrap();
        let mut answer = [0; 12];
        within(socket.read_exact(&mut answer)).await.unwrap();
        assert_eq!(&answer, b"HTTP/1.1 101");

        let mut waiting = std::pin::pin!(server.request("GET", "/"));
        assert!(
            tokio::time::timeout(Duration::from_millis(300), waiting.as_mut())
                .await
                .is_err(),
            "the WebSocket must keep holding the only slot"
        );
        drop(socket);
        let (_, response) = within(waiting).await;
        assert!(response.ends_with("ok"), "{response}");
    }

    #[tokio::test]
    async fn an_expiring_certificate_is_replaced_while_running() {
        let server = start(
            Router::new().route("/", get(|| async { "ok" })),
            |listener| {
                listener.limits.renewal_interval = Duration::from_millis(100);
            },
        )
        .await;
        let path = server.directory.path().join(GENERATED_FILE);
        let age = chrono::Duration::days(GENERATED_VALIDITY_DAYS - 20);
        let old = generate(Some(SERVER_IP.parse().unwrap()), chrono::Utc::now() - age).unwrap();
        store_private(&path, old.as_bytes()).unwrap();
        within(async {
            while std::fs::read_to_string(&path).unwrap() == old {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        // This client trusts only the certificate that is now on disk.
        let (_, response) = within(server.request("GET", "/")).await;
        assert!(response.ends_with("ok"), "{response}");
    }

    #[tokio::test]
    async fn a_certificate_file_replaced_by_someone_else_is_picked_up() {
        let server = start(
            Router::new().route("/", get(|| async { "ok" })),
            |listener| listener.limits.renewal_interval = Duration::from_millis(100),
        )
        .await;
        let path = server.directory.path().join(GENERATED_FILE);
        let replacement = generate(Some(SERVER_IP.parse().unwrap()), chrono::Utc::now()).unwrap();
        store_private(&path, replacement.as_bytes()).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        // This client trusts only the replacement.
        let (_, response) = within(server.request("GET", "/")).await;
        assert!(response.ends_with("ok"), "{response}");
        // It was still good, so the server must not have generated another.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), replacement);
    }

    #[test]
    fn special_and_oversized_files_are_refused_without_waiting() {
        let directory = tempfile::tempdir().unwrap();
        let fifo = directory.path().join("fifo");
        let status = std::process::Command::new("mkfifo")
            .args(["-m", "600"])
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success());
        let large = directory.path().join("large");
        store_private(&large, &vec![b'a'; MAX_PEM_BYTES as usize + 1]).unwrap();
        for (path, expected) in [
            (fifo.as_path(), "not a regular file"),
            (directory.path(), "not a regular file"),
            (large.as_path(), "larger than"),
        ] {
            let path = path.to_path_buf();
            let (sender, receiver) = std::sync::mpsc::channel();
            // On its own thread, so a regression fails instead of hanging.
            std::thread::spawn(move || {
                let certificate = load_server_config(&path, &path).unwrap_err();
                let key = read_private(&path, service_uid()).unwrap_err();
                sender.send([certificate, key]).unwrap();
            });
            for error in receiver.recv_timeout(Duration::from_secs(5)).unwrap() {
                assert!(format!("{error:#}").contains(expected), "{error:#}");
            }
        }
    }

    #[test]
    fn a_key_owned_by_another_account_is_refused() {
        use std::os::unix::fs::MetadataExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("key.pem");
        store_private(&path, b"key").unwrap();
        let owner = std::fs::metadata(&path).unwrap().uid();
        assert_eq!(read_private(&path, owner).unwrap(), b"key");
        // Files owned by root are accepted for every service account.
        let other = read_private(&path, owner + 1);
        if owner == 0 {
            other.unwrap();
        } else {
            let message = format!("{:#}", other.unwrap_err());
            assert!(message.contains("server account or root"), "{message}");
        }
    }

    #[tokio::test]
    async fn plain_http_on_the_https_port_leaves_the_listener_working() {
        let server = start(Router::new().route("/", get(|| async { "ok" })), |_| {}).await;
        let mut plain = TcpStream::connect(server.addr).await.unwrap();
        plain.write_all(b"GET / HTTP/1.1\r\n\r\n").await.unwrap();
        let mut answer = Vec::new();
        // The alert may be followed by a reset; only the next request matters.
        let _ = within(plain.read_to_end(&mut answer)).await;
        let (_, response) = within(server.request("GET", "/")).await;
        assert!(response.ends_with("ok"), "{response}");
    }

    #[tokio::test]
    async fn shutdown_finishes_the_active_request() {
        let (started_tx, mut started_rx) = tokio::sync::mpsc::channel(1);
        let router = Router::new().route(
            "/slow",
            get(move || async move {
                started_tx.send(()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
                "finished"
            }),
        );
        let server = start(router, |_| {}).await;
        let _silent = TcpStream::connect(server.addr).await.unwrap();
        let (response, ()) = within(async {
            tokio::join!(server.request("GET", "/slow"), async {
                started_rx.recv().await.unwrap();
                server.shutdown.send(true).unwrap();
            })
        })
        .await;
        assert!(response.1.ends_with("finished"), "{}", response.1);
        within(server.task).await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn both_listeners_share_the_login_rate_limit() {
        use tower::ServiceExt;
        let state =
            crate::state::AppState::for_tests(crate::test_support::migrated_memory_pool().await);
        let router = crate::api::routes::create_app(state);
        let server = start(router.clone(), |_| {}).await;
        for attempt in 1..=11 {
            let (_, response) = within(server.request("POST", "/api/auth/login")).await;
            assert_eq!(
                response.starts_with("HTTP/1.1 429"),
                attempt == 11,
                "attempt {attempt}: {response}"
            );
        }
        let request = axum::http::Request::post("/api/auth/login")
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5000))))
            .body(axum::body::Body::empty())
            .unwrap();
        assert_eq!(router.oneshot(request).await.unwrap().status(), 429);
    }

    #[test]
    fn generated_key_is_private_and_reused() {
        let directory = tempfile::tempdir().unwrap();
        generated_server_config(directory.path(), SERVER_IP).unwrap();
        let path = directory.path().join(GENERATED_FILE);
        let first = std::fs::read(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);

        generated_server_config(directory.path(), SERVER_IP).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), first);
    }

    #[test]
    fn certificate_is_regenerated_when_the_server_ip_changes() {
        let directory = tempfile::tempdir().unwrap();
        generated_server_config(directory.path(), SERVER_IP).unwrap();
        let first = stored_certificate(directory.path());
        generated_server_config(directory.path(), "192.0.2.2").unwrap();
        let second = stored_certificate(directory.path());
        assert_ne!(first, second);
        let ip = Some("192.0.2.2".parse().unwrap());
        assert_eq!(
            replacement_reason(&second, ip, UnixTime::now()).unwrap(),
            None
        );
        let mode = std::fs::metadata(directory.path().join(GENERATED_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn certificate_is_regenerated_only_close_to_expiry() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(GENERATED_FILE);
        let ip = Some(SERVER_IP.parse().unwrap());
        for (age, replaced) in [
            (GENERATED_VALIDITY_DAYS - 40, false),
            (GENERATED_VALIDITY_DAYS - 20, true),
            (GENERATED_VALIDITY_DAYS + 10, true),
        ] {
            let old = generate(ip, chrono::Utc::now() - chrono::Duration::days(age)).unwrap();
            store_private(&path, old.as_bytes()).unwrap();
            generated_server_config(directory.path(), SERVER_IP).unwrap();
            let stored = std::fs::read_to_string(&path).unwrap();
            assert_eq!(stored != old, replaced, "{age} days old");
        }
    }

    #[test]
    fn a_damaged_generated_file_is_reported_and_kept() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(GENERATED_FILE);
        store_private(&path, b"damaged").unwrap();
        let error = generated_server_config(directory.path(), SERVER_IP)
            .err()
            .unwrap();
        assert!(format!("{error:#}").contains("delete it and restart"));
        assert_eq!(std::fs::read(&path).unwrap(), b"damaged");
    }

    #[test]
    fn supplied_files_are_validated() {
        let directory = tempfile::tempdir().unwrap();
        let write = |name: &str, contents: &str| {
            let path = directory.path().join(name);
            store_private(&path, contents.as_bytes()).unwrap();
            path
        };
        let now = chrono::Utc::now();
        let pair = generate(None, now).unwrap();
        let split = pair.find("-----BEGIN CERTIFICATE").unwrap();
        let (key_pem, certificate_pem) = pair.split_at(split);
        let certificate = write("cert.pem", certificate_pem);
        let key = write("key.pem", key_pem);
        load_server_config(&certificate, &key).unwrap();

        let secret_line = key_pem.lines().nth(1).unwrap();
        let broken_key = write(
            "broken.pem",
            &format!("-----BEGIN PRIVATE KEY-----\n{secret_line}!\n-----END PRIVATE KEY-----\n"),
        );
        let other = write("other.pem", &generate(None, now).unwrap());
        let text = write("text.pem", "not a certificate");
        let missing = directory.path().join("missing.pem");
        for (certificate, key, expected) in [
            (&text, &key, "no PEM certificate"),
            (&missing, &key, "cannot read certificate"),
            (&certificate, &text, "no valid, unencrypted PEM private key"),
            (
                &certificate,
                &broken_key,
                "no valid, unencrypted PEM private key",
            ),
            (&certificate, &missing, "cannot read private key"),
            (&certificate, &other, "cannot use certificate"),
        ] {
            let message = format!("{:#}", load_server_config(certificate, key).unwrap_err());
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains(secret_line), "{message}");
        }

        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o640)).unwrap();
        let message = format!("{:#}", load_server_config(&certificate, &key).unwrap_err());
        assert!(message.contains("chmod 600"), "{message}");
    }

    #[tokio::test]
    async fn an_occupied_https_port_is_an_error() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let directory = tempfile::tempdir().unwrap();
        let config = HttpsConfig {
            addr: occupied.local_addr().unwrap(),
            files: None,
        };
        assert!(bind(config, directory.path().into(), SERVER_IP.into())
            .await
            .is_err());
    }
}
