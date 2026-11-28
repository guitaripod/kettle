use crate::vdf::{self, Kv};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The parts of a local Steam installation kettle reads and writes.
#[derive(Debug, Clone)]
pub struct SteamInstall {
    pub root: PathBuf,
    pub libraries: Vec<PathBuf>,
}

/// One appmanifest, as Steam left it on disk.
#[derive(Debug, Clone)]
pub struct InstalledApp {
    pub appid: u32,
    pub name: String,
    pub library: PathBuf,
    pub install_dir: String,
    pub state_flags: u32,
    pub size_on_disk: u64,
    pub build_id: u64,
    pub beta_key: String,
}

impl InstalledApp {
    pub fn path(&self) -> PathBuf {
        self.library
            .join("steamapps/common")
            .join(&self.install_dir)
    }

    pub fn manifest_path(&self) -> PathBuf {
        self.library
            .join("steamapps")
            .join(format!("appmanifest_{}.acf", self.appid))
    }

    /// Fully installed (4) with no update required, missing or corrupt files, or update in flight.
    pub fn is_ready(&self) -> bool {
        const PENDING: u32 = 2 | 32 | 128 | 256 | 512 | 1024 | 2048;
        self.state_flags & 4 != 0 && self.state_flags & PENDING == 0
    }
}

/// A Steam account remembered on this machine.
#[derive(Debug, Clone)]
pub struct LocalUser {
    pub steam_id: u64,
    pub persona_name: String,
    pub most_recent: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct PlayStats {
    pub last_played: u64,
    pub playtime_minutes: u64,
}

impl SteamInstall {
    /// Finds the Steam root the same way the client's launcher does, native before Flatpak.
    pub fn discover() -> Option<Self> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        let candidates = [
            home.join(".local/share/Steam"),
            home.join(".steam/steam"),
            home.join(".steam/debian-installation"),
            home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"),
        ];
        let root = candidates.into_iter().find(|p| {
            p.join("steamapps").is_dir() || p.join("config/libraryfolders.vdf").is_file()
        })?;
        let root = fs::canonicalize(&root).unwrap_or(root);
        Some(Self::at(root))
    }

    pub fn at(root: PathBuf) -> Self {
        let libraries = read_library_folders(&root);
        Self { root, libraries }
    }

    pub fn installed_apps(&self) -> Vec<InstalledApp> {
        let mut apps: Vec<InstalledApp> = self
            .libraries
            .iter()
            .flat_map(|lib| read_manifests(lib))
            .collect();
        apps.sort_by_key(|a| a.appid);
        apps.dedup_by_key(|a| a.appid);
        apps
    }

    pub fn users(&self) -> Vec<LocalUser> {
        let Ok(text) = fs::read_to_string(self.root.join("config/loginusers.vdf")) else {
            return Vec::new();
        };
        let kv = vdf::parse(&text);
        kv.get("users")
            .map(Kv::entries)
            .unwrap_or_default()
            .iter()
            .filter_map(|(id, user)| {
                Some(LocalUser {
                    steam_id: id.parse().ok()?,
                    persona_name: user.str_at("PersonaName").unwrap_or_default().to_string(),
                    most_recent: user.str_at("MostRecent") == Some("1"),
                })
            })
            .collect()
    }

    /// Reads per-app playtime and last-played times from the user's localconfig.vdf.
    pub fn play_stats(&self, steam_id: u64) -> HashMap<u32, PlayStats> {
        let account_id = steam_id & 0xffff_ffff;
        let path = self
            .root
            .join(format!("userdata/{account_id}/config/localconfig.vdf"));
        let Ok(text) = fs::read_to_string(path) else {
            return HashMap::new();
        };
        let kv = vdf::parse(&text);
        kv.path("UserLocalConfigStore/Software/Valve/Steam/apps")
            .or_else(|| kv.path("UserLocalConfigStore/Software/valve/Steam/apps"))
            .map(Kv::entries)
            .unwrap_or_default()
            .iter()
            .filter_map(|(id, app)| {
                Some((
                    id.parse().ok()?,
                    PlayStats {
                        last_played: app.u64_at("LastPlayed").unwrap_or(0),
                        playtime_minutes: app.u64_at("Playtime").unwrap_or(0),
                    },
                ))
            })
            .collect()
    }

    /// Finds artwork Steam already cached for an app, so most covers cost no network at all.
    pub fn cached_art(&self, appid: u32, file: &str) -> Option<PathBuf> {
        let dir = self.root.join(format!("appcache/librarycache/{appid}"));
        let direct = dir.join(file);
        if direct.is_file() {
            return Some(direct);
        }
        fs::read_dir(&dir)
            .ok()?
            .flatten()
            .map(|e| e.path().join(file))
            .find(|p| p.is_file())
    }

    pub fn is_running(&self) -> bool {
        let Ok(pid) = fs::read_to_string(home_path(".steam/steam.pid")) else {
            return false;
        };
        let pid = pid.trim();
        !pid.is_empty() && Path::new(&format!("/proc/{pid}")).exists()
    }

    pub fn free_space(library: &Path) -> Option<u64> {
        let out = std::process::Command::new("df")
            .args(["--output=avail", "-B1"])
            .arg(library)
            .output()
            .ok()?;
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .nth(1)?
            .trim()
            .parse()
            .ok()
    }
}

fn home_path(rel: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default()).join(rel)
}

fn read_library_folders(root: &Path) -> Vec<PathBuf> {
    let text = fs::read_to_string(root.join("config/libraryfolders.vdf"))
        .or_else(|_| fs::read_to_string(root.join("steamapps/libraryfolders.vdf")))
        .unwrap_or_default();
    let kv = vdf::parse(&text);
    let mut libs: Vec<PathBuf> = kv
        .get("libraryfolders")
        .map(Kv::entries)
        .unwrap_or_default()
        .iter()
        .filter_map(|(_, lib)| lib.str_at("path").map(PathBuf::from))
        .filter(|p| p.join("steamapps").is_dir())
        .collect();
    if libs.is_empty() {
        libs.push(root.to_path_buf());
    }
    libs
}

fn read_manifests(library: &Path) -> Vec<InstalledApp> {
    let Ok(dir) = fs::read_dir(library.join("steamapps")) else {
        return Vec::new();
    };
    dir.flatten()
        .filter(|e| {
            let name = e.file_name();
            let name = name.to_string_lossy();
            name.starts_with("appmanifest_") && name.ends_with(".acf")
        })
        .filter_map(|e| parse_manifest(library, &fs::read_to_string(e.path()).ok()?))
        .collect()
}

fn parse_manifest(library: &Path, text: &str) -> Option<InstalledApp> {
    let kv = vdf::parse(text);
    let st = kv.get("AppState")?;
    Some(InstalledApp {
        appid: st.u64_at("appid")? as u32,
        name: st.str_at("name").unwrap_or_default().to_string(),
        library: library.to_path_buf(),
        install_dir: st.str_at("installdir").unwrap_or_default().to_string(),
        state_flags: st.u64_at("StateFlags").unwrap_or(0) as u32,
        size_on_disk: st.u64_at("SizeOnDisk").unwrap_or(0),
        build_id: st.u64_at("buildid").unwrap_or(0),
        beta_key: st
            .str_at("UserConfig/BetaKey")
            .or_else(|| st.str_at("MountedConfig/BetaKey"))
            .unwrap_or_default()
            .to_string(),
    })
}
