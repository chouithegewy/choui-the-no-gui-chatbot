//! Chat replies from Claude through the official Anthropic SDK.
//!
//! Credentials come from `Client::from_env()`: `ANTHROPIC_API_KEY` if set,
//! otherwise the `ant auth login` sign-in on this machine.

use std::sync::OnceLock;

use anthropic::types::beta::messages::{
    BetaContentBlock, BetaEffortLevel, BetaFallbacksParam, BetaMessageParam, BetaOutputConfig,
    BetaStopReason, MessageCreateParams,
};
use anthropic::Client;

use crate::config::Config;

/// Twitch rejects chat messages longer than this.
pub const TWITCH_MAX_CHARS: usize = 500;

/// Room for adaptive thinking plus a short reply; the system prompt keeps replies short.
const MAX_TOKENS: i64 = 16_000;

/// If Claude declines a message, the API retries it on another model.
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

/// Asks Claude for a chat reply. `Ok(None)` means Claude declined to answer.
pub async fn reply(
    client: &Client,
    model: &str,
    system: &str,
    prompt: &str,
) -> anyhow::Result<Option<String>> {
    let params = MessageCreateParams::new(model, [BetaMessageParam::user(prompt)], MAX_TOKENS)
        .system(system)
        .output_config(BetaOutputConfig::new().effort(BetaEffortLevel::Low))
        .add_beta(FALLBACK_BETA)
        .fallbacks(BetaFallbacksParam::Default);
    let message = client.beta().messages().create(params).await?;

    if message.stop_reason == Some(BetaStopReason::Refusal) {
        return Ok(None);
    }

    // After a fallback, only the blocks after the last `fallback` block come
    // from the model that answered.
    let start = message
        .content
        .iter()
        .rposition(|block| block.kind() == "fallback")
        .map_or(0, |i| i + 1);
    let text: String = message.content[start..]
        .iter()
        .filter_map(|block| match block {
            BetaContentBlock::Text(block) => Some(block.text.as_str()),
            _ => None,
        })
        .collect();
    let text = text.trim();
    if text.is_empty() {
        anyhow::bail!("Claude sent an empty reply");
    }
    Ok(Some(text.chars().take(TWITCH_MAX_CHARS).collect()))
}

/// The reply path used by the bot: one shared client, refusals become errors
/// (so the bot stays quiet and the terminal shows why).
pub async fn ask_claude(prompt: &str, system: &str, config: &Config) -> anyhow::Result<String> {
    match reply(shared_client()?, &config.claude_model, system, prompt).await? {
        Some(text) => Ok(text),
        None => anyhow::bail!("Claude declined to answer"),
    }
}

fn shared_client() -> anyhow::Result<&'static Client> {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = Client::from_env()?;
    Ok(CLIENT.get_or_init(|| client))
}

#[cfg(test)]
mod tests {
    use super::*;
    use anthropic::transport::mock::MockHttpClient;
    use anthropic::types::beta::messages::{BetaMessage, BetaStopReason};

    async fn ask(api: &MockHttpClient) -> Option<String> {
        reply(&api.client(), "claude-opus-5-5", "be a weasel", "User amy: hi")
            .await
            .expect("reply")
    }

    #[tokio::test]
    async fn returns_reply_text() {
        let api = MockHttpClient::new();
        api.push_message(BetaMessage::mock("Hi chat!"));
        assert_eq!(ask(&api).await.as_deref(), Some("Hi chat!"));
    }

    #[tokio::test]
    async fn refusal_returns_none() {
        let api = MockHttpClient::new();
        let mut refused = BetaMessage::mock("I can't help with that.");
        refused.stop_reason = Some(BetaStopReason::Refusal);
        api.push_message(refused);
        assert_eq!(ask(&api).await, None);
    }

    #[tokio::test]
    async fn long_reply_cut_to_500_chars() {
        let api = MockHttpClient::new();
        api.push_message(BetaMessage::mock("é".repeat(900)));
        assert_eq!(ask(&api).await.unwrap().chars().count(), 500);
    }

    #[tokio::test]
    async fn empty_reply_is_an_error() {
        let api = MockHttpClient::new();
        api.push_message(BetaMessage::mock("  "));
        let result = reply(&api.client(), "claude-opus-5-5", "sys", "User amy: hi").await;
        assert!(result.is_err(), "{result:?}");
    }

    #[tokio::test]
    async fn request_uses_chat_settings() {
        let api = MockHttpClient::new();
        api.push_message(BetaMessage::mock("ok"));
        ask(&api).await;
        let request = api.last_request();
        let body = request.json();
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["max_tokens"], 16000);
        assert_eq!(body["output_config"]["effort"], "low");
        assert_eq!(body["fallbacks"], "default");
        assert!(body["system"].to_string().contains("be a weasel"), "{}", body["system"]);
        assert!(body["messages"][0].to_string().contains("User amy: hi"));
        let betas = request.header("anthropic-beta").unwrap_or_default();
        assert!(betas.contains("server-side-fallback-2026-07-01"), "{betas}");
    }

    #[tokio::test]
    #[ignore = "calls the real Claude API (billed); run with --ignored"]
    async fn live_claude_reply() {
        let client = Client::from_env().expect("Claude credentials (ant auth login or ANTHROPIC_API_KEY)");
        let text = reply(
            &client,
            "claude-opus-5-5",
            "You are a cheerful Twitch chat bot. Reply in one short sentence.",
            "User amy: hi chat!",
        )
        .await
        .expect("live reply");
        println!("live reply: {text:?}");
        assert!(text.is_some_and(|t| !t.is_empty() && t.chars().count() <= TWITCH_MAX_CHARS));
    }
}
