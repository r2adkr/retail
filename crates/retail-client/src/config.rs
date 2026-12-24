use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::i18n::LangPref;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePref {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub theme: ThemePref,
    #[serde(default)]
    pub language: LangPref,
    /// The newest release the user was told about, so each is told once
    #[serde(default)]
    pub notified_update: Option<String>,
    /// The servers in whose networks files from the user's own devices are
    /// saved without asking. Kept per server, since in someone else's network
    /// that person's devices are the "own" ones, and here rather than in the
    /// daemon, since the files land in this user's Downloads.
    #[serde(default)]
    pub own_files_from: BTreeSet<String>,
}

fn path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    let base =
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"));
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")));
    base.map(|b| b.join("retail").join("tray.json"))
}

impl Config {
    pub fn load() -> Self {
        path().map(|p| Self::read(&p)).unwrap_or_default()
    }

    fn read(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Changes the file and returns what it holds now. The tray app and the
    /// main app both keep something in it, so what this process read earlier
    /// is not written back.
    pub fn change(change: impl FnOnce(&mut Self)) -> Self {
        match path() {
            Some(p) => Self::change_at(&p, change),
            None => {
                let mut config = Self::default();
                change(&mut config);
                config
            }
        }
    }

    fn change_at(path: &Path, change: impl FnOnce(&mut Self)) -> Self {
        let mut config = Self::read(path);
        change(&mut config);
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Renamed into place: the other app never reads half a file
        let part = path.with_extension(format!("{}.part", std::process::id()));
        if let Ok(json) = serde_json::to_vec_pretty(&config)
            && std::fs::write(&part, json).is_ok()
            && std::fs::rename(&part, path).is_err()
        {
            let _ = std::fs::remove_file(&part);
        }
        config
    }

    /// Whether files from the user's own devices in the network of `server`
    /// are saved without asking
    pub fn takes_own_files(&self, server: Option<&str>) -> bool {
        server.is_some_and(|s| self.own_files_from.contains(s))
    }

    pub fn take_own_files(&mut self, server: &str, on: bool) {
        if on {
            self.own_files_from.insert(server.to_string());
        } else {
            self.own_files_from.remove(server);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_keeps_what_the_other_app_wrote() {
        let dir = std::env::temp_dir().join(format!("retail-config-{}", std::process::id()));
        let path = dir.join("tray.json");
        let mine = Config::change_at(&path, |c| c.theme = ThemePref::Dark);
        assert!(mine.theme == ThemePref::Dark);
        Config::change_at(&path, |c| c.take_own_files("https://home", true));
        let now = Config::change_at(&path, |c| c.notified_update = Some("9.0.0".into()));
        assert!(now.theme == ThemePref::Dark && now.takes_own_files(Some("https://home")));
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(left.len(), 1, "no half-written file stays: {left:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unasked_files_are_chosen_per_network() {
        let mut c = Config::default();
        assert!(!c.takes_own_files(Some("https://home")), "off until chosen");
        c.take_own_files("https://home", true);
        assert!(c.takes_own_files(Some("https://home")));
        assert!(!c.takes_own_files(Some("https://work")) && !c.takes_own_files(None));
        c.take_own_files("https://home", false);
        assert!(!c.takes_own_files(Some("https://home")));
    }
}
