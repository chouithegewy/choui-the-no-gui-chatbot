use crate::config::{Config, SharedToken};
use anyhow::{bail, Context, Result};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::future::Future;
use std::io::Write;
use std::path::Path;

const HELIX: &str = "https://api.twitch.tv/helix";
const AUTH: &str = "https://id.twitch.tv/oauth2";

/// What Choui asks permission for: reading and sending chat, seeing who joins,
/// changing the stream's title and category, and banning people who post links.
const SCOPES: &str = "user:read:chat user:write:chat chat:read channel:manage:broadcast \
                      moderator:manage:banned_users";

/// Sends a request with the current token. Twitch tokens last about four hours,
/// so on a 401 this renews the token and tries once more.
async fn send_authorized<F, Fut>(
    request: RequestBuilder,
    token: &SharedToken,
    renew: F,
) -> Result<Response>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<()>>,
{
    let retry = request.try_clone().context("Request cannot be repeated")?;
    let used = token.get()?;
    let resp = request.bearer_auth(&used).send().await?;
    if resp.status() != StatusCode::UNAUTHORIZED {
        return Ok(resp);
    }
    renew(used).await.context("Twitch login expired")?;
    Ok(retry.bearer_auth(token.get()?).send().await?)
}

/// Replaces an expired token (`stale`) with a new one, once even when several
/// tasks find out at the same time.
pub async fn renew_token(client: &Client, config: &Config, stale: String) -> Result<()> {
    static RENEWING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _guard = RENEWING.lock().await;

    if config.oauth_token.get()? != stale {
        return Ok(()); // another task renewed it while this one waited
    }
    let cached = load_token_cache()?;
    if cached.access_token != stale {
        // Another running copy of the bot renewed it.
        config.oauth_token.set(cached.access_token);
        return Ok(());
    }
    let refresh = cached
        .refresh_token
        .context("No refresh token saved, restart to log in again")?;
    let new_token = refresh_token(client, config, &refresh).await?;
    config.oauth_token.set(new_token.access_token.clone());
    save_token_cache(&new_token)
}

pub async fn send_chat_message(message: &str, config: &Config) -> Result<()> {
    // Note: To send chat, we need 'user:write:chat' scope.
    // The device flow requested it, see SCOPES.

    let broadcaster_id = config
        .channel_user_id
        .as_ref()
        .context("Channel ID not set")?;

    let client = Client::new();
    let body = json!({
        "broadcaster_id": broadcaster_id,
        "sender_id": config.bot_user_id,
        "message": message
    });

    let request = client
        .post("https://api.twitch.tv/helix/chat/messages")
        .header("Client-Id", &config.client_id)
        .json(&body);
    let resp = send_authorized(request, &config.oauth_token, |stale| {
        renew_token(&client, config, stale)
    })
    .await?;

    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await?;
        bail!("Failed to send message ({}): {}", status, text);
    }

    Ok(())
}

/// Bans a user from the channel for good, which also removes their messages.
pub async fn ban_user(user_id: &str, reason: &str, config: &Config) -> Result<()> {
    ban_user_at(HELIX, user_id, reason, config).await
}

async fn ban_user_at(api: &str, user_id: &str, reason: &str, config: &Config) -> Result<()> {
    let channel_id = config
        .channel_user_id
        .as_ref()
        .context("Channel ID not set")?;
    let client = Client::new();
    let request = client
        .post(format!("{api}/moderation/bans"))
        .query(&[("broadcaster_id", channel_id), ("moderator_id", &config.bot_user_id)])
        .header("Client-Id", &config.client_id)
        .json(&json!({ "data": { "user_id": user_id, "reason": reason } }));
    let resp = send_authorized(request, &config.oauth_token, |stale| {
        renew_token(&client, config, stale)
    })
    .await?;
    if resp.status().is_success() {
        return Ok(());
    }
    let refusal = refusal(resp).await;
    // Two links in a row: the first ban already did it.
    if refusal.contains("already banned") {
        return Ok(());
    }
    bail!("{refusal}")
}

/// Changes the stream title.
pub async fn set_title(title: &str, config: &Config) -> Result<()> {
    set_title_at(HELIX, title, config).await
}

async fn set_title_at(api: &str, title: &str, config: &Config) -> Result<()> {
    update_channel(api, json!({ "title": title }), config).await
}

/// Changes the stream category to the one called `name`. Returns its full name.
pub async fn set_game(name: &str, config: &Config) -> Result<String> {
    set_game_at(HELIX, name, config).await
}

async fn set_game_at(api: &str, name: &str, config: &Config) -> Result<String> {
    let client = Client::new();
    let request = client
        .get(format!("{api}/search/categories"))
        .query(&[("query", name), ("first", "100")])
        .header("Client-Id", &config.client_id);
    let resp = send_authorized(request, &config.oauth_token, |stale| {
        renew_token(&client, config, stale)
    })
    .await?;
    if !resp.status().is_success() {
        bail!("{}", refusal(resp).await);
    }

    let found: Categories = resp.json().await?;
    let category = pick_category(name, found.data)?;
    update_channel(api, json!({ "game_id": category.id }), config).await?;
    Ok(category.name)
}

#[derive(Debug, Deserialize)]
struct Categories {
    data: Vec<Category>,
}

#[derive(Debug, Deserialize)]
struct Category {
    id: String,
    name: String,
}

/// The category called `name`, or the only one found. Anything less clear is an
/// error with suggestions, so a live stream never lands in the wrong category.
fn pick_category(name: &str, mut found: Vec<Category>) -> Result<Category> {
    let wanted = name.to_lowercase();
    if let Some(exact) = found.iter().position(|c| c.name.to_lowercase() == wanted) {
        return Ok(found.swap_remove(exact));
    }
    if found.len() > 1 {
        let names: Vec<_> = found.iter().take(5).map(|c| c.name.as_str()).collect();
        bail!("no category is called \"{name}\". Did you mean: {}?", names.join(", "));
    }
    found.pop().with_context(|| format!("Twitch has no category like \"{name}\""))
}

async fn update_channel(api: &str, change: serde_json::Value, config: &Config) -> Result<()> {
    let channel_id = config
        .channel_user_id
        .as_ref()
        .context("Channel ID not set")?;
    if *channel_id != config.bot_user_id {
        bail!("Twitch only lets the channel's own account do this, and Choui uses a separate bot account");
    }

    let client = Client::new();
    let request = client
        .patch(format!("{api}/channels"))
        .query(&[("broadcaster_id", channel_id)])
        .header("Client-Id", &config.client_id)
        .json(&change);
    let resp = send_authorized(request, &config.oauth_token, |stale| {
        renew_token(&client, config, stale)
    })
    .await?;
    if !resp.status().is_success() {
        bail!("{}", refusal(resp).await);
    }
    Ok(())
}

/// Why Twitch refused a request: its own message if it gave one.
async fn refusal(resp: Response) -> String {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let message = serde_json::from_str::<serde_json::Value>(&body)
        .ok()
        .and_then(|json| json["message"].as_str().map(str::to_string))
        .filter(|message| !message.is_empty())
        .unwrap_or(body);
    format!("Twitch said no ({status}): {message}")
}

pub async fn get_user_id(client: &Client, config: &Config, login: &str) -> Result<String> {
    let token = config.oauth_token.get()?;

    let resp = client
        .get("https://api.twitch.tv/helix/users")
        .query(&[("login", login)])
        .header("Authorization", format!("Bearer {}", token))
        .header("Client-Id", &config.client_id)
        .send()
        .await?;

    if !resp.status().is_success() {
        let text = resp.text().await?;
        bail!("Failed to get user ID: {}", text);
    }

    let json: serde_json::Value = resp.json().await?;
    let id = json["data"][0]["id"]
        .as_str()
        .context("User not found")?
        .to_string();

    Ok(id)
}

pub async fn get_user_login(client: &Client, config: &Config, id: &str) -> Result<String> {
    let token = config.oauth_token.get()?;

    let resp = client
        .get("https://api.twitch.tv/helix/users")
        .query(&[("id", id)])
        .header("Authorization", format!("Bearer {}", token))
        .header("Client-Id", &config.client_id)
        .send()
        .await?;

    if !resp.status().is_success() {
        let text = resp.text().await?;
        bail!("Failed to get user login: {}", text);
    }

    let json: serde_json::Value = resp.json().await?;
    let login = json["data"][0]["login"]
        .as_str()
        .context("User not found")?
        .to_string();

    Ok(login)
}

#[derive(Debug, Deserialize)]
struct DeviceAuthRequest {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(rename = "expires_in")]
    _expires_in: u64,
    interval: u64,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct TokenResponse {
    pub access_token: String,
    #[serde(rename = "refresh_token")]
    pub refresh_token: Option<String>,
    #[serde(rename = "expires_in")]
    pub expires_in: Option<u64>,
}

pub async fn authenticate_via_device_flow(
    client: &Client,
    config: &Config,
) -> Result<TokenResponse> {
    // Step 1: Request Device Code
    let params = [("client_id", config.client_id.as_str()), ("scopes", SCOPES)];

    let resp = client
        .post("https://id.twitch.tv/oauth2/device")
        .form(&params)
        .send()
        .await?;

    if !resp.status().is_success() {
        bail!("Failed to initiate device flow: {}", resp.text().await?);
    }

    let auth_req: DeviceAuthRequest = resp.json().await?;

    println!("*****************************************************************");
    println!("Action Required: Please authenticate the bot.");
    println!("1. Open this URL: {}", auth_req.verification_uri);
    println!("2. Enter this code: {}", auth_req.user_code);
    println!("Waiting for authorization...");
    println!("*****************************************************************");

    // Step 2: Poll for Token
    let interval = std::time::Duration::from_secs(auth_req.interval + 1); // Respect interval
    let mut token_url_params = std::collections::HashMap::new();
    token_url_params.insert("client_id", config.client_id.clone());
    token_url_params.insert("scopes", SCOPES.to_string());
    token_url_params.insert("device_code", auth_req.device_code.clone());
    token_url_params.insert(
        "grant_type",
        "urn:ietf:params:oauth:grant-type:device_code".to_string(),
    );

    loop {
        tokio::time::sleep(interval).await;

        let token_resp = client
            .post("https://id.twitch.tv/oauth2/token")
            .form(&token_url_params)
            .send()
            .await?;

        if token_resp.status().is_success() {
            let token_data: TokenResponse = token_resp.json().await?;
            // Cache token
            save_token_cache(&token_data)?;
            return Ok(token_data);
        } else {
            let error_text = token_resp.text().await?;
            if error_text.contains("authorization_pending") {
                continue;
            } else if error_text.contains("slow_down") {
                // Creating extra delay happens automatically by loop + wait
                continue;
            }
            bail!("Token polling failed: {}", error_text);
        }
    }
}

pub fn save_token_cache(token: &TokenResponse) -> Result<()> {
    let json = serde_json::to_string(token)?;
    // Refresh tokens work once, so a half-written file would mean logging in
    // again: write a new file, then swap it in.
    let mut file = std::fs::File::create(".token_cache.json.new")?;
    file.write_all(json.as_bytes())?;
    file.sync_all()?;
    fs::rename(".token_cache.json.new", ".token_cache.json")?;
    Ok(())
}

pub fn load_token_cache() -> Result<TokenResponse> {
    if !Path::new(".token_cache.json").exists() {
        bail!("Cache file not found");
    }
    let data = fs::read_to_string(".token_cache.json")?;
    let token: TokenResponse = serde_json::from_str(&data)?;
    Ok(token)
}

/// What a saved login is good for.
#[derive(Debug, PartialEq, Eq)]
pub enum LoginStatus {
    Good,
    /// Works, but was made before Choui asked for all of `SCOPES`. Renewing it
    /// doesn't add them, only a new login does.
    MissingPermissions,
    Expired,
}

pub async fn check_login(client: &Client, token: &str) -> Result<LoginStatus> {
    check_login_at(AUTH, client, token).await
}

async fn check_login_at(auth: &str, client: &Client, token: &str) -> Result<LoginStatus> {
    let resp = client
        .get(format!("{auth}/validate"))
        .header("Authorization", format!("OAuth {}", token))
        .send()
        .await?;
    if !resp.status().is_success() {
        return Ok(LoginStatus::Expired);
    }

    let login: Login = resp.json().await?;
    let complete = SCOPES
        .split(' ')
        .all(|needed| login.scopes.iter().any(|scope| scope == needed));
    Ok(if complete { LoginStatus::Good } else { LoginStatus::MissingPermissions })
}

#[derive(Debug, Deserialize)]
struct Login {
    scopes: Vec<String>,
}

pub async fn refresh_token(
    client: &Client,
    config: &Config,
    refresh_token: &str,
) -> Result<TokenResponse> {
    let mut params = vec![
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", config.client_id.as_str()),
    ];
    if let Some(secret) = &config.client_secret {
        params.push(("client_secret", secret));
    }

    let resp = client
        .post("https://id.twitch.tv/oauth2/token")
        .form(&params)
        .send()
        .await?;

    if !resp.status().is_success() {
        let text = resp.text().await?;
        bail!("Failed to refresh token: {}", text);
    }

    let token_data: TokenResponse = resp.json().await?;
    Ok(token_data)
}

pub async fn subscribe_to_chat_messages(
    client: &Client,
    session_id: &str,
    config: &Config,
) -> Result<()> {
    let body = json!({
        "type": "channel.chat.message",
        "version": "1",
        "condition": {
            "broadcaster_user_id": config.channel_user_id,
            "user_id": config.bot_user_id
        },
        "transport": {
            "method": "websocket",
            "session_id": session_id
        }
    });

    let request = client
        .post("https://api.twitch.tv/helix/eventsub/subscriptions")
        .header("Client-Id", &config.client_id)
        .json(&body);
    let resp = send_authorized(request, &config.oauth_token, |stale| {
        renew_token(client, config, stale)
    })
    .await?;

    if resp.status() != 202 {
        let status = resp.status();
        let text = resp.text().await?;
        bail!("Subscription failed ({}): {}", status, text);
    }

    let json: serde_json::Value = resp.json().await?;
    let _sub_id = json["data"][0]["id"]
        .as_str()
        .context("No subscription id returned")?;

    Ok(())
}

#[derive(Debug, Deserialize)]
struct EmoteData {
    id: String,
    name: String,
    images: EmoteImages,
}

#[derive(Debug, Deserialize)]
struct EmoteImages {
    url_1x: String,
    url_2x: String,
    url_4x: String,
}

pub async fn get_global_emotes(
    client: &Client,
    config: &Config,
) -> Result<std::collections::HashMap<String, String>> {
    let token = config.oauth_token.get()?;

    let resp = client
        .get("https://api.twitch.tv/helix/chat/emotes/global")
        .header("Authorization", format!("Bearer {}", token))
        .header("Client-Id", &config.client_id)
        .send()
        .await?;

    if !resp.status().is_success() {
        bail!("Failed to fetch global emotes: {}", resp.status());
    }

    let json: serde_json::Value = resp.json().await?;
    let data = json["data"].as_array().context("Invalid emote format")?;

    let mut map = std::collections::HashMap::new();
    for item in data {
        if let (Some(name), Some(url)) = (item["name"].as_str(), item["images"]["url_1x"].as_str())
        {
            map.insert(name.to_string(), url.to_string());
        }
    }

    Ok(map)
}

pub async fn download_emote(client: &Client, url: &str) -> Result<Vec<u8>> {
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        bail!("Failed to download image: {}", resp.status());
    }
    let bytes = resp.bytes().await?;
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LlmProvider;
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A web server that accepts only the token "new".
    async fn server() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    if socket.read_buf(&mut request).await.unwrap_or(0) == 0 {
                        break;
                    }
                }
                let ok = String::from_utf8_lossy(&request).contains("Bearer new");
                let status = if ok { "200 OK" } else { "401 Unauthorized" };
                let reply =
                    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                let _ = socket.write_all(reply.as_bytes()).await;
            }
        });
        url
    }

    #[tokio::test]
    async fn expired_token_is_renewed_and_the_request_repeated() {
        let token = SharedToken::default();
        token.set("old".into());
        let copy = token.clone();
        let resp = send_authorized(Client::new().get(server().await), &token, |stale| {
            assert_eq!(stale, "old");
            token.set("new".into());
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(copy.get().unwrap(), "new");
    }

    #[tokio::test]
    async fn failed_renewal_is_reported() {
        let token = SharedToken::default();
        token.set("old".into());
        let result = send_authorized(Client::new().get(server().await), &token, |_| async {
            bail!("no network")
        })
        .await;
        assert!(format!("{:#}", result.unwrap_err()).contains("no network"));
    }

    /// A web server that gives `replies` in order and records the requests.
    async fn scripted_server(
        replies: &[(&'static str, &'static str)],
    ) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        let replies = replies.to_vec();
        tokio::spawn(async move {
            for (status, body) in replies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let request = loop {
                    let read = socket.read_buf(&mut bytes).await.unwrap();
                    let text = String::from_utf8_lossy(&bytes).to_string();
                    let complete = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        let length = head
                            .lines()
                            .filter_map(|line| line.split_once(": "))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .map_or(0, |(_, value)| value.parse().unwrap());
                        body.len() >= length
                    });
                    if complete || read == 0 {
                        break text;
                    }
                };
                seen.lock().unwrap().push(request);
                let reply = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        (url, requests)
    }

    /// A config whose bot account is the channel's own account.
    fn streamer_config() -> Config {
        let oauth_token = SharedToken::default();
        oauth_token.set("token".into());
        Config {
            bot_user_id: "42".into(),
            channel_user_id: Some("42".into()),
            channel_name: Some("streamer".into()),
            client_id: "client".into(),
            client_secret: None,
            oauth_token,
            llm_provider: LlmProvider::Ollama,
            gemini_api_key: None,
            gemini_model: String::new(),
            ollama_model: String::new(),
            ollama_host: String::new(),
            claude_model: String::new(),
        }
    }

    fn body_of(request: &str) -> serde_json::Value {
        serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap()
    }

    #[tokio::test]
    async fn set_title_updates_only_the_title_of_the_channel() {
        let (url, requests) = scripted_server(&[("204 No Content", "")]).await;
        set_title_at(&url, "Rust & chill", &streamer_config()).await.unwrap();
        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("PATCH /channels?broadcaster_id=42 "), "{}", requests[0]);
        assert_eq!(body_of(&requests[0]), json!({"title": "Rust & chill"}));
    }

    #[tokio::test]
    async fn a_refused_title_gives_twitchs_reason() {
        let (url, _) = scripted_server(&[(
            "400 Bad Request",
            r#"{"error":"Bad Request","status":400,"message":"Title is too long"}"#,
        )])
        .await;
        let error = set_title_at(&url, "x", &streamer_config()).await.unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("Title is too long"), "{error}");
        assert!(!error.contains('{'), "{error}");
    }

    #[tokio::test]
    async fn a_separate_bot_account_is_told_it_cannot_change_the_channel() {
        let config = Config { bot_user_id: "7".into(), ..streamer_config() };
        // Nothing listens here: it must stop before asking Twitch.
        let error = set_title_at("http://127.0.0.1:1", "x", &config).await.unwrap_err();
        assert!(error.to_string().contains("channel's own account"), "{error}");
    }

    #[tokio::test]
    async fn a_ban_is_permanent_and_works_from_a_moderator_bot() {
        let (url, requests) = scripted_server(&[("200 OK", r#"{"data":[]}"#)]).await;
        let config = Config { bot_user_id: "7".into(), ..streamer_config() };
        ban_user_at(&url, "99", "Posted a link", &config).await.unwrap();
        let requests = requests.lock().unwrap();
        let line = "POST /moderation/bans?broadcaster_id=42&moderator_id=7 ";
        assert!(requests[0].starts_with(line), "{}", requests[0]);
        // No duration: that would be a timeout.
        assert_eq!(
            body_of(&requests[0]),
            json!({"data": {"user_id": "99", "reason": "Posted a link"}})
        );
    }

    #[tokio::test]
    async fn only_an_existing_ban_counts_as_banned() {
        for (body, banned) in [
            (r#"{"status":400,"message":"The user specified in the user_id field is already banned."}"#, true),
            (r#"{"status":400,"message":"The user specified in the user_id field may not be banned."}"#, false),
        ] {
            let (url, _) = scripted_server(&[("400 Bad Request", body)]).await;
            let result = ban_user_at(&url, "99", "x", &streamer_config()).await;
            assert_eq!(result.is_ok(), banned, "{body}");
        }
    }

    const RUST_GAMES: &str = r#"{"data":[
        {"id":"1","name":"Rust Console","box_art_url":""},
        {"id":"2","name":"Rust","box_art_url":""}],"pagination":{}}"#;

    #[tokio::test]
    async fn set_game_uses_the_id_of_the_exact_name() {
        let (url, requests) =
            scripted_server(&[("200 OK", RUST_GAMES), ("204 No Content", "")]).await;
        assert_eq!(set_game_at(&url, "rust", &streamer_config()).await.unwrap(), "Rust");
        let requests = requests.lock().unwrap();
        assert!(requests[0].starts_with("GET /search/categories?query=rust&"), "{}", requests[0]);
        assert!(requests[1].starts_with("PATCH /channels?broadcaster_id=42 "), "{}", requests[1]);
        assert_eq!(body_of(&requests[1]), json!({"game_id": "2"}));
    }

    #[tokio::test]
    async fn set_game_accepts_the_only_match() {
        let only = r#"{"data":[{"id":"33214","name":"Fortnite","box_art_url":""}],"pagination":{}}"#;
        let (url, requests) = scripted_server(&[("200 OK", only), ("204 No Content", "")]).await;
        assert_eq!(set_game_at(&url, "fortn", &streamer_config()).await.unwrap(), "Fortnite");
        assert_eq!(body_of(&requests.lock().unwrap()[1]), json!({"game_id": "33214"}));
    }

    #[tokio::test]
    async fn an_unclear_game_suggests_names_and_changes_nothing() {
        let (url, requests) = scripted_server(&[("200 OK", RUST_GAMES)]).await;
        let error = set_game_at(&url, "rus", &streamer_config()).await.unwrap_err().to_string();
        assert!(error.contains("Rust Console, Rust"), "{error}");
        assert_eq!(requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_unknown_game_is_reported() {
        let (url, _) = scripted_server(&[("200 OK", r#"{"data":[],"pagination":{}}"#)]).await;
        let error = set_game_at(&url, "qqq", &streamer_config()).await.unwrap_err().to_string();
        assert!(error.contains("qqq"), "{error}");
    }

    #[tokio::test]
    async fn a_login_needs_every_permission() {
        let old = r#"{"client_id":"c","login":"l","user_id":"42","expires_in":9,
            "scopes":["channel:manage:broadcast","user:read:chat","user:write:chat"]}"#;
        let new = r#"{"client_id":"c","login":"l","user_id":"42","expires_in":9,
            "scopes":["channel:manage:broadcast","chat:read","moderator:manage:banned_users",
            "user:read:chat","user:write:chat"]}"#;
        let expired = r#"{"status":401,"message":"invalid access token"}"#;
        for (status, body, want) in [
            ("200 OK", old, LoginStatus::MissingPermissions),
            ("200 OK", new, LoginStatus::Good),
            ("401 Unauthorized", expired, LoginStatus::Expired),
        ] {
            let (url, _) = scripted_server(&[(status, body)]).await;
            assert_eq!(check_login_at(&url, &Client::new(), "token").await.unwrap(), want);
        }
    }
}
