use std::borrow::Cow;

use anyhow::anyhow;
use gpui_kit::{AssetSource, Result, SharedString};
use rust_embed::RustEmbed;
use yes_core::AppType;

#[derive(RustEmbed)]
#[folder = "assets"]
#[include = "icons/**/*.svg"]
struct ProviderAssets;

pub struct AppAssets;

pub const APP_LOGO: &str = "app-logo.png";

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if path == APP_LOGO {
            return Ok(Some(Cow::Borrowed(include_bytes!(
                "../../../build/icons/512x512.png"
            ))));
        }
        if let Some(asset) = ProviderAssets::get(path) {
            return Ok(Some(asset.data));
        }
        gpui_kit::assets::Assets
            .load(path)
            .map_err(|_| anyhow!("could not find asset at path \"{path}\""))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut assets = gpui_kit::assets::Assets.list(path)?;
        if APP_LOGO.starts_with(path) {
            assets.push(APP_LOGO.into());
        }
        assets.extend(
            ProviderAssets::iter()
                .filter(|asset| asset.starts_with(path))
                .map(SharedString::from),
        );
        Ok(assets)
    }
}

#[derive(Clone, Copy)]
pub enum AppIcon {
    TabPlus,
}

impl gpui_kit::component::IconNamed for AppIcon {
    fn path(self) -> SharedString {
        match self {
            Self::TabPlus => "icons/tab-plus.svg",
        }
        .into()
    }
}

#[derive(Clone, Copy)]
pub enum ProviderIcon {
    CodeBuddy,
    Claude,
    OpenCode,
    Codex,
    Antigravity,
    Cursor,
    Pi,
}

impl gpui_kit::component::IconNamed for ProviderIcon {
    fn path(self) -> SharedString {
        match self {
            Self::CodeBuddy => "icons/codebuddy.svg",
            Self::Claude => "icons/claude.svg",
            Self::OpenCode => "icons/opencode.svg",
            Self::Codex => "icons/openai.svg",
            Self::Antigravity => "icons/antigravity.svg",
            Self::Cursor => "icons/cursor.svg",
            Self::Pi => "icons/pi.svg",
        }
        .into()
    }
}

impl From<AppType> for ProviderIcon {
    fn from(value: AppType) -> Self {
        match value {
            AppType::CodeBuddy | AppType::CodeBuddyCn | AppType::WorkBuddy => Self::CodeBuddy,
            AppType::Claude => Self::Claude,
            AppType::OpenCode => Self::OpenCode,
            AppType::Codex => Self::Codex,
            AppType::Antigravity => Self::Antigravity,
            AppType::Cursor => Self::Cursor,
            AppType::Pi => Self::Pi,
        }
    }
}
