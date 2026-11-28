pub mod auth;
pub mod pics;

use crate::paths;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use steam_vent::connection::UnAuthenticatedConnection;
use steam_vent::{Connection, ServerList};

const LIST_MAX_AGE: u64 = 24 * 3600;
const PROBED: usize = 24;

/// One Steam cell per CM region (Frankfurt, Paris/Amsterdam, London, Stockholm, Warsaw, Madrid,
/// Chicago, Virginia, Seattle, Dallas/LA, Tokyo, Hong Kong, Singapore, Sydney, São Paulo, Mumbai,
/// Johannesburg), because `cellid=0` returns an arbitrary region.
const REGION_CELLS: [u32; 17] = [7, 14, 4, 66, 38, 40, 1, 2, 6, 11, 32, 9, 35, 22, 25, 36, 26];

#[derive(Serialize, Deserialize)]
struct CachedList {
    fetched: u64,
    tcp: Vec<SocketAddr>,
    ws: Vec<String>,
}

#[derive(Deserialize)]
struct Directory {
    response: DirectoryInner,
}

#[derive(Deserialize)]
struct DirectoryInner {
    serverlist: Vec<SocketAddr>,
    serverlist_websockets: Vec<String>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Connection managers ordered by measured latency, ranked once a day and cached.
///
/// steam-vent shuffles the global list, so a session can land on a server across the world and pay
/// that round trip on every request; racing TCP handshakes picks the nearest one instead.
pub async fn servers() -> Result<ServerList> {
    let path = paths::cache().join("cm.json");
    let cached: Option<CachedList> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    let list = match cached {
        Some(c) if now().saturating_sub(c.fetched) < LIST_MAX_AGE && !c.ws.is_empty() => c,
        _ => {
            let lists =
                futures_util::future::join_all(REGION_CELLS.iter().map(|cell| async move {
                    let url = format!(
                        "https://api.steampowered.com/ISteamDirectory/GetCMList/v1/?cellid={cell}"
                    );
                    let dir: Directory = reqwest::get(url).await.ok()?.json().await.ok()?;
                    Some(dir.response)
                }))
                .await;
            let mut fresh = CachedList {
                fetched: now(),
                tcp: Vec::new(),
                ws: Vec::new(),
            };
            for l in lists.into_iter().flatten() {
                fresh.tcp.extend(l.serverlist);
                fresh.ws.extend(l.serverlist_websockets);
            }
            fresh.tcp.sort();
            fresh.tcp.dedup();
            fresh.ws.sort();
            fresh.ws.dedup();
            fresh.ws = spread_by_region(fresh.ws);
            fresh.ws = rank_by_latency(fresh.ws, PROBED, Duration::from_millis(1200)).await;
            if !fresh.ws.is_empty() {
                let _ = std::fs::write(&path, serde_json::to_vec(&fresh)?);
            }
            fresh
        }
    };
    let ws = list.ws;
    tracing::debug!(nearest = ?ws.first(), "connection manager");
    ServerList::new(list.tcp, ws).context("Steam returned no servers")
}

/// Interleaves hosts so the probed prefix samples every region rather than one region's ports.
fn spread_by_region(hosts: Vec<String>) -> Vec<String> {
    let region = |h: &str| {
        h.split('.')
            .next()
            .unwrap_or("")
            .rsplit('-')
            .next()
            .unwrap_or("")
            .to_string()
    };
    let mut groups: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for h in hosts {
        groups.entry(region(&h)).or_default().push(h);
    }
    let mut out = Vec::new();
    while groups.values().any(|g| !g.is_empty()) {
        for g in groups.values_mut() {
            if !g.is_empty() {
                out.push(g.remove(0));
            }
        }
    }
    out
}

/// Orders hosts by TCP handshake time to their IPv4 address; DNS is resolved first and not timed,
/// and IPv6 is skipped because a broken v6 route stalls until the timeout.
async fn rank_by_latency(hosts: Vec<String>, probe: usize, limit: Duration) -> Vec<String> {
    let probes = hosts.iter().take(probe).cloned().map(|host| async move {
        let addr = match tokio::net::lookup_host(&host).await {
            Ok(mut a) => a.find(SocketAddr::is_ipv4),
            Err(e) => {
                tracing::debug!(%host, "lookup failed: {e}");
                None
            }
        }?;
        let mut best = None;
        for _ in 0..2 {
            let started = Instant::now();
            if let Ok(Ok(_)) =
                tokio::time::timeout(limit, tokio::net::TcpStream::connect(addr)).await
            {
                best = Some(best.map_or(started.elapsed(), |b: Duration| b.min(started.elapsed())));
            }
        }
        best
    });
    let rtts = futures_util::future::join_all(probes).await;
    let mut measured: Vec<(Duration, String)> = hosts
        .iter()
        .take(probe)
        .zip(rtts)
        .map(|(h, rtt)| (rtt.unwrap_or(Duration::MAX), h.clone()))
        .collect();
    measured.sort_by_key(|(rtt, _)| *rtt);
    tracing::debug!(?measured, "connection manager latency");
    let mut ranked: Vec<String> = measured.into_iter().map(|(_, h)| h).collect();
    ranked.extend(hosts.into_iter().skip(probe));
    ranked
}

const RACED: usize = 3;

/// Opens websockets to the three nearest connection managers at once and keeps the first to answer:
/// a nearby CM can still stall its handshake for seconds, and racing hides that.
pub async fn handshake(servers: &ServerList) -> Result<UnAuthenticatedConnection> {
    let tcp = servers.tcp_servers();
    let attempts = servers.ws_servers().into_iter().take(RACED).map(|host| {
        let single = ServerList::new(tcp.clone(), vec![host]);
        Box::pin(async move {
            Ok::<_, anyhow::Error>(UnAuthenticatedConnection::connect(&single?).await?)
        })
    });
    let (conn, _) = futures_util::future::select_ok(attempts).await?;
    Ok(conn)
}

/// Opens an anonymous connection to the nearest Steam connection manager.
pub async fn connect() -> Result<Connection> {
    Ok(handshake(&servers().await?).await?.anonymous().await?)
}
