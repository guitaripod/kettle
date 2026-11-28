pub mod auth;
pub mod pics;

use anyhow::Result;
use steam_vent::{Connection, ServerList};

/// Opens an anonymous connection to a Steam connection manager.
pub async fn connect() -> Result<Connection> {
    let servers = ServerList::discover().await?;
    Ok(Connection::anonymous(&servers).await?)
}
