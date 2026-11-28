use crate::vdf::{self, Kv};
use anyhow::Result;
use std::collections::HashMap;
use steam_vent::{Connection, ConnectionTrait};
use steam_vent_proto::steammessages_clientserver_appinfo::{
    CMsgClientPICSAccessTokenRequest, CMsgClientPICSAccessTokenResponse,
    CMsgClientPICSProductInfoRequest, CMsgClientPICSProductInfoResponse,
    cmsg_client_picsproduct_info_request::{AppInfo as AppRequest, PackageInfo as PackageRequest},
};
use tokio_stream::StreamExt;

/// Steam rejects product-info requests much larger than this.
const BATCH: usize = 250;

/// Raw product info for one app, as the text KeyValues tree PICS returns.
#[derive(Debug, Clone)]
pub struct AppProduct {
    pub appid: u32,
    pub change_number: u32,
    pub kv: Kv,
}

/// Asks Steam for access tokens, which unlock the full (non-public) product info of owned apps.
pub async fn app_tokens(conn: &Connection, appids: &[u32]) -> Result<HashMap<u32, u64>> {
    let mut tokens = HashMap::new();
    for chunk in appids.chunks(BATCH) {
        let req = CMsgClientPICSAccessTokenRequest {
            appids: chunk.to_vec(),
            ..Default::default()
        };
        let res: CMsgClientPICSAccessTokenResponse = conn.job(req).await?;
        for t in res.app_access_tokens {
            tokens.insert(t.appid(), t.access_token());
        }
    }
    Ok(tokens)
}

pub async fn apps(
    conn: &Connection,
    appids: &[u32],
    tokens: &HashMap<u32, u64>,
) -> Result<Vec<AppProduct>> {
    let mut out = Vec::with_capacity(appids.len());
    for chunk in appids.chunks(BATCH) {
        let req = CMsgClientPICSProductInfoRequest {
            apps: chunk
                .iter()
                .map(|&appid| AppRequest {
                    appid: Some(appid),
                    access_token: tokens.get(&appid).copied(),
                    ..Default::default()
                })
                .collect(),
            meta_data_only: Some(false),
            single_response: Some(false),
            ..Default::default()
        };
        let mut stream = std::pin::pin!(conn.job_multi::<_, CMsgClientPICSProductInfoResponse>(req));
        while let Some(res) = stream.next().await {
            let res = res?;
            let host = res.http_host.clone();
            for app in res.apps {
                let Some(text) = app_buffer(&app, host.as_deref()).await else {
                    continue;
                };
                let kv = vdf::parse(&text);
                let kv = kv.get("appinfo").cloned().unwrap_or(kv);
                out.push(AppProduct {
                    appid: app.appid(),
                    change_number: app.change_number(),
                    kv,
                });
            }
        }
    }
    Ok(out)
}

/// Product info for packages (licenses), used to map what an account owns to apps and depots.
pub async fn packages(conn: &Connection, packages: &[(u32, u64)]) -> Result<Vec<(u32, Vec<u8>)>> {
    let mut out = Vec::new();
    for chunk in packages.chunks(BATCH) {
        let req = CMsgClientPICSProductInfoRequest {
            packages: chunk
                .iter()
                .map(|&(id, token)| PackageRequest {
                    packageid: Some(id),
                    access_token: Some(token),
                    ..Default::default()
                })
                .collect(),
            meta_data_only: Some(false),
            ..Default::default()
        };
        let mut stream = std::pin::pin!(conn.job_multi::<_, CMsgClientPICSProductInfoResponse>(req));
        while let Some(res) = stream.next().await {
            for pkg in res?.packages {
                if let Some(buf) = pkg.buffer.clone() {
                    out.push((pkg.packageid(), buf));
                }
            }
        }
    }
    Ok(out)
}

/// Large app infos arrive as a SHA to fetch over HTTP instead of inline.
async fn app_buffer(
    app: &steam_vent_proto::steammessages_clientserver_appinfo::cmsg_client_picsproduct_info_response::AppInfo,
    host: Option<&str>,
) -> Option<String> {
    if let Some(buf) = &app.buffer {
        return Some(String::from_utf8_lossy(buf).trim_end_matches('\0').to_string());
    }
    let (host, sha) = (host?, app.sha.as_ref()?);
    let hex: String = sha.iter().map(|b| format!("{b:02x}")).collect();
    let url = format!("https://{host}/appinfo/{}/sha/{hex}.txt", app.appid());
    let body = reqwest::get(url).await.ok()?.text().await.ok()?;
    Some(body)
}
