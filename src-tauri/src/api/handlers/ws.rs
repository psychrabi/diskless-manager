use crate::persistence::repositories::client;
use axum::{
    extract::{
        ws::{WebSocket, WebSocketUpgrade},
        State,
    },
    response::IntoResponse,
    Extension,
};
use futures::{sink::SinkExt, stream::StreamExt};
use once_cell::sync::Lazy;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::time::interval;

use crate::{
    metrics::{ClientMetric, MetricsUpdate},
    state::AppState,
    types::Claims,
};

/// How often a live dashboard socket revalidates its token against the database.
#[cfg(not(test))]
const SESSION_VALIDATION_INTERVAL: Duration = Duration::from_secs(30);
/// Keep the revocation regression tests fast without weakening production.
#[cfg(test)]
const SESSION_VALIDATION_INTERVAL: Duration = Duration::from_millis(100);
/// Shared sampling window for REST and WebSocket metrics readers.
const METRICS_CACHE_TTL: Duration = Duration::from_secs(1);

// Track when clients established their current iSCSI session.
static CLIENT_SESSION_START_TIMES: Lazy<Arc<Mutex<HashMap<String, i64>>>> =
    Lazy::new(|| Arc::new(Mutex::new(HashMap::new())));

fn session_uptime(
    session_starts: &mut HashMap<String, i64>,
    client_ip: &str,
    connected: bool,
    now: i64,
) -> i64 {
    if connected {
        let started = session_starts.entry(client_ip.to_string()).or_insert(now);
        now.saturating_sub(*started)
    } else {
        session_starts.remove(client_ip);
        0
    }
}

pub async fn ws_metrics_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
    Extension(claims): Extension<Claims>,
) -> impl IntoResponse {
    log::info!("WebSocket upgrade request received");
    ws.protocols(["diskless-auth"]).on_upgrade(|socket| {
        log::info!("WebSocket connection established");
        handle_metrics_socket(socket, state, claims)
    })
}

async fn handle_metrics_socket(socket: WebSocket, state: AppState, claims: Claims) {
    handle_metrics_socket_with_validation(socket, state, claims, SESSION_VALIDATION_INTERVAL).await;
}

async fn handle_metrics_socket_with_validation(
    socket: WebSocket,
    state: AppState,
    claims: Claims,
    validation_interval: Duration,
) {
    let (mut sender, mut receiver) = socket.split();
    let state_clone = state.clone();
    let mut interval = interval(Duration::from_secs(1));
    let mut last_validated: Option<Instant> = None;

    loop {
        tokio::select! {
            _ = interval.tick() => {
                let update = async {
                    if last_validated.map_or(true, |at| at.elapsed() >= validation_interval) {
                        if crate::auth::validate_session(&state.db_pool, &claims).await.is_err() {
                            let _ = sender.send(axum::extract::ws::Message::Close(None)).await;
                            return false;
                        }
                        last_validated = Some(Instant::now());
                    }
                    match fetch_metrics(&state_clone).await {
                        Ok(metrics) => {
                            match serde_json::to_string(&metrics) {
                                Ok(msg) => {
                                    if let Err(e) = sender.send(axum::extract::ws::Message::Text(msg.into())).await {
                                        log::debug!("WebSocket client disconnected: {}", e);
                                        return false;
                                    }
                                }
                                Err(e) => {
                                    log::error!("Failed to serialize metrics: {}", e);
                                }
                            }
                        }
                        Err(e) => {
                            log::error!("Failed to fetch metrics: {}", e);
                        }
                    }
                    true
                };
                if !tokio::time::timeout(Duration::from_secs(3), update).await.unwrap_or(false) {
                    break;
                }
            }
            msg = receiver.next() => {
                match msg {
                    Some(Ok(axum::extract::ws::Message::Close(_))) => {
                        log::debug!("WebSocket close message received from client");
                        break;
                    }
                    Some(Ok(axum::extract::ws::Message::Ping(_))) => {
                        log::debug!("WebSocket ping received");
                    }
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        log::debug!("WebSocket receive error: {}", e);
                        break;
                    }
                    None => {
                        log::debug!("WebSocket receiver closed");
                        break;
                    }
                }
            }
        }
    }
}

fn iscsi_peers(output: &str) -> HashSet<String> {
    output
        .lines()
        .filter_map(|line| {
            let endpoint = line.split_whitespace().nth(3)?;
            let (ip, port) = endpoint.rsplit_once(':')?;
            port.parse::<u16>().ok()?;
            let ip = ip.trim_matches(['[', ']']);
            // A dual-stack portal reports IPv4 initiators as `::ffff:a.b.c.d`;
            // clients are recorded by their plain IPv4 address.
            ip.parse::<std::net::IpAddr>()
                .ok()
                .map(|ip| ip.to_canonical().to_string())
        })
        .collect()
}

pub(crate) async fn fetch_metrics(state: &AppState) -> Result<MetricsUpdate, String> {
    state
        .metrics_collector
        .cached_update(METRICS_CACHE_TTL, || fetch_metrics_uncached(state))
        .await
}

async fn fetch_metrics_uncached(state: &AppState) -> Result<MetricsUpdate, String> {
    let settings = state.settings.read().await.clone();
    let iscsi_port = settings.iscsi.portal_port;
    let registered_clients = client::enabled_client_metrics_rows(&state.db_pool)
        .await
        .map_err(|error| format!("failed to load clients for metrics: {error}"))?;
    let mut target_by_ip = HashMap::new();
    let mut lio_sources = Vec::new();
    let mut client_ips = Vec::with_capacity(registered_clients.len());
    for (name, ip, target_iqn) in registered_clients {
        let normalized_name = name.trim().to_lowercase();
        let target_iqn = target_iqn.unwrap_or_else(|| {
            format!(
                "{}:client.{}",
                settings.iscsi.target_prefix, normalized_name
            )
        });
        client_ips.push(ip.clone());
        lio_sources.push((ip.clone(), target_iqn.clone()));
        target_by_ip.insert(ip, target_iqn);
    }
    let booted = crate::application::diskless_client::booted_addresses(&state.db_pool)
        .await
        .unwrap_or_else(|error| {
            tracing::warn!("could not read the booted clients: {error:#}");
            Default::default()
        });
    let collector = Arc::clone(&state.metrics_collector);
    let (snapshot, lio_rates, peers) = tokio::task::spawn_blocking(move || {
        let output = std::process::Command::new("ss")
            .args([
                "-Htn",
                "state",
                "established",
                &format!("( sport = :{iscsi_port} )"),
            ])
            .output()
            .map_err(|error| format!("failed to inspect iSCSI connections: {error}"))?;
        if !output.status.success() {
            return Err("failed to inspect iSCSI connections".to_string());
        }
        let peers = iscsi_peers(&String::from_utf8_lossy(&output.stdout));
        let snapshot = collector.collect(&client_ips, iscsi_port);
        let lio_rates = collector.collect_lio(&lio_sources);
        Ok((snapshot, lio_rates, peers))
    })
    .await
    .map_err(|error| format!("metrics collection task failed: {error}"))??;

    let mut clients = Vec::new();
    let mut session_starts = CLIENT_SESSION_START_TIMES.lock().await;
    let now = chrono::Utc::now().timestamp();

    for mut sample in snapshot.clients {
        let ip = sample.ip;
        sample.iscsi = lio_rates.get(&ip).cloned();
        if let Some(lio) = sample.iscsi.clone() {
            sample.network.get_or_insert(lio);
        }
        let connected = peers.contains(&ip)
            && target_by_ip
                .get(&ip)
                .map(|target_iqn| {
                    crate::infrastructure::iscsi::target_has_active_sessions(target_iqn)
                        .unwrap_or_else(|error| {
                            tracing::warn!(%target_iqn, %error, "failed to inspect iSCSI session");
                            false
                        })
                })
                .unwrap_or(false);
        // "Booted" means the system itself answers, not only that its disk is connected.
        let status = match (connected, booted.contains(&ip)) {
            (true, true) => "Booted",
            (true, false) => "Online",
            (false, _) => "Offline",
        }
        .to_string();
        let uptime_seconds = session_uptime(&mut session_starts, &ip, connected, now);

        clients.push(ClientMetric {
            read_speed_mbps: sample.iscsi.as_ref().map(|metric| metric.read_speed_mbps),
            write_speed_mbps: sample.iscsi.as_ref().map(|metric| metric.write_speed_mbps),
            network: sample.network,
            iscsi: sample.iscsi,
            warming_up: sample.warming_up,
            ip: ip.clone(),
            status,
            uptime_seconds,
        });
    }

    Ok(MetricsUpdate {
        clients,
        storage: snapshot.storage,
        warnings: snapshot.warnings,
        timestamp: snapshot.timestamp,
    })
}

#[cfg(test)]
mod tests {
    use super::session_uptime;
    use std::collections::HashMap;

    #[test]
    fn iscsi_peers_do_not_mark_another_client_online() {
        let peers = super::iscsi_peers(
            "0 0 192.168.1.250:3260 192.168.123.10:28157\n0 0 [::1]:3260 [::1]:4567\nmalformed\n",
        );
        assert!(peers.contains("192.168.123.10"));
        assert!(peers.contains("::1"));
        assert!(!peers.contains("192.168.1.101"));
        assert_eq!(peers.len(), 2);
    }

    #[test]
    fn a_dual_stack_portal_reports_ipv4_clients_by_their_ipv4_address() {
        let peers = super::iscsi_peers(
            "0      0      [::ffff:192.168.1.250]:3260 [::ffff:192.168.1.121]:48792\n",
        );
        assert!(peers.contains("192.168.1.121"), "{peers:?}");
        assert_eq!(peers.len(), 1);
    }

    #[tokio::test]
    async fn metrics_stream_survives_unrelated_legacy_client_field_types() {
        let (state, _, _, _) = crate::api::security_tests::setup().await;
        sqlx::query("INSERT INTO clients (id, name, mac, ip, master, created_at, updated_at, chap_secret) VALUES ('client', 'PC001', '00:11:22:33:44:55', '192.168.1.101', 'diskless/windows', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z', ?)")
            .bind(vec![65_u8, 66])
            .execute(&state.db_pool)
            .await
            .expect("legacy client fixture should be inserted");
        let metrics = super::fetch_metrics(&state)
            .await
            .expect("metrics should not decode unrelated client fields");

        assert_eq!(metrics.clients.len(), 1);
        assert_eq!(metrics.clients[0].ip, "192.168.1.101");
    }

    #[tokio::test]
    async fn stalled_metrics_reader_cannot_keep_a_revoked_socket_alive() {
        use axum::{extract::WebSocketUpgrade, routing::get, Router};
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let (state, _, _, token) = crate::api::security_tests::setup().await;
        let claims = crate::auth::validate_token(&state.db_pool, &token)
            .await
            .unwrap();
        *state.client_ips.write().await = vec!["127.0.0.1".to_string(); 50_000];
        let pool = state.db_pool.clone();
        let (closed_tx, closed_rx) = tokio::sync::oneshot::channel();
        let closed_tx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(closed_tx)));
        let app = Router::new().route(
            "/",
            get(move |ws: WebSocketUpgrade| {
                let state = state.clone();
                let claims = claims.clone();
                let closed_tx = closed_tx.clone();
                async move {
                    ws.on_upgrade(move |socket| async move {
                        super::handle_metrics_socket_with_validation(
                            socket,
                            state,
                            claims,
                            std::time::Duration::ZERO,
                        )
                        .await;
                        if let Some(sender) = closed_tx.lock().await.take() {
                            let _ = sender.send(());
                        }
                    })
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let result = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            let mut socket = tokio::net::TcpStream::connect(address).await.unwrap();
            socket.write_all(format!("GET / HTTP/1.1\r\nHost: {address}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").as_bytes()).await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert!(line.starts_with("HTTP/1.1 101"));
            loop {
                line.clear();
                reader.read_line(&mut line).await.unwrap();
                if line == "\r\n" { break; }
            }
            assert_eq!(reader.read_u8().await.unwrap() & 0x0f, 1);
            sqlx::query("DELETE FROM users WHERE id = 'operator'").execute(&pool).await.unwrap();
            closed_rx.await.expect("socket handler should terminate under backpressure");
            drop(reader);
        }).await;
        server.abort();
        result.expect("backpressure must not prevent session termination");
    }

    #[test]
    fn uptime_tracks_the_current_iscsi_connection_only() {
        let mut starts = HashMap::new();

        assert_eq!(session_uptime(&mut starts, "192.168.1.101", true, 100), 0);
        assert_eq!(session_uptime(&mut starts, "192.168.1.101", true, 115), 15);
        assert_eq!(session_uptime(&mut starts, "192.168.1.101", false, 120), 0);
        assert_eq!(session_uptime(&mut starts, "192.168.1.101", true, 130), 0);
    }
}
