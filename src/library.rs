use crate::local::{InstalledApp, PlayStats, SteamInstall};
use crate::paths;
use crate::vdf::Kv;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

/// One way to start an app, as listed in its product info.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LaunchEntry {
    pub executable: String,
    pub arguments: String,
    pub workingdir: String,
    pub oslist: String,
    pub kind: String,
    pub description: String,
    pub betakey: String,
}

/// The slice of an app's product info kettle needs, cached so start-up never waits on the network.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AppMeta {
    pub appid: u32,
    pub change_number: u32,
    pub name: String,
    pub kind: String,
    pub oslist: String,
    pub capsule: String,
    pub hero: String,
    pub logo: String,
    pub header: String,
    pub developer: String,
    pub publisher: String,
    pub release: u64,
    pub review: u32,
    pub deck: u32,
    pub controller: String,
    pub public_build: u64,
    #[serde(default)]
    pub branches: Vec<(String, u64)>,
    pub install_dir: String,
    pub launch: Vec<LaunchEntry>,
    pub linux_tool: String,
}

impl AppMeta {
    pub fn from_pics(appid: u32, change_number: u32, kv: &Kv) -> Self {
        let common = |p: &str| {
            kv.str_at(&format!("common/{p}"))
                .unwrap_or_default()
                .to_string()
        };
        let asset = |key: &str, fallback: &str| {
            kv.str_at(&format!("common/library_assets_full/{key}/image/english"))
                .unwrap_or(fallback)
                .to_string()
        };
        let launch = kv
            .path("config/launch")
            .map(Kv::entries)
            .unwrap_or_default()
            .iter()
            .map(|(_, l)| LaunchEntry {
                executable: l.str_at("executable").unwrap_or_default().to_string(),
                arguments: l.str_at("arguments").unwrap_or_default().to_string(),
                workingdir: l.str_at("workingdir").unwrap_or_default().to_string(),
                oslist: l.str_at("config/oslist").unwrap_or_default().to_string(),
                kind: l.str_at("type").unwrap_or_default().to_string(),
                description: l.str_at("description").unwrap_or_default().to_string(),
                betakey: l.str_at("config/betakey").unwrap_or_default().to_string(),
            })
            .collect();
        let linux_tool = kv
            .path("config/app_mappings")
            .map(Kv::entries)
            .unwrap_or_default()
            .iter()
            .find(|(_, m)| m.str_at("platform") == Some("linux"))
            .and_then(|(_, m)| m.str_at("tool"))
            .unwrap_or_default()
            .to_string();
        Self {
            appid,
            change_number,
            name: common("name"),
            kind: common("type").to_lowercase(),
            oslist: common("oslist"),
            capsule: asset("library_capsule", "library_600x900.jpg"),
            hero: asset("library_hero", "library_hero.jpg"),
            logo: asset("library_logo", "logo.png"),
            header: kv
                .str_at("common/header_image/english")
                .unwrap_or("header.jpg")
                .to_string(),
            developer: kv
                .str_at("extended/developer")
                .unwrap_or_default()
                .to_string(),
            publisher: kv
                .str_at("extended/publisher")
                .unwrap_or_default()
                .to_string(),
            release: kv.u64_at("common/steam_release_date").unwrap_or(0),
            review: kv.u64_at("common/review_percentage").unwrap_or(0) as u32,
            deck: kv
                .u64_at("common/steam_deck_compatibility/category")
                .unwrap_or(0) as u32,
            controller: common("controller_support"),
            public_build: kv.u64_at("depots/branches/public/buildid").unwrap_or(0),
            branches: kv
                .path("depots/branches")
                .map(Kv::entries)
                .unwrap_or_default()
                .iter()
                .filter_map(|(name, b)| Some((name.clone(), b.u64_at("buildid")?)))
                .collect(),
            install_dir: kv
                .str_at("config/installdir")
                .unwrap_or_default()
                .to_string(),
            launch,
            linux_tool,
        }
    }

    /// The build Steam serves on a branch; unknown branches fall back to public.
    pub fn build_for(&self, branch: &str) -> u64 {
        let branch = if branch.is_empty() { "public" } else { branch };
        self.branches
            .iter()
            .find(|(name, _)| name == branch)
            .map_or(self.public_build, |(_, b)| *b)
    }

    pub fn native_linux(&self) -> bool {
        self.oslist.split(',').any(|o| o.trim() == "linux")
    }

    /// Whether the library shows this app; Steam hides DLC, configs and redistributables too.
    pub fn listed(&self) -> bool {
        self.kind.is_empty()
            || matches!(self.kind.as_str(), "game" | "application" | "demo" | "beta")
    }
}

#[derive(Debug, Clone)]
pub struct Game {
    pub appid: u32,
    pub name: String,
    pub sort_key: String,
    pub search_key: String,
    pub meta: Option<AppMeta>,
    pub installed: Option<InstalledApp>,
    pub stats: PlayStats,
}

impl Game {
    pub fn update_available(&self) -> bool {
        match (&self.installed, &self.meta) {
            (Some(i), Some(m)) => {
                let target = m.build_for(&i.beta_key);
                !i.is_ready() || (target != 0 && i.build_id != 0 && i.build_id != target)
            }
            (Some(i), None) => !i.is_ready(),
            _ => false,
        }
    }
}

/// Bumped whenever `AppMeta` gains fields, so stale caches refetch instead of misreporting.
const CACHE_VERSION: u32 = 2;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Cache {
    #[serde(default)]
    pub version: u32,
    pub owned: Vec<OwnedApp>,
    pub meta: HashMap<u32, AppMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OwnedApp {
    pub appid: u32,
    pub name: String,
    pub playtime_minutes: u64,
    pub last_played: u64,
}

impl Cache {
    pub fn load() -> Self {
        std::fs::read(paths::library_cache())
            .ok()
            .and_then(|b| serde_json::from_slice::<Cache>(&b).ok())
            .map(|mut c| {
                if c.version != CACHE_VERSION {
                    c.meta.clear();
                    c.version = CACHE_VERSION;
                }
                c
            })
            .unwrap_or(Cache {
                version: CACHE_VERSION,
                ..Default::default()
            })
    }

    pub fn save(&self) {
        let path = paths::library_cache();
        let tmp = path.with_extension("tmp");
        if let Ok(bytes) = serde_json::to_vec(self)
            && std::fs::write(&tmp, bytes).is_ok()
        {
            let _ = std::fs::rename(tmp, path);
        }
    }
}

/// Merges owned apps, local installs, playtime and cached metadata into the list the UI shows.
pub fn build(steam: Option<&SteamInstall>, cache: &Cache, steam_id: Option<u64>) -> Vec<Game> {
    let installed: HashMap<u32, InstalledApp> = steam
        .map(|s| {
            s.installed_apps()
                .into_iter()
                .map(|a| (a.appid, a))
                .collect()
        })
        .unwrap_or_default();
    let stats: HashMap<u32, PlayStats> = match (steam, steam_id.or_else(|| default_user(steam))) {
        (Some(s), Some(id)) => s.play_stats(id),
        _ => HashMap::new(),
    };
    let mut games: HashMap<u32, Game> = HashMap::new();
    for o in &cache.owned {
        games.insert(
            o.appid,
            Game {
                appid: o.appid,
                name: o.name.clone(),
                sort_key: String::new(),
                search_key: String::new(),
                meta: None,
                installed: None,
                stats: PlayStats {
                    last_played: o.last_played,
                    playtime_minutes: o.playtime_minutes,
                },
            },
        );
    }
    for (appid, app) in installed {
        let entry = games.entry(appid).or_insert_with(|| Game {
            appid,
            name: app.name.clone(),
            sort_key: String::new(),
            search_key: String::new(),
            meta: None,
            installed: None,
            stats: PlayStats::default(),
        });
        if entry.name.is_empty() {
            entry.name = app.name.clone();
        }
        entry.installed = Some(app);
    }
    let mut list: Vec<Game> = games
        .into_values()
        .map(|mut g| {
            if let Some(s) = stats.get(&g.appid) {
                g.stats.last_played = g.stats.last_played.max(s.last_played);
                g.stats.playtime_minutes = g.stats.playtime_minutes.max(s.playtime_minutes);
            }
            g.meta = cache.meta.get(&g.appid).cloned();
            if let Some(m) = &g.meta
                && !m.name.is_empty()
            {
                g.name = m.name.clone();
            }
            g.search_key = g.name.to_lowercase();
            g.sort_key = sort_key(&g.search_key);
            g
        })
        .filter(|g| g.meta.as_ref().is_none_or(AppMeta::listed))
        .filter(|g| !g.name.is_empty() || g.installed.is_some())
        .collect();
    list.sort_by(|a, b| a.sort_key.cmp(&b.sort_key));
    list
}

fn default_user(steam: Option<&SteamInstall>) -> Option<u64> {
    let users = steam?.users();
    users
        .iter()
        .find(|u| u.most_recent)
        .or(users.first())
        .map(|u| u.steam_id)
}

/// Sorts the way Steam does: case-insensitive, leading "The " ignored.
fn sort_key(lower: &str) -> String {
    lower.strip_prefix("the ").unwrap_or(lower).to_string()
}

pub fn art_url(appid: u32, asset: &str) -> String {
    format!("https://shared.steamstatic.com/store_item_assets/steam/apps/{appid}/{asset}")
}

pub fn art_cache_path(appid: u32, asset: &str) -> PathBuf {
    paths::art()
        .join(appid.to_string())
        .join(asset.replace('/', "_"))
}
