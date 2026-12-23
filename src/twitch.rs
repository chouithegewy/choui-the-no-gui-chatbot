use crate::config::{Config, SharedToken};
use anyhow::{bail, Context, Result};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::future::Future;
use std::io::Write;
use std::path::Path;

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
    // The device flow requested 'user:read:chat user:write:chat'.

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
    let scopes = "user:read:chat user:write:chat"; // Required scopes

    // Step 1: Request Device Code
    let params = [("client_id", config.client_id.as_str()), ("scopes", scopes)];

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
    token_url_params.insert("scopes", scopes.to_string());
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

pub async fn validate_token(client: &Client, token: &str) -> Result<bool> {
    let resp = client
        .get("https://id.twitch.tv/oauth2/validate")
        .header("Authorization", format!("OAuth {}", token))
        .send()
        .await?;
    Ok(resp.status().is_success())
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
}
