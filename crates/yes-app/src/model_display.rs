//! Shared presentation helpers for model labels.

/// Formats a model name together with its provider when the provider is known.
pub(crate) fn model_badge_label(model: &str, provider: Option<&str>) -> String {
    let model = model.trim();
    if model.is_empty() {
        return String::new();
    }
    match provider
        .map(str::trim)
        .filter(|provider| !provider.is_empty())
    {
        Some(provider) => format!("{model} · {provider}"),
        None => model.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::model_badge_label;

    #[test]
    fn formats_model_with_optional_provider() {
        assert_eq!(model_badge_label("gpt-5", None), "gpt-5");
        assert_eq!(model_badge_label("gpt-5", Some("")), "gpt-5");
        assert_eq!(model_badge_label("gpt-5", Some("  ")), "gpt-5");
        assert_eq!(model_badge_label("gpt-5", Some("magpie")), "gpt-5 · magpie");
        assert_eq!(
            model_badge_label("gpt-5", Some(" tencent-token-plan ")),
            "gpt-5 · tencent-token-plan"
        );
    }

    #[test]
    fn blank_model_produces_an_empty_label() {
        assert_eq!(model_badge_label("", Some("magpie")), "");
        assert_eq!(model_badge_label("   ", Some("magpie")), "");
        assert_eq!(model_badge_label("", None), "");
        assert_eq!(model_badge_label("  gpt-5  ", None), "gpt-5");
    }
}
