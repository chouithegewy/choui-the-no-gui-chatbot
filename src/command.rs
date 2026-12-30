//! Commands the streamer types into the terminal's input box. They act on the
//! channel and are not sent to chat.

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    SetTitle(String),
    SetGame(String),
    /// A command without its text: how to use it.
    Usage(&'static str),
}

impl Command {
    /// `None` if `input` is an ordinary chat message.
    pub fn parse(input: &str) -> Option<Self> {
        let input = input.trim();
        let (name, text) = input.split_once(char::is_whitespace).unwrap_or((input, ""));
        let text = text.trim();
        match name.to_ascii_lowercase().as_str() {
            "/title" if text.is_empty() => Some(Self::Usage("/title <new stream title>")),
            "/title" => Some(Self::SetTitle(text.into())),
            "/game" if text.is_empty() => Some(Self::Usage("/game <category name>")),
            "/game" => Some(Self::SetGame(text.into())),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_and_game_take_the_rest_of_the_line() {
        assert_eq!(
            Command::parse("/title  Rust & chill: day 2 "),
            Some(Command::SetTitle("Rust & chill: day 2".into()))
        );
        assert_eq!(
            Command::parse("/GAME Just Chatting"),
            Some(Command::SetGame("Just Chatting".into()))
        );
    }

    #[test]
    fn a_command_without_text_changes_nothing() {
        for input in ["/title", "/title   ", "/game"] {
            assert!(matches!(Command::parse(input), Some(Command::Usage(_))), "{input}");
        }
    }

    #[test]
    fn other_text_is_chat() {
        for input in ["hello", "use /title to rename", "/titles are hard", "/me waves", "title x", ""] {
            assert_eq!(Command::parse(input), None, "{input}");
        }
    }
}
