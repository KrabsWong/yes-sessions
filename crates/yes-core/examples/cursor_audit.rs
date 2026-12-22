//! Read-only local audit: print counts, never conversation text.
use yes_core::{AppType, MessageType, ProviderRegistry};

fn main() -> anyhow::Result<()> {
    let registry = ProviderRegistry::default();
    let provider = registry
        .get(AppType::Cursor)
        .ok_or_else(|| anyhow::anyhow!("cursor provider missing"))?;
    let started = std::time::Instant::now();
    let sessions = provider.sessions()?;
    let list_time = started.elapsed();
    let mut messages = 0usize;
    let mut user_messages = 0usize;
    let mut assistant_messages = 0usize;
    let mut tool_calls = 0usize;
    let mut tool_results = 0usize;
    let mut reasoning_messages = 0usize;
    let mut usage_messages = 0usize;
    let mut attachments = 0usize;
    let mut input_tokens = 0u64;
    let mut output_tokens = 0u64;
    let mut cache_read_tokens = 0u64;
    for session in &sessions {
        let detail = provider
            .session_detail_from_summary(session)?
            .expect("listed session");
        messages += detail.messages.len();
        for message in &detail.messages {
            user_messages += usize::from(message.message_type == MessageType::User);
            assistant_messages += usize::from(message.message_type == MessageType::Assistant);
            tool_calls += usize::from(message.message_type == MessageType::ToolUse);
            tool_results += usize::from(message.message_type == MessageType::ToolResult);
            reasoning_messages += usize::from(message.reasoning_content.is_some());
            if let Some(usage) = message.usage.as_ref() {
                usage_messages += 1;
                input_tokens += usage.input_tokens.unwrap_or(0);
                output_tokens += usage.output_tokens.unwrap_or(0);
                cache_read_tokens += usage.cache_read_tokens.unwrap_or(0);
            }
            attachments += message.attachments.len();
        }
    }
    println!(
        "sessions={}, mapped_workspaces={}, messages={messages}, user={user_messages}, assistant={assistant_messages}, tool_calls={tool_calls}, tool_results={tool_results}, reasoning={reasoning_messages}, usage={usage_messages}, input={input_tokens}, output={output_tokens}, cache_read={cache_read_tokens}, attachments={attachments}, list={list_time:?}",
        sessions.len(),
        sessions
            .iter()
            .filter(|session| session.directory.is_some())
            .count(),
    );
    Ok(())
}
