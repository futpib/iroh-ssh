use std::collections::HashMap;
use std::str::FromStr;
use std::sync::{Arc, LazyLock};

use tokio::net::TcpListener;
use tokio::sync::Mutex;

use iroh::{EndpointId, RelayUrl};

use crate::IrohSsh;

const PIGEONS_ALPN: &[u8] = b"/pigeons/0";

#[derive(Debug, Clone, Default)]
pub struct ConnectOptions {
    pub relay_urls: Vec<String>,
    pub extra_relay_urls: Vec<String>,
}

pub struct IrohConnectionInfo {
    pub is_direct: bool,
    pub is_relay: bool,
    pub relay_url: Option<String>,
    pub latency_ms: Option<f64>,
}

static CONNECTIONS: LazyLock<Mutex<HashMap<u16, ConnectionState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

struct ConnectionState {
    iroh_ssh: IrohSsh,
    shutdown: tokio::sync::watch::Sender<bool>,
    connection: Arc<std::sync::Mutex<ProxyState>>,
}

#[derive(Default)]
struct ProxyState {
    attempt: u64,
    connection: Option<iroh::endpoint::Connection>,
    error: Option<String>,
}

impl ProxyState {
    fn begin(&mut self) -> u64 {
        self.attempt += 1;
        self.connection = None;
        self.error = None;
        self.attempt
    }

    fn current(&self) -> anyhow::Result<Option<iroh::endpoint::Connection>> {
        if let Some(error) = &self.error {
            anyhow::bail!("{error}");
        }
        Ok(self.connection.clone())
    }
}

fn parse_relay_urls(urls: &[String]) -> anyhow::Result<Vec<RelayUrl>> {
    urls.iter()
        .map(|s| RelayUrl::from_str(s).map_err(|e| anyhow::anyhow!("invalid relay URL '{s}': {e}")))
        .collect()
}

/// Connect to a remote iroh-ssh endpoint or Pigeons roost.
/// Returns the local TCP port to connect an SSH client to.
/// The port also serves as the connection identifier for `disconnect`.
pub async fn connect(endpoint_id: String, options: ConnectOptions) -> anyhow::Result<u16> {
    let iroh_ssh = IrohSsh::builder()
        .accept_incoming(false)
        .relay_urls(parse_relay_urls(&options.relay_urls)?)
        .extra_relay_urls(parse_relay_urls(&options.extra_relay_urls)?)
        .build()
        .await?;

    let parsed_id = EndpointId::from_str(&endpoint_id)?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let local_port = listener.local_addr()?.port();

    let (shutdown_tx, mut shutdown_rx) = tokio::sync::watch::channel(false);

    let connection = Arc::new(std::sync::Mutex::new(ProxyState::default()));

    let inner = iroh_ssh.inner.as_ref().unwrap().clone();
    let connection_slot = connection.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                accept = listener.accept() => {
                    match accept {
                        Ok((tcp_stream, _)) => {
                            let inner = inner.clone();
                            let eid = parsed_id;
                            let conn_slot = connection_slot.clone();
                            let attempt = conn_slot.lock().unwrap().begin();
                            tokio::spawn(async move {
                                if let Err(e) = proxy_connection(
                                    tcp_stream, &inner.endpoint, eid, conn_slot, attempt
                                ).await {
                                    tracing::error!("proxy error: {e}");
                                }
                            });
                        }
                        Err(e) => {
                            tracing::error!("accept error: {e}");
                            break;
                        }
                    }
                }
                _ = shutdown_rx.changed() => {
                    break;
                }
            }
        }
    });

    CONNECTIONS.lock().await.insert(
        local_port,
        ConnectionState {
            iroh_ssh,
            shutdown: shutdown_tx,
            connection,
        },
    );

    Ok(local_port)
}

async fn shutdown_connection(state: ConnectionState) {
    let _ = state.shutdown.send(true);
    if let Some(inner) = state.iroh_ssh.inner {
        inner.router.shutdown().await.ok();
    }
}

/// Disconnect a connection by its port.
pub async fn disconnect(port: u16) -> anyhow::Result<()> {
    if let Some(state) = CONNECTIONS.lock().await.remove(&port) {
        shutdown_connection(state).await;
    }
    Ok(())
}

/// Disconnect all active connections.
pub async fn disconnect_all() -> anyhow::Result<()> {
    let connections: Vec<_> = CONNECTIONS.lock().await.drain().collect();
    for (_, state) in connections {
        shutdown_connection(state).await;
    }
    Ok(())
}

/// Get the ports of all active connections.
pub async fn connections() -> Vec<u16> {
    CONNECTIONS.lock().await.keys().copied().collect()
}

/// Query connection info for an active connection by its port.
/// Returns `None` while connecting, or the latest tunnel setup error on failure.
pub async fn connection_info(port: u16) -> anyhow::Result<Option<IrohConnectionInfo>> {
    let connections = CONNECTIONS.lock().await;
    let state = connections
        .get(&port)
        .ok_or_else(|| anyhow::anyhow!("no connection on port {port}"))?;

    let conn = state.connection.lock().unwrap().current()?;
    let Some(conn) = conn else {
        return Ok(None);
    };

    let paths = conn.paths();
    let Some(path) = paths.iter().find(|path| path.is_selected()) else {
        return Ok(None);
    };

    let is_direct = path.is_ip();
    let is_relay = path.is_relay();
    let relay_url = match path.remote_addr() {
        iroh::TransportAddr::Relay(url) => Some(url.to_string()),
        _ => None,
    };
    let latency_ms = Some(path.rtt().as_secs_f64() * 1000.0);

    Ok(Some(IrohConnectionInfo {
        is_direct,
        is_relay,
        relay_url,
        latency_ms,
    }))
}

async fn proxy_connection(
    mut tcp_stream: tokio::net::TcpStream,
    endpoint: &iroh::Endpoint,
    endpoint_id: EndpointId,
    connection_slot: Arc<std::sync::Mutex<ProxyState>>,
    attempt: u64,
) -> anyhow::Result<()> {
    // Both protocols carry raw SSH on the first bidirectional stream.
    let options =
        iroh::endpoint::ConnectOptions::new().with_additional_alpns(vec![PIGEONS_ALPN.to_vec()]);
    let setup = async {
        let conn = endpoint
            .connect_with_opts(endpoint_id, &IrohSsh::ALPN(), options)
            .await?
            .await?;
        let streams = conn.open_bi().await?;
        anyhow::Ok((conn, streams))
    }
    .await;
    // Publish the result before dropping the TCP socket so the SSH client can
    // distinguish a failed tunnel from an SSH server closing the connection.
    {
        let mut slot = connection_slot.lock().unwrap();
        if slot.attempt == attempt {
            match &setup {
                Ok((conn, _)) => slot.connection = Some(conn.clone()),
                Err(e) => slot.error = Some(format!("{e:#}")),
            }
        }
    }
    let (_conn, (mut iroh_send, mut iroh_recv)) = setup?;
    let (mut tcp_read, mut tcp_write) = tcp_stream.split();

    tokio::select! {
        r = tokio::io::copy(&mut tcp_read, &mut iroh_send) => { r?; }
        r = tokio::io::copy(&mut iroh_recv, &mut tcp_write) => { r?; }
    };

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iroh::{Endpoint, address_lookup::memory::MemoryLookup, endpoint::presets};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn round_trip(alpn: &[u8]) -> anyhow::Result<()> {
        let server = Endpoint::builder(presets::Minimal)
            .alpns(vec![alpn.to_vec()])
            .bind()
            .await?;
        let client = Endpoint::builder(presets::Minimal)
            .address_lookup(MemoryLookup::from_endpoint_info([server.addr()]))
            .bind()
            .await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut ssh = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let (tcp, _) = listener.accept().await?;
        let slot = Arc::new(std::sync::Mutex::new(ProxyState::default()));
        let proxy = proxy_connection(tcp, &client, server.id(), slot, 0);
        let exchange = async move {
            const REQUEST: &[u8] = b"SSH-2.0-client\r\n";
            const REPLY: &[u8] = b"SSH-2.0-server\r\n";
            ssh.write_all(REQUEST).await?;
            let conn = server.accept().await.unwrap().await?;
            assert_eq!(conn.alpn(), alpn);
            let (mut send, mut recv) = conn.accept_bi().await?;
            let mut request = [0; REQUEST.len()];
            recv.read_exact(&mut request).await?;
            assert_eq!(request, REQUEST);
            send.write_all(REPLY).await?;
            let mut reply = [0; REPLY.len()];
            ssh.read_exact(&mut reply).await?;
            assert_eq!(reply, REPLY);
            Ok(())
        };
        tokio::try_join!(proxy, exchange)?;
        Ok(())
    }

    #[tokio::test]
    async fn failed_setup_is_reported_until_the_next_attempt() -> anyhow::Result<()> {
        let endpoint = Endpoint::builder(presets::Minimal).bind().await?;
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let mut client = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
        let (tcp, _) = listener.accept().await?;
        let slot = Arc::new(std::sync::Mutex::new(ProxyState::default()));
        let attempt = slot.lock().unwrap().begin();
        let err = proxy_connection(tcp, &endpoint, endpoint.id(), slot.clone(), attempt)
            .await
            .unwrap_err();
        assert_eq!(client.read(&mut [0]).await?, 0);
        let mut state = slot.lock().unwrap();
        assert_eq!(state.current().unwrap_err().to_string(), format!("{err:#}"));
        state.begin();
        assert!(state.current()?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn proxy_supports_iroh_ssh_and_pigeons() -> anyhow::Result<()> {
        for alpn in [b"/iroh/ssh".as_slice(), b"/pigeons/0"] {
            tokio::time::timeout(Duration::from_secs(5), round_trip(alpn)).await??;
        }
        Ok(())
    }
}
