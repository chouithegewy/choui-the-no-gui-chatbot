//! Commands the streamer types into the terminal's input box. They act on the
//! channel and are not sent to chat.

#[derive(Debug, PartialEq, Eq)]
pub enum Command {
    SetTitle(String),
    SetGame(String),
    /// A command without its text: how to use it.
    Usage(&'static str),
    Help,
}

/// What `/help` shows, one chat line each.
pub const HELP: &[&str] = &[
    "You, in this input box:",
    "  /title <new title>  change the stream title",
    "  /game <category>    change the stream category",
    "  /help               show this list",
    "Viewers, in chat:",
    "  !ping [message]     get your attention",
    "  !bot <message>      talk to the bot",
    "Keys: F1 test join, F2 test ping, Ctrl+L redraw, Ctrl+P emote image mode, Esc quit",
];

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
            "/help" | "/commands" => Some(Self::Help),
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
    fn help_can_be_asked_for_by_either_name() {
        for input in ["/help", "/commands", " /HELP "] {
            assert_eq!(Command::parse(input), Some(Command::Help), "{input}");
        }
    }

    #[test]
    fn every_command_in_the_help_works() {
        let listed: Vec<_> = HELP
            .iter()
            .filter_map(|line| line.split_whitespace().next())
            .filter(|word| word.starts_with('/'))
            .collect();
        assert_eq!(listed, ["/title", "/game", "/help"]);
        for command in listed {
            assert!(Command::parse(command).is_some(), "{command}");
        }
    }

    #[test]
    fn other_text_is_chat() {
        for input in ["hello", "use /title to rename", "/titles are hard", "/me waves", "title x", ""] {
            assert_eq!(Command::parse(input), None, "{input}");
        }
    }
}
