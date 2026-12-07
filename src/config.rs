use std::io::{self, Write};
use std::path::{Path, PathBuf};

use cosmic::cosmic_config::{self, Config, ConfigGet};
use serde::{Deserialize, Serialize};

const KEY: &str = "settings";
const DEFAULT_TEMPLATE: &str = include_str!("../resources/settings.ron");
const MAX_PRESETS: usize = 8;

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("could not locate the user config directory")]
    NoConfigDir,
    #[error(transparent)]
    Config(#[from] cosmic_config::Error),
    #[error("could not write the settings template: {0}")]
    Template(#[from] io::Error),
    #[error("default_duration_minutes must be None or Some(positive minutes)")]
    ZeroDefaultDuration,
    #[error("duration_minutes must contain between 1 and {MAX_PRESETS} presets")]
    PresetCount,
    #[error("duration_minutes values must be greater than zero")]
    ZeroPreset,
    #[error("duration_minutes must not contain duplicates")]
    DuplicatePreset,
}

/// The applet's settings file, shared by the `cosmic_config` reader and the
/// commented template written on first launch.
#[derive(Clone, Debug)]
pub struct SettingsStore {
    config: Config,
    dir: PathBuf,
}

impl SettingsStore {
    pub fn new(id: &str, version: u64) -> Result<Self, SettingsError> {
        let root = dirs::config_dir().ok_or(SettingsError::NoConfigDir)?;
        Self::with_root(id, version, &root)
    }

    fn with_root(id: &str, version: u64, root: &Path) -> Result<Self, SettingsError> {
        // `Config` validates `id`, so build it before using `id` as a path component.
        let config = Config::with_custom_path(id, version, root.to_path_buf())?;
        let dir = root.join("cosmic").join(id).join(format!("v{version}"));
        Ok(Self { config, dir })
    }

    /// Writes the commented default file unless one already exists.
    fn create_template(&self) -> Result<(), SettingsError> {
        let mut file = tempfile::NamedTempFile::new_in(&self.dir)?;
        file.write_all(DEFAULT_TEMPLATE.as_bytes())?;
        match file.persist_noclobber(self.dir.join(KEY)) {
            Ok(_) => Ok(()),
            // Another applet instance created it while we were loading.
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(err) => Err(err.error.into()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub duration_minutes: Vec<u32>,
    pub default_duration_minutes: Option<u32>,
    pub dangerous_enable_closed_lid_control: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            duration_minutes: vec![15, 30, 60],
            default_duration_minutes: None,
            dangerous_enable_closed_lid_control: false,
        }
    }
}

impl Settings {
    fn validate(&self) -> Result<(), SettingsError> {
        let presets = &self.duration_minutes;
        if self.default_duration_minutes == Some(0) {
            return Err(SettingsError::ZeroDefaultDuration);
        }
        if !(1..=MAX_PRESETS).contains(&presets.len()) {
            return Err(SettingsError::PresetCount);
        }
        if presets.contains(&0) {
            return Err(SettingsError::ZeroPreset);
        }
        if presets
            .iter()
            .enumerate()
            .any(|(index, minutes)| presets[..index].contains(minutes))
        {
            return Err(SettingsError::DuplicatePreset);
        }
        Ok(())
    }

    /// Reads and validates the settings, writing the default template first
    /// if the file does not exist yet.
    pub fn load(store: &SettingsStore) -> Result<Self, SettingsError> {
        let settings = match store.config.get_local::<Self>(KEY) {
            Ok(settings) => settings,
            Err(cosmic_config::Error::NotFound) => {
                store.create_template()?;
                // Read back whichever file won, which may be another instance's.
                store.config.get_local::<Self>(KEY)?
            }
            Err(err) => return Err(err.into()),
        };
        settings.validate()?;
        Ok(settings)
    }

    #[cfg(test)]
    pub fn save(&self, store: &SettingsStore) -> Result<(), SettingsError> {
        use cosmic_config::ConfigSet;

        self.validate()?;
        Ok(store.config.set(KEY, self)?)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier};

    static NEXT: AtomicUsize = AtomicUsize::new(0);

    /// A settings store in a unique temporary directory, removed on drop.
    pub struct TestConfig {
        pub config: SettingsStore,
        pub path: PathBuf,
        root: PathBuf,
    }

    impl TestConfig {
        pub fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "caffeine-config-{}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            let config = SettingsStore::with_root("test.caffeine", 1, &root).unwrap();
            let path = root.join("cosmic/test.caffeine/v1/settings");
            Self { config, path, root }
        }
    }

    impl Drop for TestConfig {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn missing_config_creates_editable_defaults_and_roundtrips_custom_settings() {
        let test = TestConfig::new();
        assert_eq!(Settings::load(&test.config).unwrap(), Settings::default());
        assert_eq!(
            std::fs::read_to_string(&test.path).unwrap(),
            DEFAULT_TEMPLATE
        );
        let settings = Settings {
            duration_minutes: vec![5, 25, 90, 240],
            default_duration_minutes: Some(25),
            dangerous_enable_closed_lid_control: true,
        };
        settings.save(&test.config).unwrap();
        assert_eq!(Settings::load(&test.config).unwrap(), settings);
    }

    #[test]
    fn invalid_config_is_reported_without_overwriting_user_file() {
        for contents in [
            "(duration_minutes: [0], dangerous_enable_closed_lid_control: false)",
            "(duration_minutes: [15, 15])",
            "(duration_minutes: [])",
            "(duration_minutes: [1,2,3,4,5,6,7,8,9])",
            "(duration_minutes: [-1])",
            "(duration_minutes: [25], dangerous_enable_closed_lid_control: \"yes\")",
            "(duration_mintes: [25])",
            "(default_duration_minutes: Some(0))",
            "broken RON",
        ] {
            let test = TestConfig::new();
            std::fs::write(&test.path, contents).unwrap();
            assert!(Settings::load(&test.config).is_err(), "{contents}");
            assert_eq!(std::fs::read_to_string(&test.path).unwrap(), contents);
        }
    }

    #[test]
    fn validate_names_the_rule_that_failed() {
        let with_presets = |duration_minutes: Vec<u32>| Settings {
            duration_minutes,
            ..Settings::default()
        };
        assert!(matches!(
            Settings {
                default_duration_minutes: Some(0),
                ..Settings::default()
            }
            .validate(),
            Err(SettingsError::ZeroDefaultDuration)
        ));
        assert!(matches!(
            with_presets(vec![]).validate(),
            Err(SettingsError::PresetCount)
        ));
        assert!(matches!(
            with_presets(vec![15, 0]).validate(),
            Err(SettingsError::ZeroPreset)
        ));
        assert!(matches!(
            with_presets(vec![15, 30, 15]).validate(),
            Err(SettingsError::DuplicatePreset)
        ));
    }

    #[test]
    fn omitted_fields_use_defaults() {
        let test = TestConfig::new();
        std::fs::write(&test.path, "(duration_minutes: [20, 45])").unwrap();
        let settings = Settings::load(&test.config).unwrap();
        assert_eq!(settings.duration_minutes, vec![20, 45]);
        assert!(!settings.dangerous_enable_closed_lid_control);
    }

    #[test]
    fn failed_write_is_reported() {
        let test = TestConfig::new();
        std::fs::create_dir(&test.path).unwrap();
        assert!(Settings::default().save(&test.config).is_err());
    }

    #[test]
    fn existing_values_and_comments_are_preserved_even_during_creation_race() {
        let test = TestConfig::new();
        let contents = DEFAULT_TEMPLATE
            .replace(
                "duration_minutes: [15, 30, 60]",
                "duration_minutes: [30, 60, 240]",
            )
            .replace(
                "default_duration_minutes: None",
                "default_duration_minutes: Some(30)",
            )
            .replace(
                "dangerous_enable_closed_lid_control: false",
                "dangerous_enable_closed_lid_control: true",
            );
        std::fs::write(&test.path, &contents).unwrap();
        // Another instance's file appears after this one saw it missing.
        test.config.create_template().unwrap();
        let settings = Settings::load(&test.config).unwrap();
        assert_eq!(settings.duration_minutes, vec![30, 60, 240]);
        assert_eq!(settings.default_duration_minutes, Some(30));
        assert!(settings.dangerous_enable_closed_lid_control);
        assert_eq!(std::fs::read_to_string(&test.path).unwrap(), contents);
    }

    #[test]
    fn concurrent_first_launches_read_one_complete_commented_template() {
        let test = TestConfig::new();
        let barrier = Arc::new(Barrier::new(4));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let config = test.config.clone();
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    Settings::load(&config).unwrap()
                })
            })
            .collect();
        for thread in threads {
            assert_eq!(thread.join().unwrap(), Settings::default());
        }
        assert_eq!(
            std::fs::read_to_string(&test.path).unwrap(),
            DEFAULT_TEMPLATE
        );
    }

    #[test]
    fn first_launch_write_failure_is_reported_without_replacing_existing_path() {
        let test = TestConfig::new();
        std::fs::create_dir(&test.path).unwrap();
        assert!(Settings::load(&test.config).is_err());
        assert!(test.path.is_dir());
    }
}
