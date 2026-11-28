use std::path::PathBuf;
use std::sync::OnceLock;

fn dirs() -> &'static directories::ProjectDirs {
    static DIRS: OnceLock<directories::ProjectDirs> = OnceLock::new();
    DIRS.get_or_init(|| {
        directories::ProjectDirs::from("", "", "kettle").expect("no home directory")
    })
}

fn ensure(path: PathBuf) -> PathBuf {
    let _ = std::fs::create_dir_all(&path);
    path
}

pub fn data() -> PathBuf {
    ensure(dirs().data_dir().to_path_buf())
}

pub fn cache() -> PathBuf {
    ensure(dirs().cache_dir().to_path_buf())
}

pub fn manifests() -> PathBuf {
    ensure(data().join("manifests"))
}

pub fn art() -> PathBuf {
    ensure(cache().join("art"))
}

pub fn thumbs() -> PathBuf {
    ensure(cache().join("thumbs"))
}

pub fn session_file() -> PathBuf {
    data().join("session.json")
}

pub fn library_cache() -> PathBuf {
    cache().join("library.json")
}

pub fn settings_file() -> PathBuf {
    ensure(dirs().config_dir().to_path_buf()).join("settings.json")
}
