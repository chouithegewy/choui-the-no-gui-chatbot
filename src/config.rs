use anyhow::{Context, Result};
use std::env;
use std::sync::{Arc, RwLock};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlmProvider {
    Gemini,
    Ollama,
    Claude,
}

impl LlmProvider {
    /// Reads `LLM_PROVIDER`: `claude`/`anthropic`, `ollama`, anything else Gemini.
    pub fn from_setting(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "claude" | "anthropic" => Self::Claude,
            "ollama" => Self::Ollama,
            _ => Self::Gemini, // the default
        }
    }
}

/// Reads an on/off setting. On unless set to off, 0, false or no.
pub fn is_on(value: Option<&str>) -> bool {
    !matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("off" | "0" | "false" | "no")
    )
}

/// The Twitch access token. Clones share one value, so a renewed token reaches
/// every task that holds a copy of the config.
#[derive(Clone, Debug, Default)]
pub struct SharedToken(Arc<RwLock<Option<String>>>);

impl SharedToken {
    pub fn get(&self) -> Result<String> {
        let token = self.0.read().unwrap_or_else(|e| e.into_inner());
        token.clone().context("Token not set")
    }

    pub fn set(&self, token: String) {
        *self.0.write().unwrap_or_else(|e| e.into_inner()) = Some(token);
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub bot_user_id: String,
    pub channel_user_id: Option<String>,
    pub channel_name: Option<String>,

    pub client_id: String,
    /// Twitch needs it to renew logins, unless the app is registered as "Public".
    pub client_secret: Option<String>,
    // Access token is populated at runtime
    pub oauth_token: SharedToken,

    pub llm_provider: LlmProvider,
    pub gemini_api_key: Option<String>,
    pub gemini_model: String,
    pub ollama_model: String,
    pub ollama_host: String,
    pub claude_model: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let llm_provider = LlmProvider::from_setting(&env::var("LLM_PROVIDER").unwrap_or_default());

        Ok(Self {
            bot_user_id: env::var("BOT_USER_ID").context("BOT_USER_ID not set")?,
            channel_user_id: env::var("CHANNEL_USER_ID").ok(),
            channel_name: env::var("CHANNEL_NAME").ok(),
            client_id: env::var("CLIENT_ID").context("CLIENT_ID not set")?,
            client_secret: env::var("CLIENT_SECRET")
                .map(|s| s.trim().to_string())
                .ok()
                .filter(|s| !s.is_empty()),
            oauth_token: SharedToken::default(),
            llm_provider,
            gemini_api_key: env::var("GEMINI_API_KEY").ok(),
            gemini_model: env::var("GEMINI_MODEL")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "gemini-2.0-flash".to_string()),
            ollama_model: env::var("OLLAMA_MODEL")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "llama3.2:1b".to_string()),
            ollama_host: env::var("OLLAMA_HOST")
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "http://localhost:11434".to_string()),
            claude_model: env::var("CLAUDE_MODEL")
                .map(|s| s.trim().to_string())
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "claude-opus-5-5".to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_parsing() {
        assert_eq!(LlmProvider::from_setting("claude"), LlmProvider::Claude);
        assert_eq!(LlmProvider::from_setting(" Anthropic "), LlmProvider::Claude);
        assert_eq!(LlmProvider::from_setting("OLLAMA"), LlmProvider::Ollama);
        assert_eq!(LlmProvider::from_setting(""), LlmProvider::Gemini);
        assert_eq!(LlmProvider::from_setting("gemini"), LlmProvider::Gemini);
    }
}
