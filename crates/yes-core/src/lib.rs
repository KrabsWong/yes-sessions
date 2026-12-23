pub mod attachments;
pub mod claude_xml;
pub mod git;
pub mod mermaid;
pub mod model;
pub mod providers;
pub mod search;
pub mod settings;
pub mod terminal;
pub mod timeline;
pub mod usage;
pub mod workspace;

pub use model::{
    AppType, AttachmentSource, LinkedSession, MessageType, Session, SessionAttachment,
    SessionDetail, SessionMessage, SessionStats,
};
pub use providers::{ProviderRegistry, SessionProvider};
pub use settings::{
    AppSettings, ChatLayout, ContentWidth, Language, PreferredTerminal, SettingsStore,
    ThemePreference,
};
