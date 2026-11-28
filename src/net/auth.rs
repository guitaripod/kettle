use crate::paths;
use anyhow::{Context, Result, bail};
use base64::Engine;
use protobuf::{EnumOrUnknown, Message, MessageField};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use steam_vent::auth::{
    AuthConfirmationHandler, DeviceConfirmationHandler, FileGuardDataStore,
    UserProvidedAuthConfirmationHandler,
};
use steam_vent::{Connection, ServerList};
use steam_vent_proto::steammessages_auth_steamclient::{
    CAuthentication_BeginAuthSessionViaQR_Request, CAuthentication_BeginAuthSessionViaQR_Response,
    CAuthentication_DeviceDetails, CAuthentication_PollAuthSessionStatus_Request,
    CAuthentication_PollAuthSessionStatus_Response, EAuthTokenPlatformType,
};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

const DEVICE_NAME: &str = "kettle";

/// What kettle persists to stay signed in: Steam's long-lived refresh token, never the password.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedSession {
    pub account: String,
    pub refresh_token: String,
    pub steam_id: u64,
}

impl SavedSession {
    pub fn load() -> Option<Self> {
        serde_json::from_slice(&std::fs::read(paths::session_file()).ok()?).ok()
    }

    pub fn save(&self) -> Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let path = paths::session_file();
        let tmp = path.with_extension("tmp");
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        std::io::Write::write_all(&mut f, &serde_json::to_vec(self)?)?;
        std::fs::rename(tmp, path)?;
        Ok(())
    }

    pub fn forget() {
        let _ = std::fs::remove_file(paths::session_file());
    }

    pub async fn connect(&self, servers: &ServerList) -> Result<Connection> {
        super::handshake(servers)
            .await?
            .access(&self.account, &self.refresh_token)
            .await
            .context("Steam rejected the saved session; sign in again")
    }
}

fn device_details() -> CAuthentication_DeviceDetails {
    CAuthentication_DeviceDetails {
        device_friendly_name: Some(DEVICE_NAME.into()),
        platform_type: Some(EnumOrUnknown::new(
            EAuthTokenPlatformType::k_EAuthTokenPlatformType_SteamClient,
        )),
        ..Default::default()
    }
}

/// Calls an IAuthenticationService method over Steam's Web API using its protobuf encoding.
async fn web_call<Req: Message, Res: Message>(method: &str, req: &Req) -> Result<Res> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(req.write_to_bytes()?);
    let url = format!("https://api.steampowered.com/IAuthenticationService/{method}/v1");
    let res = reqwest::Client::new()
        .post(url)
        .form(&[("input_protobuf_encoded", encoded)])
        .send()
        .await?;
    let eresult = res
        .headers()
        .get("x-eresult")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(1);
    if eresult != 1 {
        bail!("Steam refused {method} (EResult {eresult})");
    }
    Ok(Res::parse_from_bytes(&res.bytes().await?)?)
}

pub struct QrLogin {
    pub challenge_url: String,
    client_id: u64,
    request_id: Vec<u8>,
    interval: Duration,
}

pub enum QrPoll {
    Waiting,
    NewChallenge,
    Done(SavedSession),
}

impl QrLogin {
    pub async fn begin() -> Result<Self> {
        let req = CAuthentication_BeginAuthSessionViaQR_Request {
            device_friendly_name: Some(DEVICE_NAME.into()),
            platform_type: Some(EnumOrUnknown::new(
                EAuthTokenPlatformType::k_EAuthTokenPlatformType_SteamClient,
            )),
            device_details: MessageField::some(device_details()),
            website_id: Some("Client".into()),
            ..Default::default()
        };
        let res: CAuthentication_BeginAuthSessionViaQR_Response =
            web_call("BeginAuthSessionViaQR", &req).await?;
        Ok(Self {
            challenge_url: res.challenge_url().to_string(),
            client_id: res.client_id(),
            request_id: res.request_id().to_vec(),
            interval: Duration::from_secs_f32(res.interval().max(1.0)),
        })
    }

    pub fn interval(&self) -> Duration {
        self.interval
    }

    pub async fn poll(&mut self) -> Result<QrPoll> {
        let req = CAuthentication_PollAuthSessionStatus_Request {
            client_id: Some(self.client_id),
            request_id: Some(self.request_id.clone()),
            ..Default::default()
        };
        let res: CAuthentication_PollAuthSessionStatus_Response =
            web_call("PollAuthSessionStatus", &req).await?;
        if res.has_new_challenge_url() && !res.new_challenge_url().is_empty() {
            self.challenge_url = res.new_challenge_url().to_string();
            if res.has_new_client_id() {
                self.client_id = res.new_client_id();
            }
            return Ok(QrPoll::NewChallenge);
        }
        if res.has_refresh_token() && !res.refresh_token().is_empty() {
            let token = res.refresh_token().to_string();
            return Ok(QrPoll::Done(SavedSession {
                account: res.account_name().to_string(),
                steam_id: steam_id_from_jwt(&token).unwrap_or(0),
                refresh_token: token,
            }));
        }
        Ok(QrPoll::Waiting)
    }
}

fn steam_id_from_jwt(token: &str) -> Option<u64> {
    let payload = token.split('.').nth(1)?;
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload.trim_end_matches('='))
        .ok()?;
    let v: serde_json::Value = serde_json::from_slice(&json).ok()?;
    v.get("sub")?.as_str()?.parse().ok()
}

/// A Steam Guard prompt the UI answers with a code; an empty answer aborts the login.
pub struct GuardPrompt {
    pub message: String,
    pub reply: mpsc::Sender<String>,
}

/// Signs in with account name and password; approval in the Steam app also works while a code is asked for.
pub async fn password_login(
    servers: &ServerList,
    account: &str,
    password: &str,
    prompts: mpsc::Sender<GuardPrompt>,
) -> Result<(Connection, SavedSession)> {
    let (handler_in, mut ui_out) = tokio::io::duplex(256);
    let (mut ui_in, handler_out) = tokio::io::duplex(256);
    let bridge = tokio::spawn(async move {
        let mut lines = BufReader::new(&mut ui_out);
        let mut message = String::new();
        let mut buf = [0u8; 256];
        loop {
            let n = tokio::io::AsyncReadExt::read(&mut lines, &mut buf)
                .await
                .unwrap_or(0);
            if n == 0 {
                break;
            }
            message.push_str(&String::from_utf8_lossy(&buf[..n]));
            let (tx, mut rx) = mpsc::channel(1);
            if prompts
                .send(GuardPrompt {
                    message: std::mem::take(&mut message),
                    reply: tx,
                })
                .await
                .is_err()
            {
                break;
            }
            let code = rx.recv().await.unwrap_or_default();
            if ui_in
                .write_all(format!("{code}\n").as_bytes())
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let handler = UserProvidedAuthConfirmationHandler::new(handler_out, handler_in)
        .or(DeviceConfirmationHandler);
    let guard = FileGuardDataStore::new(paths::data().join("guard.json"));
    let result = Connection::login(servers, account, password, guard, handler).await;
    bridge.abort();
    let conn = result.map_err(|e| anyhow::anyhow!("{e}"))?;
    let session = SavedSession {
        account: account.to_string(),
        refresh_token: conn
            .access_token()
            .context("Steam returned no token")?
            .to_string(),
        steam_id: u64::from(conn.steam_id()),
    };
    Ok((conn, session))
}
