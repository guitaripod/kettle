use super::{Chunk, DepotKey, Manifest};
use anyhow::{Context, Result, bail};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use steam_vent::{Connection, ConnectionTrait};
use steam_vent_proto::steammessages_clientserver_2::{
    CMsgClientGetDepotDecryptionKey, CMsgClientGetDepotDecryptionKeyResponse,
};
use steam_vent_proto::steammessages_contentsystem_steamclient::{
    CContentServerDirectory_GetManifestRequestCode_Request,
    CContentServerDirectory_GetServersForSteamPipe_Request,
};

#[derive(Debug)]
struct Server {
    base: String,
    stats: Mutex<Stats>,
}

#[derive(Debug, Default)]
struct Stats {
    rate: f64,
    samples: u32,
    inflight: u32,
    failures: u32,
}

/// Content servers differ tenfold in speed, so each request goes to the server expected to finish it
/// first: unmeasured servers get probed once, then traffic flows to fast servers in proportion to
/// their measured rate, and slow or failing ones drop out.
#[derive(Clone)]
pub struct Cdn {
    servers: Arc<Vec<Server>>,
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
                let scheme = if s.https_support() == "mandatory" {
                    "https"
                } else {
                    "http"
                };
                (
                    s.weighted_load() as i32,
                    Server {
                        base: format!("{scheme}://{}", s.host()),
                        stats: Mutex::default(),
                    },
                )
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
            http,
        })
    }

    pub fn hosts(&self) -> Vec<String> {
        self.servers.iter().map(|s| s.base.clone()).collect()
    }

    pub async fn get_from(&self, base: &str, path: &str) -> Result<Vec<u8>> {
        let res = self
            .http
            .get(format!("{base}/{path}"))
            .send()
            .await?
            .error_for_status()?;
        Ok(res.bytes().await?.to_vec())
    }

    fn pick(&self, avoid: Option<usize>) -> usize {
        let stats: Vec<_> = self
            .servers
            .iter()
            .map(|s| s.stats.lock().unwrap())
            .collect();
        let usable = |i: usize| Some(i) != avoid && stats[i].failures < 3;
        if let Some(i) =
            (0..stats.len()).find(|&i| usable(i) && stats[i].samples == 0 && stats[i].inflight == 0)
        {
            drop(stats);
            self.servers[i].stats.lock().unwrap().inflight += 1;
            return i;
        }
        let best = stats.iter().map(|s| s.rate).fold(0.0, f64::max);
        let choice = (0..stats.len())
            .filter(|&i| usable(i) && (stats[i].samples == 0 || stats[i].rate >= best * 0.15))
            .min_by(|&a, &b| {
                let wait = |i: usize| (stats[i].inflight as f64 + 1.0) / stats[i].rate.max(1.0);
                wait(a).total_cmp(&wait(b))
            })
            .or_else(|| (0..stats.len()).find(|&i| Some(i) != avoid))
            .unwrap_or(0);
        drop(stats);
        self.servers[choice].stats.lock().unwrap().inflight += 1;
        choice
    }

    fn record(&self, idx: usize, outcome: Option<(usize, Duration)>) {
        let mut st = self.servers[idx].stats.lock().unwrap();
        st.inflight = st.inflight.saturating_sub(1);
        match outcome {
            Some((bytes, took)) => {
                let rate = bytes as f64 / took.as_secs_f64().max(0.001);
                st.rate = if st.samples == 0 {
                    rate
                } else {
                    st.rate * 0.8 + rate * 0.2
                };
                st.samples += 1;
                st.failures = 0;
            }
            None => {
                st.failures += 1;
                st.rate *= 0.5;
            }
        }
    }

    async fn get(&self, path: &str) -> Result<Vec<u8>> {
        let mut last = None;
        let mut avoid = None;
        for attempt in 0..self.servers.len().clamp(3, 6) {
            let idx = self.pick(avoid);
            let url = format!("{}/{path}", self.servers[idx].base);
            let started = Instant::now();
            let result = async {
                let res = self.http.get(&url).send().await?.error_for_status()?;
                res.bytes().await
            }
            .await;
            match result {
                Ok(b) => {
                    self.record(idx, Some((b.len(), started.elapsed())));
                    return Ok(b.to_vec());
                }
                Err(e) if e.status().is_some_and(|s| s.as_u16() == 404) => {
                    self.record(idx, Some((0, started.elapsed())));
                    bail!("{url}: not found")
                }
                Err(e) => {
                    self.record(idx, None);
                    last = Some(anyhow::Error::from(e));
                    avoid = Some(idx);
                }
            }
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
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
        self.get(&format!("depot/{depot}/chunk/{}", chunk.id()))
            .await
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
