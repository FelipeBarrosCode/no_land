//! Optional entry point for a supervisor to run a single Docker relay session.

use std::{
    fs::File,
    io::{Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::{anyhow, ensure, Context, Result};
use clap::{Parser, Subcommand};
use noland_network_agent::docker_relay::{
    client_config, desktop_client_config, run_container_endpoint, run_desktop_with_diagnostics,
    server_config, RelayDiagnostics, TlsIdentity, SERVER_NAME,
};
use noland_network_contracts::docker_stream::{
    DockerRelayFailure, DockerRelayRoute, DOCKER_RELAY_DIAGNOSTICS_FILE,
    DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES,
};
use quinn::Endpoint;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio::time::{sleep, timeout};
use webrtc_util::Conn;

mod docker_turn;

const MAX_DER_BYTES: u64 = 32 * 1024;

#[derive(Parser)]
#[command(about = "Run one opt-in No Land Docker stream relay session")]
struct Args {
    #[arg(long)]
    certificate: PathBuf,
    #[arg(long)]
    private_key: PathBuf,
    #[arg(long)]
    peer_issuer: PathBuf,
    #[arg(long)]
    peer_leaf: PathBuf,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..=28800))]
    lifetime_seconds: u32,
    /// Local desktop snapshot, only inside the private identity directory.
    #[arg(long)]
    diagnostics_directory: Option<PathBuf>,
    #[command(subcommand)]
    side: Side,
}

#[derive(Subcommand)]
enum Side {
    Container {
        #[arg(long)]
        listen: SocketAddr,
    },
    Desktop {
        #[arg(long)]
        remote: SocketAddr,
        #[arg(long)]
        moonlight_loopback: Ipv4Addr,
        /// Read a disposable TURN credential and session lease from stdin.
        #[arg(long)]
        turn_stdin: bool,
    },
}

fn read_der(path: &Path, private: bool) -> Result<Vec<u8>> {
    ensure!(
        std::fs::symlink_metadata(path)?.is_file(),
        "Relay identity must be a regular file, not a symlink"
    );
    let file = File::open(path).context("Unable to open relay identity file")?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "Relay identity must be a regular file");
    #[cfg(unix)]
    if private {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            metadata.permissions().mode() & 0o077 == 0,
            "Relay private key must not be accessible to group or others"
        );
    }
    #[cfg(not(unix))]
    let _ = private; // The provisioning caller must use an ACL-private directory.
    let mut buffer = Vec::new();
    file.take(MAX_DER_BYTES + 1).read_to_end(&mut buffer)?;
    ensure!(
        !buffer.is_empty() && buffer.len() <= MAX_DER_BYTES as usize,
        "Relay identity file is empty or oversized"
    );
    Ok(buffer)
}

struct DiagnosticsFile(PathBuf);

impl DiagnosticsFile {
    fn new(directory: &Path, private_key: &Path) -> Result<Self> {
        ensure!(
            private_key.parent() == Some(directory),
            "Diagnostics must share the private identity directory"
        );
        let metadata = std::fs::symlink_metadata(directory)?;
        ensure!(
            metadata.is_dir(),
            "Diagnostics directory must not be a symlink"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            ensure!(
                metadata.permissions().mode() & 0o077 == 0,
                "Diagnostics directory must be private"
            );
        }
        #[cfg(not(unix))]
        anyhow::bail!("Private relay diagnostics storage is not implemented on this platform");
        Ok(Self(directory.to_owned()))
    }

    fn publish(&self, diagnostics: &RelayDiagnostics) -> Result<()> {
        let bytes = serde_json::to_vec(&diagnostics.snapshot())?;
        ensure!(
            bytes.len() <= DOCKER_RELAY_DIAGNOSTICS_MAX_BYTES,
            "Relay diagnostics exceeded the local size bound"
        );
        let temporary = self.0.join("diagnostics-v1.tmp");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temporary)
            .context("Unable to create private relay diagnostics")?;
        let result = (|| {
            file.write_all(&bytes)?;
            drop(file);
            std::fs::rename(&temporary, self.0.join(DOCKER_RELAY_DIAGNOSTICS_FILE))
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        result.context("Unable to publish private relay diagnostics")
    }

    async fn report(&self, diagnostics: &RelayDiagnostics) -> Result<()> {
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tick.tick().await;
            self.publish(diagnostics)?;
        }
    }
}

async fn relay(args: Args, diagnostics: Arc<RelayDiagnostics>) -> Result<()> {
    let key = PrivateKeyDer::try_from(read_der(&args.private_key, true)?)
        .map_err(|_| anyhow!("Invalid relay DER private key"))?;
    let identity = TlsIdentity {
        chain: vec![CertificateDer::from(read_der(&args.certificate, false)?)],
        key,
    };
    let issuer = CertificateDer::from(read_der(&args.peer_issuer, false)?);
    let leaf = CertificateDer::from(read_der(&args.peer_leaf, false)?);
    match args.side {
        Side::Container { listen } => {
            ensure!(listen.port() != 0, "A fixed container UDP port is required");
            let endpoint = Endpoint::server(server_config(identity, issuer)?, listen)?;
            run_container_endpoint(&endpoint, &leaf).await
        }
        Side::Desktop {
            remote,
            moonlight_loopback,
            turn_stdin,
        } => {
            ensure!(
                moonlight_loopback.is_loopback(),
                "Moonlight relay must bind loopback"
            );
            if turn_stdin {
                diagnostics.set_route(DockerRelayRoute::CloudflareTurn);
                return relay_through_turn(
                    remote,
                    moonlight_loopback,
                    identity,
                    issuer,
                    leaf,
                    diagnostics,
                    Duration::from_secs(args.lifetime_seconds.into()),
                )
                .await;
            }
            ensure!(
                remote.port() != 0 && !remote.ip().is_unspecified(),
                "An explicit remote UDP endpoint is required"
            );
            let local_ip = if remote.is_ipv4() {
                IpAddr::V4(Ipv4Addr::UNSPECIFIED)
            } else {
                IpAddr::V6(Ipv6Addr::UNSPECIFIED)
            };
            let mut endpoint = Endpoint::client(SocketAddr::new(local_ip, 0))?;
            endpoint.set_default_client_config(client_config(identity, issuer)?);
            let connection = endpoint.connect(remote, SERVER_NAME)?;
            run_desktop_with_diagnostics(connection, &leaf, moonlight_loopback, diagnostics).await
        }
    }
}

async fn relay_through_turn(
    remote: SocketAddr,
    moonlight_loopback: Ipv4Addr,
    identity: TlsIdentity,
    issuer: CertificateDer<'static>,
    leaf: CertificateDer<'static>,
    diagnostics: Arc<RelayDiagnostics>,
    lifetime: Duration,
) -> Result<()> {
    let allocation = async {
        ensure!(
            remote.is_ipv4(),
            "Docker TURN requires an IPv4 rental endpoint"
        );
        let (credentials, closed) = docker_turn::handoff().await?;
        let remaining = credentials.remaining()?;
        let deadline = tokio::time::Instant::now()
            + remaining.min(lifetime.saturating_sub(Duration::from_secs(3)));
        Ok::<_, anyhow::Error>((credentials.client().await?, closed, deadline))
    }
    .await;
    let (client, mut closed, deadline) = allocation.inspect_err(|_| {
        diagnostics.finish(Some(DockerRelayFailure::TurnAllocationFailed));
    })?;
    let lease = async {
        client.listen().await?;
        let relay = client.allocate().await?;
        Ok::<_, anyhow::Error>(relay)
    };
    let lease = tokio::select! {
        result = timeout(Duration::from_secs(12), lease) => result.ok().and_then(Result::ok),
        _ = &mut closed => None,
    };
    let Some(relay) = lease else {
        let _ = timeout(Duration::from_secs(1), client.close()).await;
        diagnostics.finish(Some(DockerRelayFailure::TurnAllocationFailed));
        anyhow::bail!("Cloudflare TURN allocation failed or its lease closed");
    };
    let result = async {
        let (mut endpoint, proxy) = docker_turn::quic_endpoint().await?;
        endpoint.set_default_client_config(desktop_client_config(identity, issuer, true)?);
        let connection = endpoint.connect(proxy.local_addr()?, SERVER_NAME)?;
        tokio::select! {
            result = run_desktop_with_diagnostics(connection, &leaf, moonlight_loopback, diagnostics.clone()) => {
                if result.is_err() && diagnostics.snapshot().state == noland_network_contracts::docker_stream::DockerRelayState::Starting {
                    diagnostics.finish(Some(DockerRelayFailure::QuicSetupFailed));
                }
                result
            },
            result = docker_turn::forward(&relay, &proxy, remote) => {
                diagnostics.finish(Some(DockerRelayFailure::TurnTransportFailed));
                result
            },
            _ = sleep(deadline.saturating_duration_since(tokio::time::Instant::now())) => {
                diagnostics.finish(Some(DockerRelayFailure::LifetimeExpired));
                anyhow::bail!("TURN session or credentials expired");
            },
            _ = &mut closed => Ok(()),
        }
    }.await;
    let _ = timeout(Duration::from_secs(1), relay.close()).await;
    let _ = timeout(Duration::from_secs(1), client.close()).await;
    result
}

#[tokio::main]
async fn main() -> Result<()> {
    // Smoke-test socket creation without credentials, forwarding, or a public bind.
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsStr::new("--check-runtime")])
    {
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let _quic = Endpoint::client(loopback).context("Unable to bind the QUIC UDP socket")?;
        let _tcp = tokio::net::TcpListener::bind(loopback)
            .await
            .context("Unable to bind the GameStream TCP socket")?;
        return Ok(());
    }
    let args = Args::parse();
    let lifetime = Duration::from_secs(args.lifetime_seconds.into());
    let diagnostics = Arc::new(RelayDiagnostics::default());
    let output = if let Some(directory) = &args.diagnostics_directory {
        ensure!(
            matches!(&args.side, Side::Desktop { .. }),
            "Local diagnostics are supported only for the desktop relay"
        );
        let output = DiagnosticsFile::new(directory, &args.private_key)?;
        output.publish(&diagnostics)?;
        Some(output)
    } else {
        None
    };
    let reporting = async {
        match &output {
            Some(output) => {
                // After startup, diagnostic storage failure must not kill an
                // authenticated stream. Stop publishing rather than retrying in
                // a tight loop; the supervisor marks the last sample stale.
                // Never emit arbitrary filesystem errors or paths to telemetry.
                let _ = output.report(&diagnostics).await;
                std::future::pending::<Result<()>>().await
            }
            None => std::future::pending::<Result<()>>().await,
        }
    };
    let result = tokio::select! {
        result = tokio::time::timeout(lifetime, relay(args, diagnostics.clone())) => {
            if result.is_err() { diagnostics.finish(Some(DockerRelayFailure::LifetimeExpired)); }
            result.context("Relay session lifetime expired").and_then(|result| result)
        },
        signal = tokio::signal::ctrl_c() => signal.context("Unable to listen for relay termination"),
        result = reporting => result,
    };
    diagnostics.finish(
        result
            .as_ref()
            .err()
            .map(|_| DockerRelayFailure::SessionFailed),
    );
    // Preserve the transport result even if the final best-effort sample fails.
    if let Some(output) = output {
        let _ = output.publish(&diagnostics);
    }
    result
}
