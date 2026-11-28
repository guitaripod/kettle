use crate::library::Game;
use crate::local::SteamInstall;
use crate::vdf::{self, Kv};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Mode {
    /// Hand the launch to the Steam client, which keeps overlay, cloud saves and Steam Input.
    #[default]
    Steam,
    /// Build the Proton or runtime command line ourselves, the way Steam does, without its UI.
    Direct,
}

pub fn launch(steam: &SteamInstall, game: &Game, mode: Mode) -> Result<()> {
    match mode {
        Mode::Steam => via_steam(steam, game.appid),
        Mode::Direct => direct(steam, game),
    }
}

fn via_steam(steam: &SteamInstall, appid: u32) -> Result<()> {
    let mut cmd = Command::new("steam");
    if !steam.is_running() {
        cmd.arg("-silent");
    }
    cmd.arg(format!("steam://rungameid/{appid}"));
    spawn_detached(cmd).context("starting steam")
}

fn spawn_detached(mut cmd: Command) -> Result<()> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    let child = cmd.spawn()?;
    std::thread::spawn(move || {
        let mut child = child;
        let _ = child.wait();
    });
    Ok(())
}

/// Builds and runs the command line Steam would, so DRM-free games start without the client.
fn direct(steam: &SteamInstall, game: &Game) -> Result<()> {
    let cmd = direct_command(steam, game)?;
    tracing::info!(appid = game.appid, cmd = ?cmd, "direct launch");
    spawn_detached(cmd)
}

pub fn direct_command(steam: &SteamInstall, game: &Game) -> Result<Command> {
    let installed = game.installed.as_ref().context("not installed")?;
    let meta = game
        .meta
        .as_ref()
        .context("no product info yet; sign in or refresh")?;
    let root = installed.path();
    let pick = |os: &str| {
        let candidates = |any_branch: bool| {
            meta.launch
                .iter()
                .filter(move |l| {
                    any_branch || l.betakey.is_empty() || l.betakey == installed.beta_key
                })
                .filter(|l| l.oslist.is_empty() || l.oslist.split(',').any(|o| o.trim() == os))
                .filter(|l| root.join(l.executable.replace('\\', "/")).exists())
                .min_by_key(|l| {
                    (
                        !matches!(l.kind.as_str(), "" | "default" | "none"),
                        l.oslist.is_empty(),
                    )
                })
                .cloned()
        };
        candidates(false).or_else(|| candidates(true))
    };
    let (entry, windows) = match (pick("linux"), pick("windows")) {
        (Some(l), _) if meta.native_linux() => (l, false),
        (_, Some(w)) => (w, true),
        (Some(l), None) => (l, false),
        (None, None) => bail!("no launch entry matches the installed files"),
    };
    let exe = root.join(entry.executable.replace('\\', "/"));
    let workdir = if entry.workingdir.is_empty() {
        exe.parent().map(Path::to_path_buf).unwrap_or(root.clone())
    } else {
        root.join(entry.workingdir.replace('\\', "/"))
    };
    let mut argv: Vec<String> = Vec::new();
    let compat_data = installed
        .library
        .join(format!("steamapps/compatdata/{}", game.appid));
    if windows {
        let proton = resolve_proton(steam, game.appid).context("no Proton installed")?;
        if let Some(runtime) = runtime_for(steam, &proton.require_tool) {
            argv.extend(runtime_entry(&runtime));
        }
        argv.push(proton.dir.join("proton").to_string_lossy().into_owned());
        argv.push("waitforexitandrun".into());
        fs::create_dir_all(&compat_data)?;
    } else if let Some(runtime) = runtime_named(steam, &meta.linux_tool) {
        argv.extend(runtime_entry(&runtime));
    } else {
        let scout = steam.root.join("ubuntu12_32/steam-runtime/run.sh");
        if scout.is_file() {
            argv.push(scout.to_string_lossy().into_owned());
        }
    }
    argv.push(exe.to_string_lossy().into_owned());
    argv.extend(split_args(&entry.arguments));

    let user_options = launch_options(steam, game.appid);
    let mut cmd = match user_options.filter(|o| !o.trim().is_empty()) {
        Some(opts) => {
            let quoted: Vec<String> = argv.iter().map(|a| shell_quote(a)).collect();
            let line = if opts.contains("%command%") {
                opts.replace("%command%", &quoted.join(" "))
            } else {
                format!("{} {opts}", quoted.join(" "))
            };
            let mut c = Command::new("sh");
            c.arg("-c").arg(line);
            c
        }
        None => {
            let mut c = Command::new(&argv[0]);
            c.args(&argv[1..]);
            c
        }
    };
    let id = game.appid.to_string();
    cmd.current_dir(workdir)
        .env("SteamAppId", &id)
        .env("SteamGameId", &id)
        .env("SteamOverlayGameId", &id)
        .env("STEAM_COMPAT_APP_ID", &id)
        .env("STEAM_COMPAT_DATA_PATH", &compat_data)
        .env("STEAM_COMPAT_CLIENT_INSTALL_PATH", &steam.root)
        .env("STEAM_COMPAT_INSTALL_PATH", &root)
        .env(
            "STEAM_COMPAT_LIBRARY_PATHS",
            steam
                .libraries
                .iter()
                .map(|l| l.join("steamapps").to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(":"),
        );
    Ok(cmd)
}

#[derive(Debug, Clone)]
pub struct Proton {
    pub dir: PathBuf,
    pub require_tool: String,
}

/// Uses the per-game compatibility tool from Steam's config, then the global default, then the newest Proton.
pub fn resolve_proton(steam: &SteamInstall, appid: u32) -> Option<Proton> {
    let tools = compat_tools(steam);
    let config = fs::read_to_string(steam.root.join("config/config.vdf")).unwrap_or_default();
    let kv = vdf::parse(&config);
    let mapping = kv.path("InstallConfigStore/Software/Valve/Steam/CompatToolMapping");
    let wanted = [appid.to_string(), "0".to_string()]
        .into_iter()
        .filter_map(|k| mapping?.get(&k)?.str_at("name").map(str::to_string))
        .find(|n| !n.is_empty());
    let chosen = wanted
        .and_then(|w| tools.iter().find(|(name, _)| *name == w))
        .or_else(|| {
            tools
                .iter()
                .filter(|(n, _)| n.starts_with("proton_"))
                .max_by_key(|(n, _)| proton_rank(n))
        })?;
    let manifest = fs::read_to_string(chosen.1.join("toolmanifest.vdf")).unwrap_or_default();
    let require_tool = vdf::parse(&manifest)
        .str_at("manifest/require_tool_appid")
        .unwrap_or_default()
        .to_string();
    Some(Proton {
        dir: chosen.1.clone(),
        require_tool,
    })
}

fn proton_rank(name: &str) -> (u32, u32) {
    match name {
        "proton_experimental" => (1000, 0),
        "proton_hotfix" => (0, 0),
        _ => {
            let digits: String = name.chars().filter(char::is_ascii_digit).collect();
            (digits.parse().unwrap_or(0), 0)
        }
    }
}

/// Lists installed compatibility tools by the internal names Steam's config uses.
pub fn compat_tools(steam: &SteamInstall) -> Vec<(String, PathBuf)> {
    let mut tools = Vec::new();
    for lib in &steam.libraries {
        let Ok(dir) = fs::read_dir(lib.join("steamapps/common")) else {
            continue;
        };
        for e in dir.flatten() {
            let path = e.path();
            if !path.join("proton").is_file() {
                continue;
            }
            let dirname = e.file_name().to_string_lossy().to_string();
            tools.push((official_tool_name(&dirname), path));
        }
    }
    for base in [
        steam.root.join("compatibilitytools.d"),
        PathBuf::from("/usr/share/steam/compatibilitytools.d"),
    ] {
        let Ok(dir) = fs::read_dir(base) else {
            continue;
        };
        for e in dir.flatten() {
            let path = e.path();
            let Ok(text) = fs::read_to_string(path.join("compatibilitytool.vdf")) else {
                continue;
            };
            let kv = vdf::parse(&text);
            for (name, _) in kv
                .path("compatibilitytools/compat_tools")
                .map(Kv::entries)
                .unwrap_or_default()
            {
                tools.push((name.clone(), path.clone()));
            }
        }
    }
    tools
}

fn official_tool_name(dir: &str) -> String {
    let lower = dir.to_lowercase();
    if lower.contains("experimental") {
        return "proton_experimental".into();
    }
    if lower.contains("hotfix") {
        return "proton_hotfix".into();
    }
    let version: String = lower
        .trim_start_matches("proton")
        .trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .to_string();
    format!("proton_{version}")
}

/// Finds the Steam Linux Runtime a compatibility tool requires by the runtime's app id.
fn runtime_for(steam: &SteamInstall, appid: &str) -> Option<PathBuf> {
    let appid: u32 = appid.parse().ok()?;
    steam
        .installed_apps()
        .into_iter()
        .find(|a| a.appid == appid)
        .map(|a| a.path())
        .filter(|p| p.join("_v2-entry-point").is_file())
}

fn runtime_named(steam: &SteamInstall, name: &str) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    steam
        .libraries
        .iter()
        .map(|l| l.join("steamapps/common").join(name))
        .find(|p| p.join("_v2-entry-point").is_file())
}

fn runtime_entry(runtime: &Path) -> Vec<String> {
    vec![
        runtime
            .join("_v2-entry-point")
            .to_string_lossy()
            .into_owned(),
        "--verb=waitforexitandrun".into(),
        "--".into(),
    ]
}

/// The user's per-game launch options from Steam's localconfig.vdf.
pub fn launch_options(steam: &SteamInstall, appid: u32) -> Option<String> {
    let user = steam
        .users()
        .into_iter()
        .find(|u| u.most_recent)
        .or_else(|| steam.users().into_iter().next())?;
    let path = steam.root.join(format!(
        "userdata/{}/config/localconfig.vdf",
        user.steam_id & 0xffff_ffff
    ));
    let kv = vdf::parse(&fs::read_to_string(path).ok()?);
    let apps = kv
        .path("UserLocalConfigStore/Software/Valve/Steam/apps")
        .or_else(|| kv.path("UserLocalConfigStore/Software/valve/Steam/apps"))?;
    apps.get(&appid.to_string())?
        .str_at("LaunchOptions")
        .map(str::to_string)
}

fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    for c in s.chars() {
        match c {
            '"' => quoted = !quoted,
            c if c.is_whitespace() && !quoted => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_official_proton_dirs() {
        assert_eq!(official_tool_name("Proton 9.0"), "proton_9");
        assert_eq!(
            official_tool_name("Proton - Experimental"),
            "proton_experimental"
        );
        assert_eq!(official_tool_name("Proton 10.0"), "proton_10");
    }

    #[test]
    fn splits_quoted_arguments() {
        assert_eq!(split_args("-a \"b c\"  d"), vec!["-a", "b c", "d"]);
    }
}
