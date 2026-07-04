//! Minimal RDP RemoteApp ("/app") test client, built on top of the vendored IronRDP crates.
//!
//! This exists to exercise `ironrdp-rail` (MS-RDPERP) end-to-end against a real RDP server while
//! it is being developed, ahead of being wired into a full wsl3 client. Reachable via the hidden
//! `wsl3 rdp-test` subcommand; VM control (the `vm` module) is the primary focus for now.

use core::time::Duration;
use std::io::{Read, Write};
use std::net::TcpStream;

use anyhow::Context as _;
use clap::Args;
use ironrdp::connector::{self, ConnectionResult, Credentials};
use ironrdp::pdu::gcc::KeyboardType;
use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
use ironrdp::pdu::rdp::client_info::{CompressionType, PerformanceFlags, TimezoneInfo};
use ironrdp::rail::Rail;
use ironrdp::rail::backend::NoopRailBackend;
use ironrdp::session::image::DecodedImage;
use ironrdp::session::{ActiveStage, ActiveStageOutput};
use sspi::network_client::reqwest_network_client::ReqwestNetworkClient;
use tokio_rustls::rustls;
use tracing::{debug, info, trace};

/// Well-known Hyper-V socket service id for WSLg's RDP server (`HV_GUID_VSOCK_TEMPLATE` with port
/// 1), as seen on the `msrdc.exe /wslg /hvsocketserviceid:...` command line WSLg itself launches.
#[cfg(windows)]
const WSLG_RDP_HVSOCKET_PORT: u32 = 1;

#[derive(Args, Debug)]
pub struct RdpTestArgs {
    /// RDP server hostname; omit when using --wslg.
    #[arg(long)]
    host: Option<String>,
    #[arg(long, default_value_t = 3389)]
    port: u16,
    /// Connect to WSLg's RDP server over a Hyper-V socket instead of TCP (Windows only).
    #[arg(long)]
    wslg: bool,
    #[arg(short, long)]
    username: String,
    #[arg(short, long)]
    password: String,
    #[arg(short, long)]
    domain: Option<String>,
    /// Remote program to launch (RAIL).
    #[arg(long)]
    app: String,
    #[arg(long, default_value = "")]
    app_args: String,
    #[arg(long, default_value = "")]
    app_dir: String,
}

pub fn run(config: RdpTestArgs) -> anyhow::Result<()> {
    if !config.wslg && config.host.is_none() {
        anyhow::bail!("either --host or --wslg must be given");
    }

    let wslg = config.wslg;
    let host = config.host.clone();
    let port = config.port;
    let connector_config = build_config(
        config.username.clone(),
        config.password.clone(),
        config.domain.clone(),
        wslg,
    )?;

    let (server_name, stream): (String, Box<dyn Transport>) = if wslg {
        #[cfg(windows)]
        {
            let server_name = host.unwrap_or_else(|| "localhost".to_owned());
            let stream = connect_wslg_transport()
                .context("connect to WSLg RDP server over Hyper-V socket")?;
            (server_name, Box::new(stream))
        }
        #[cfg(not(windows))]
        {
            anyhow::bail!("--wslg is only supported on Windows");
        }
    } else {
        let server_name = host.context("--host is required")?;
        let server_addr = lookup_addr(&server_name, port).context("lookup addr")?;
        info!(%server_addr, "Looked up server address");
        let stream = TcpStream::connect(server_addr).context("TCP connect")?;
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .expect("set_read_timeout call failed");
        (server_name, Box::new(stream))
    };

    let (connection_result, mut framed) =
        connect(connector_config, stream, server_name).context("connect")?;
    info!(compression_type = ?connection_result.compression_type, "Connected");

    let mut image = DecodedImage::new(
        ironrdp::graphics::image_processing::PixelFormat::RgbA32,
        connection_result.desktop_size.width,
        connection_result.desktop_size.height,
    );

    let mut active_stage = ActiveStage::new(connection_result);

    let launch = active_stage
        .get_svc_processor_mut::<Rail>()
        .context("rail static channel was not negotiated by the server")?
        .launch(&config.app, &config.app_dir, &config.app_args)
        .context("build RemoteApp launch request")?;

    let frame = active_stage
        .process_svc_processor_messages(launch)
        .context("encode RemoteApp launch request")?;
    framed
        .write_all(&frame)
        .context("send RemoteApp launch request")?;

    'outer: loop {
        let (action, payload) = match framed.read_pdu() {
            Ok((action, payload)) => (action, payload),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break 'outer,
            Err(e) => return Err(anyhow::Error::new(e).context("read frame")),
        };

        trace!(?action, frame_length = payload.len(), "Frame received");

        let outputs = active_stage.process(&mut image, action, &payload)?;

        for out in outputs {
            match out {
                ActiveStageOutput::ResponseFrame(frame) => {
                    framed.write_all(&frame).context("write response")?
                }
                ActiveStageOutput::Terminate(reason) => {
                    info!(%reason, "Session terminated");
                    break 'outer;
                }
                _ => {}
            }
        }
    }

    Ok(())
}

/// Object-safe union of the transports `connect` can run over (TCP or a Hyper-V socket), so both
/// branches of the `--wslg` split in [`run`] produce the same concrete type.
trait Transport: Read + Write + Sync {}
impl<T: Read + Write + Sync> Transport for T {}

fn build_config(
    username: String,
    password: String,
    domain: Option<String>,
    wslg: bool,
) -> anyhow::Result<connector::Config> {
    Ok(connector::Config {
        credentials: Credentials::UsernamePassword { username, password },
        domain,
        // WSLg's RDP server (see `C:\Program Files\WSL\wslg.rdp`) only supports Standard (legacy,
        // non-TLS) RDP Security, confirmed empirically via `SSL_NOT_ALLOWED_BY_SERVER`.
        enable_tls: false,
        enable_credssp: !wslg,
        keyboard_type: KeyboardType::IbmEnhanced,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: connector::DesktopSize {
            width: 1280,
            height: 1024,
        },
        bitmap: None,
        client_build: 0,
        client_name: "wsl3".to_owned(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),

        #[cfg(windows)]
        platform: MajorPlatformType::WINDOWS,
        #[cfg(target_os = "macos")]
        platform: MajorPlatformType::MACINTOSH,
        #[cfg(target_os = "linux")]
        platform: MajorPlatformType::UNIX,

        enable_server_pointer: false,
        request_data: None,
        autologon: false,
        enable_audio_playback: false,
        compression_type: Some(CompressionType::K8),
        pointer_software_rendering: true,
        multitransport_flags: None,
        performance_flags: PerformanceFlags::default(),
        desktop_scale_factor: 0,
        hardware_id: None,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
    })
}

type UpgradedFramed<S> = ironrdp_blocking::Framed<rustls::StreamOwned<rustls::ClientConnection, S>>;

#[cfg(windows)]
fn connect_wslg_transport() -> anyhow::Result<crate::hvsocket::HvSocket> {
    let vm_id = crate::hcs::find_running_wsl_vm_id().context("find running WSL VM")?;
    info!("Found running WSL VM");
    crate::hvsocket::HvSocket::connect_vsock_port(vm_id, WSLG_RDP_HVSOCKET_PORT)
        .context("connect Hyper-V socket to WSLg RDP server")
}

fn connect<S: Read + Write + Sync>(
    config: connector::Config,
    stream: S,
    server_name: String,
) -> anyhow::Result<(ConnectionResult, UpgradedFramed<S>)> {
    // Hyper-V sockets have no meaningful local IP; this address is only used to populate the RDP
    // client info PDU's "client address" field, which servers do not rely on for correctness.
    let client_addr: core::net::SocketAddr = "0.0.0.0:0".parse().unwrap();

    let mut framed = ironrdp_blocking::Framed::new(stream);

    let mut connector = connector::ClientConnector::new(config, client_addr);
    connector.attach_static_channel(Rail::new(
        Box::new(NoopRailBackend),
        ironrdp::rail::pdu::ClientStatusFlags::empty(),
    ));

    let should_upgrade =
        ironrdp_blocking::connect_begin(&mut framed, &mut connector).context("begin connection")?;

    debug!("TLS upgrade");

    let initial_stream = framed.into_inner_no_leftover();

    let (upgraded_stream, server_public_key) =
        tls_upgrade(initial_stream, server_name.clone()).context("TLS upgrade")?;

    let upgraded = ironrdp_blocking::mark_as_upgraded(should_upgrade, &mut connector);

    let mut upgraded_framed = ironrdp_blocking::Framed::new(upgraded_stream);

    let mut network_client = ReqwestNetworkClient;
    let connection_result = ironrdp_blocking::connect_finalize(
        upgraded,
        connector,
        &mut upgraded_framed,
        &mut network_client,
        server_name.into(),
        server_public_key,
        None,
    )
    .context("finalize connection")?;

    Ok((connection_result, upgraded_framed))
}

fn lookup_addr(hostname: &str, port: u16) -> anyhow::Result<core::net::SocketAddr> {
    use std::net::ToSocketAddrs as _;
    let addr = (hostname, port)
        .to_socket_addrs()?
        .next()
        .context("socket address not found")?;
    Ok(addr)
}

fn tls_upgrade<S: Read + Write + Sync>(
    stream: S,
    server_name: String,
) -> anyhow::Result<(rustls::StreamOwned<rustls::ClientConnection, S>, Vec<u8>)> {
    let mut config = rustls::client::ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(std::sync::Arc::new(danger::NoCertificateVerification))
        .with_no_client_auth();

    config.key_log = std::sync::Arc::new(rustls::KeyLogFile::new());
    config.resumption = rustls::client::Resumption::disabled();

    let config = std::sync::Arc::new(config);

    let server_name = server_name.try_into()?;

    let client = rustls::ClientConnection::new(config, server_name)?;

    let mut tls_stream = rustls::StreamOwned::new(client, stream);

    tls_stream.flush()?;

    let cert = tls_stream
        .conn
        .peer_certificates()
        .and_then(|certificates| certificates.first())
        .context("peer certificate is missing")?;

    let server_public_key = extract_tls_server_public_key(cert)?;

    Ok((tls_stream, server_public_key))
}

fn extract_tls_server_public_key(cert: &[u8]) -> anyhow::Result<Vec<u8>> {
    use x509_cert::der::Decode as _;

    let cert = x509_cert::Certificate::from_der(cert)?;

    debug!(%cert.tbs_certificate.subject);

    let server_public_key = cert
        .tbs_certificate
        .subject_public_key_info
        .subject_public_key
        .as_bytes()
        .context("subject public key BIT STRING is not aligned")?
        .to_owned();

    Ok(server_public_key)
}

mod danger {
    use tokio_rustls::rustls::client::danger::{
        HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
    };
    use tokio_rustls::rustls::{DigitallySignedStruct, Error, SignatureScheme, pki_types};

    #[derive(Debug)]
    pub(super) struct NoCertificateVerification;

    impl ServerCertVerifier for NoCertificateVerification {
        fn verify_server_cert(
            &self,
            _: &pki_types::CertificateDer<'_>,
            _: &[pki_types::CertificateDer<'_>],
            _: &pki_types::ServerName<'_>,
            _: &[u8],
            _: pki_types::UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &pki_types::CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &pki_types::CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![
                SignatureScheme::RSA_PKCS1_SHA1,
                SignatureScheme::ECDSA_SHA1_Legacy,
                SignatureScheme::RSA_PKCS1_SHA256,
                SignatureScheme::ECDSA_NISTP256_SHA256,
                SignatureScheme::RSA_PKCS1_SHA384,
                SignatureScheme::ECDSA_NISTP384_SHA384,
                SignatureScheme::RSA_PKCS1_SHA512,
                SignatureScheme::ECDSA_NISTP521_SHA512,
                SignatureScheme::RSA_PSS_SHA256,
                SignatureScheme::RSA_PSS_SHA384,
                SignatureScheme::RSA_PSS_SHA512,
                SignatureScheme::ED25519,
                SignatureScheme::ED448,
            ]
        }
    }
}
