use super::{Chunk, DepotKey, Manifest};
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use steam_vent::{Connection, ConnectionTrait};
use steam_vent_proto::steammessages_clientserver_2::{
    CMsgClientGetDepotDecryptionKey, CMsgClientGetDepotDecryptionKeyResponse,
};
use steam_vent_proto::steammessages_contentsystem_steamclient::{
    CContentServerDirectory_GetManifestRequestCode_Request,
    CContentServerDirectory_GetServersForSteamPipe_Request,
};

#[derive(Debug, Clone)]
struct Server {
    base: String,
}

/// A pool of Steam content servers with round-robin failover between them.
#[derive(Clone)]
pub struct Cdn {
    servers: Arc<Vec<Server>>,
    next: Arc<AtomicUsize>,
    http: reqwest::Client,
}

impl Cdn {
    pub async fn discover(conn: &Connection) -> Result<Self> {
        let req = CContentServerDirectory_GetServersForSteamPipe_Request {
            cell_id: Some(conn.cell_id()),
            max_servers: Some(20),
            ..Default::default()
        };
        let res = conn.service_method(req).await?;
        let mut servers: Vec<(i32, Server)> = res
            .servers
            .iter()
            .filter(|s| matches!(s.type_(), "CDN" | "SteamCache") && !s.use_as_proxy())
            .filter(|s| s.allowed_app_ids.is_empty())
            .map(|s| {
                let scheme = if s.https_support() == "mandatory" { "https" } else { "http" };
                (s.weighted_load() as i32, Server { base: format!("{scheme}://{}", s.host()) })
            })
            .collect();
        servers.sort_by_key(|(load, _)| *load);
        if servers.is_empty() {
            bail!("Steam returned no content servers");
        }
        let http = reqwest::Client::builder()
            .user_agent("Valve/Steam HTTP Client 1.0")
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(120))
            .pool_max_idle_per_host(32)
            .build()?;
        Ok(Self {
            servers: Arc::new(servers.into_iter().map(|(_, s)| s).collect()),
            next: Arc::new(AtomicUsize::new(0)),
            http,
        })
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>> {
        let mut last = None;
        for _ in 0..self.servers.len().clamp(3, 8) {
            let idx = self.next.fetch_add(1, Ordering::Relaxed) % self.servers.len();
            let url = format!("{}/{path}", self.servers[idx].base);
            match self.http.get(&url).send().await.and_then(|r| r.error_for_status()) {
                Ok(res) => match res.bytes().await {
                    Ok(b) => return Ok(b.to_vec()),
                    Err(e) => last = Some(anyhow::Error::from(e)),
                },
                Err(e) if e.status().is_some_and(|s| s.as_u16() == 404) => {
                    bail!("{url}: not found")
                }
                Err(e) => last = Some(e.into()),
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("no content server answered")))
    }

    /// Downloads a manifest and returns it parsed together with the raw zip, which callers cache.
    pub async fn manifest(
        &self,
        conn: &Connection,
        appid: u32,
        depot: u32,
        gid: u64,
        branch: &str,
        key: Option<&DepotKey>,
    ) -> Result<(Manifest, Vec<u8>)> {
        let code = manifest_request_code(conn, appid, depot, gid, branch).await?;
        let bytes = self
            .get(&format!("depot/{depot}/manifest/{gid}/5/{code}"))
            .await
            .with_context(|| format!("downloading manifest {gid} of depot {depot}"))?;
        Ok((Manifest::from_cdn_zip(&bytes, key)?, bytes))
    }

    pub async fn chunk(&self, depot: u32, chunk: &Chunk) -> Result<Vec<u8>> {
        self.get(&format!("depot/{depot}/chunk/{}", chunk.id())).await
    }
}

async fn manifest_request_code(
    conn: &Connection,
    appid: u32,
    depot: u32,
    gid: u64,
    branch: &str,
) -> Result<u64> {
    let req = CContentServerDirectory_GetManifestRequestCode_Request {
        app_id: Some(appid),
        depot_id: Some(depot),
        manifest_id: Some(gid),
        app_branch: Some(branch.to_string()),
        ..Default::default()
    };
    let res = conn.service_method(req).await?;
    Ok(res.manifest_request_code())
}

pub async fn depot_key(conn: &Connection, appid: u32, depot: u32) -> Result<DepotKey> {
    let req = CMsgClientGetDepotDecryptionKey {
        depot_id: Some(depot),
        app_id: Some(appid),
        ..Default::default()
    };
    let res: CMsgClientGetDepotDecryptionKeyResponse = conn.job(req).await?;
    if res.eresult() != 1 {
        bail!("no access to depot {depot} (EResult {})", res.eresult());
    }
    res.depot_encryption_key()
        .try_into()
        .context("depot key is not 32 bytes")
}
