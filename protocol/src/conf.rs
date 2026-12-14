//! The small settings files the programs keep: `key = value` lines, where a
//! key may appear several times (one line per remembered host, say).

use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Settings in the order they were read or set.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Conf {
    entries: Vec<(String, String)>,
}

impl Conf {
    pub fn parse(text: &str) -> Self {
        let entries = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| line.split_once('='))
            .map(|(key, value)| (key.trim().to_string(), value.trim().to_string()))
            .filter(|(key, _)| !key.is_empty())
            .collect();
        Self { entries }
    }

    /// The settings in `path`. A file that isn't there yet is no settings.
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path).map(|text| Self::parse(&text)).unwrap_or_default()
    }

    /// Write the settings to `path`, making its folder if needed. With
    /// `private`, only this user can read the file (it holds a password).
    pub fn save(&self, path: &Path, private: bool) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        // Written beside the file and moved into place, so a crash half
        // way leaves the old settings, not half of the new ones.
        let draft = path.with_extension("new");
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let _ = private;
        let mut file = options.open(&draft)?;
        file.write_all(self.to_string().as_bytes())?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&draft, path)
    }

    /// The value of `key` (its first, if it has several).
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, value)| value.as_str())
    }

    pub fn all<'a>(&'a self, key: &'a str) -> impl Iterator<Item = &'a str> {
        self.entries.iter().filter(move |(k, _)| k == key).map(|(_, value)| value.as_str())
    }

    /// A yes/no setting, `default` when it is missing or unreadable.
    pub fn flag(&self, key: &str, default: bool) -> bool {
        match self.get(key) {
            Some("true" | "yes" | "on" | "1") => true,
            Some("false" | "no" | "off" | "0") => false,
            _ => default,
        }
    }

    /// Give `key` this one value.
    pub fn set(&mut self, key: &str, value: impl ToString) {
        self.set_all(key, [value]);
    }

    /// Give `key` these values, in place of any it had.
    pub fn set_all(&mut self, key: &str, values: impl IntoIterator<Item = impl ToString>) {
        self.entries.retain(|(k, _)| k != key);
        for value in values {
            // A value is one line.
            let value: String = value.to_string().chars().filter(|c| !c.is_control()).collect();
            self.entries.push((key.to_string(), value.trim().to_string()));
        }
    }

    pub fn remove(&mut self, key: &str) {
        self.entries.retain(|(k, _)| k != key);
    }
}

impl std::fmt::Display for Conf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (key, value) in &self.entries {
            writeln!(f, "{key} = {value}")?;
        }
        Ok(())
    }
}

/// The folder DeskBridge keeps its settings in. `DESKBRIDGE_CONFIG` names
/// another (tests use that).
pub fn folder() -> PathBuf {
    if let Some(folder) = std::env::var_os("DESKBRIDGE_CONFIG").filter(|folder| !folder.is_empty()) {
        return PathBuf::from(folder);
    }
    let home = || PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
    if cfg!(windows) {
        std::env::var_os("APPDATA").map_or_else(|| PathBuf::from("."), PathBuf::from).join("DeskBridge")
    } else if cfg!(target_os = "macos") {
        home().join("Library/Application Support/DeskBridge")
    } else {
        let base = std::env::var_os("XDG_CONFIG_HOME").filter(|base| !base.is_empty());
        base.map_or_else(|| home().join(".config"), PathBuf::from).join("deskbridge")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_being_written_and_read() {
        let mut conf = Conf::default();
        conf.set("sound", true);
        conf.set_all("host", ["192.168.1.23 | Studio", "10.0.0.7:6000 | Rainer's = Mac"]);
        conf.set("sound", false);
        conf.set("note", "two\nlines");
        let read = Conf::parse(&conf.to_string());
        assert_eq!(read, conf);
        assert!(!read.flag("sound", true));
        assert!(read.flag("missing", true));
        assert_eq!(read.all("host").collect::<Vec<_>>(), ["192.168.1.23 | Studio", "10.0.0.7:6000 | Rainer's = Mac"]);
        assert_eq!(read.get("note"), Some("twolines"));
    }

    #[test]
    fn odd_files_are_read_as_far_as_they_make_sense() {
        let conf = Conf::parse("# a comment\n\n  port=6000  \nnonsense\n = nameless\nflag = maybe\n");
        assert_eq!(conf.get("port"), Some("6000"));
        assert_eq!(conf.entries.len(), 2);
        assert!(conf.flag("flag", true) && !conf.flag("flag", false));
    }

    #[test]
    fn saving_makes_the_folder_and_replaces_the_file() {
        let folder = std::env::temp_dir().join(format!("deskbridge-conf-test-{}", std::process::id()));
        let path = folder.join("deep").join("settings.conf");
        let mut conf = Conf::default();
        conf.set("password", "abcd-efgh");
        conf.save(&path, true).unwrap();
        conf.set("password", "other");
        conf.save(&path, true).unwrap();
        assert_eq!(Conf::load(&path).get("password"), Some("other"));
        assert!(!path.with_extension("new").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        assert_eq!(Conf::load(&folder.join("missing.conf")), Conf::default());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
