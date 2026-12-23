use std::{fs, io, path::PathBuf};

use serde::{Deserialize, Serialize};

use crate::AppType;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    #[default]
    En,
    Zh,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ThemePreference {
    Light,
    Dark,
    #[default]
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ChatLayout {
    #[default]
    Left,
    Bubble,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum ContentWidth {
    Compact,
    Standard,
    Wide,
    #[default]
    Full,
}

impl ContentWidth {
    pub fn max_width_px(self) -> Option<f32> {
        match self {
            Self::Compact => Some(760.),
            Self::Standard => Some(960.),
            Self::Wide => Some(1200.),
            Self::Full => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum PreferredTerminal {
    #[default]
    Auto,
    Ghostty,
    Kitty,
    Terminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AppSettings {
    pub language: Language,
    pub theme: ThemePreference,
    pub auto_start: bool,
    pub lightweight_mode: bool,
    pub default_app: Option<AppType>,
    pub collapse_bash_blocks: bool,
    pub enable_title_marquee: bool,
    pub show_thinking_content: bool,
    pub show_export_action: bool,
    pub show_resume_action: bool,
    pub enable_timeline_switcher: bool,
    pub include_archived_opencode_sessions: bool,
    pub chat_layout: ChatLayout,
    pub content_width: ContentWidth,
    pub sidebar_collapsed: bool,
    pub preferred_terminal: PreferredTerminal,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            language: Language::En,
            theme: ThemePreference::System,
            auto_start: false,
            lightweight_mode: false,
            default_app: None,
            collapse_bash_blocks: true,
            enable_title_marquee: true,
            show_thinking_content: false,
            show_export_action: false,
            show_resume_action: false,
            enable_timeline_switcher: false,
            include_archived_opencode_sessions: false,
            chat_layout: ChatLayout::Left,
            content_width: ContentWidth::Full,
            sidebar_collapsed: false,
            preferred_terminal: PreferredTerminal::Auto,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_path() -> PathBuf {
        dirs::config_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("yes-sessions")
            .join("settings.json")
    }

    pub fn load(&self) -> AppSettings {
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, settings: &AppSettings) -> io::Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let temporary = self.path.with_extension("json.tmp");
        fs::write(&temporary, serde_json::to_vec_pretty(settings)?)?;
        fs::rename(temporary, &self.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fields_use_current_defaults() {
        let settings: AppSettings = serde_json::from_str(r#"{"language":"zh"}"#).unwrap();
        assert_eq!(settings.language, Language::Zh);
        assert!(settings.collapse_bash_blocks);
        assert!(!settings.include_archived_opencode_sessions);
        assert!(!settings.show_export_action);
        assert!(!settings.show_resume_action);
        assert!(!settings.enable_timeline_switcher);
        assert_eq!(settings.theme, ThemePreference::System);
        assert_eq!(settings.content_width, ContentWidth::Full);
    }

    #[test]
    fn session_actions_default_off_and_round_trip() {
        let defaults = AppSettings::default();
        assert!(!defaults.show_export_action);
        assert!(!defaults.show_resume_action);

        let export: AppSettings = serde_json::from_str(r#"{"showExportAction":true}"#).unwrap();
        assert!(export.show_export_action);
        assert!(!export.show_resume_action);
        let serialized = serde_json::to_value(&export).unwrap();
        assert_eq!(serialized.get("showExportAction"), Some(&true.into()));
        assert_eq!(serialized.get("showResumeAction"), Some(&false.into()));

        let resume: AppSettings = serde_json::from_str(r#"{"showResumeAction":true}"#).unwrap();
        assert!(!resume.show_export_action);
        assert!(resume.show_resume_action);
        let serialized = serde_json::to_value(&resume).unwrap();
        assert_eq!(serialized.get("showResumeAction"), Some(&true.into()));
        assert_eq!(serialized.get("showExportAction"), Some(&false.into()));
        assert_eq!(
            serialized.get("enableTimelineSwitcher"),
            Some(&false.into())
        );

        let timeline: AppSettings =
            serde_json::from_str(r#"{"enableTimelineSwitcher":true}"#).unwrap();
        assert!(timeline.enable_timeline_switcher);
        assert!(!timeline.show_export_action);
        assert_eq!(
            serde_json::to_value(&timeline)
                .unwrap()
                .get("enableTimelineSwitcher"),
            Some(&true.into())
        );
    }

    #[test]
    fn content_width_defaults_to_full() {
        assert_eq!(ContentWidth::default(), ContentWidth::Full);
        assert_eq!(AppSettings::default().content_width, ContentWidth::Full);
    }

    #[test]
    fn content_width_round_trips_all_variants() {
        for (width, serialized) in [
            (ContentWidth::Compact, "\"compact\""),
            (ContentWidth::Standard, "\"standard\""),
            (ContentWidth::Wide, "\"wide\""),
            (ContentWidth::Full, "\"full\""),
        ] {
            assert_eq!(serde_json::to_string(&width).unwrap(), serialized);
            let parsed: ContentWidth = serde_json::from_str(serialized).unwrap();
            assert_eq!(parsed, width);
            let settings: AppSettings =
                serde_json::from_str(&serde_json::json!({ "contentWidth": width }).to_string())
                    .unwrap();
            assert_eq!(settings.content_width, width);
        }
    }

    #[test]
    fn content_width_presets_map_to_pixel_caps() {
        assert_eq!(ContentWidth::Compact.max_width_px(), Some(760.));
        assert_eq!(ContentWidth::Standard.max_width_px(), Some(960.));
        assert_eq!(ContentWidth::Wide.max_width_px(), Some(1200.));
        assert_eq!(ContentWidth::Full.max_width_px(), None);
    }

    #[test]
    fn legacy_accent_is_ignored_without_resetting_other_settings() {
        let settings: AppSettings = serde_json::from_str(
            r#"{"accentColor":"purple","language":"zh","theme":"dark","collapseBashBlocks":false}"#,
        )
        .unwrap();
        assert_eq!(settings.language, Language::Zh);
        assert_eq!(settings.theme, ThemePreference::Dark);
        assert!(!settings.collapse_bash_blocks);
        assert!(
            serde_json::to_value(&settings)
                .unwrap()
                .get("accentColor")
                .is_none()
        );
    }

    #[test]
    fn native_settings_load_save_and_invalid_file_defaults() {
        let root = std::env::temp_dir().join(format!(
            "yes-settings-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = SettingsStore::new(root.join("settings.json"));
        assert_eq!(store.load().theme, ThemePreference::System);
        let settings = AppSettings {
            language: Language::Zh,
            theme: ThemePreference::Dark,
            default_app: Some(AppType::Codex),
            ..AppSettings::default()
        };
        store.save(&settings).unwrap();
        let loaded = store.load();
        assert_eq!(loaded.language, Language::Zh);
        assert_eq!(loaded.theme, ThemePreference::Dark);
        assert_eq!(loaded.default_app, Some(AppType::Codex));
        fs::write(root.join("settings.json"), "invalid json").unwrap();
        assert_eq!(store.load().theme, ThemePreference::System);
        fs::remove_dir_all(root).unwrap();
    }
}
