//! Spots links in chat messages, for banning whoever posts them.

/// Endings that make a bare `name.ending` a link.
const ENDINGS: &[&str] = &[
    "com", "net", "org", "io", "tv", "co", "xyz", "shop", "store", "online", "site", "website",
    "app", "dev", "biz", "icu", "ru", "uk", "eu", "br", "cn", "jp",
];
/// Endings that are also words or chat slang, so a missing space ("wp.gg",
/// "ok.so") looks the same. These need a path after them, as in `discord.gg/abc`.
const ENDINGS_WITH_PATH: &[&str] = &[
    "gg", "me", "ly", "to", "be", "is", "it", "us", "am", "im", "in", "at", "so", "no", "gl", "gd",
    "cc", "ws", "la", "de", "fr", "es", "nl", "ca", "au", "ai", "live", "link", "click", "top",
    "info", "club", "fun", "pro", "win", "vip", "bio", "page", "games", "world", "life", "today",
];
/// Names of programming tools, not links.
const NOT_LINKS: &[&str] = &["asp.net", "vb.net", "ado.net", "ml.net", "socket.io"];

/// Whether `text` has something that looks like a link. A false alarm bans a
/// real viewer, so without `http://` or `www.` it needs a known ending.
/// File names such as `main.rs` are not links.
pub fn has_link(text: &str) -> bool {
    text.to_lowercase()
        .split(|c: char| c.is_whitespace() || c.is_control() || ",;|()[]<>\"".contains(c))
        .any(is_link)
}

fn is_link(word: &str) -> bool {
    if word.contains("http://") || word.contains("https://") {
        return true;
    }
    let word = word.trim_matches(|c: char| !c.is_alphanumeric());
    let (host, rest) = word.split_at(word.find(['/', '?', '#', ':']).unwrap_or(word.len()));
    let labels: Vec<&str> = host.split('.').collect();
    let valid = |label: &&str| {
        !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-')
    };
    if labels.len() < 2 || !labels.iter().all(valid) || NOT_LINKS.contains(&host) {
        return false;
    }
    let ending = labels[labels.len() - 1];
    let has_path = rest.starts_with('/') && rest.len() > 1;
    labels[0] == "www"
        || ENDINGS.contains(&ending)
        || (has_path && ENDINGS_WITH_PATH.contains(&ending))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_found() {
        for text in [
            "https://example.com/x",
            "look:HTTP://EXAMPLE.ANYTHING",
            "www.example.whatever",
            "cheap viewers at streamboo.com",
            "Streamboo.COM!",
            "(try bigfollows.shop)",
            "join discord.gg/abc123",
            "t.me/someone",
            "bit.ly/3xyz?a=b",
            "news.bbc.co.uk",
            "twitch.tv",
            "example.com:8080",
            "hi,example.com,bye",
            "\u{1}ACTION visits example.com\u{1}",
        ] {
            assert!(has_link(text), "{text}");
        }
    }

    #[test]
    fn ordinary_chat_is_not_a_link() {
        for text in [
            "hello there",
            "wp.gg everyone",
            "ok.so what now",
            "do.it",
            "wait...what",
            "wait...com",
            "v1.2.3 costs 3.50",
            "open main.rs and README.md, then run.sh",
            "src/main.rs/lib.rs",
            "I use ASP.NET and node.js",
            "and/or",
            "e.g. this, i.e. that",
            "192.168.0.1",
            "the .com bubble",
            "https is safer than http",
            "www",
            "",
        ] {
            assert!(!has_link(text), "{text}");
        }
    }
}
