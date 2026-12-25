//! `!ping`: lets viewers get the streamer's attention, once they have shown
//! they are human by answering a small word puzzle in chat.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rand::seq::IndexedRandom;
use rand::Rng;

const COMMAND: &str = "!ping";
/// Starts every message the bot sends about pings, so it can tell them apart
/// from chat when Twitch echoes them back.
const NOTICE_MARK: &str = "🏓 ";
/// How long a viewer has to answer.
const ANSWER_TIME: Duration = Duration::from_secs(30);
const MAX_TRIES: u32 = 3;
/// Wait after `MAX_TRIES` wrong answers.
const LOCKOUT: Duration = Duration::from_secs(60);
/// Wait between one viewer's pings.
const PING_COOLDOWN: Duration = Duration::from_secs(120);
/// Least time between any two accepted `!ping`s, so a crowd of accounts can't
/// flood the streamer or use up the bot's Twitch message limit.
const CHANNEL_GAP: Duration = Duration::from_secs(5);

/// Puzzle words. None reads the same, or as another word here, backwards.
const WORDS: [&str; 24] = [
    "tiger", "lemon", "cloud", "piano", "green", "happy", "river", "bread", "chair", "magic",
    "ocean", "pizza", "robot", "snake", "train", "water", "zebra", "candy", "dream", "funny",
    "ghost", "house", "jelly", "llama",
];
const PUZZLE_WORDS: usize = 4;
const ORDINALS: [&str; PUZZLE_WORDS] = ["1st", "2nd", "3rd", "4th"];

/// What to do with a chat message.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing to do with pings.
    Chat,
    /// Part of the human check. `reply` goes to chat, if there is one.
    Handled { reply: Option<String> },
    /// Alert the streamer, and send `reply` to chat. `message` may be empty.
    Ping { message: String, reply: String },
}

#[derive(Debug)]
struct Puzzle {
    answer: String,
    /// What the viewer wrote after `!ping`.
    message: String,
    expires: Instant,
    wrong: u32,
}

#[derive(Debug)]
struct Wait {
    until: Instant,
    /// Whether the viewer has been told. Said once, so it can't be used to spam.
    told: bool,
}

/// Decides which `!ping`s reach the streamer. Viewers who pass the check are
/// remembered until the bot is closed.
#[derive(Debug, Default)]
pub struct PingGate {
    puzzles: HashMap<String, Puzzle>,
    waits: HashMap<String, Wait>,
    humans: HashSet<String>,
    last_accepted: Option<Instant>,
}

impl PingGate {
    pub fn on_message(&mut self, user: &str, text: &str, now: Instant) -> Verdict {
        self.puzzles.retain(|_, puzzle| now < puzzle.expires);
        self.waits.retain(|_, wait| now < wait.until);

        match ping_message(text) {
            Some(message) => self.on_ping(user, message, now),
            None => self.on_answer(user, text, now),
        }
    }

    fn on_ping(&mut self, user: &str, message: &str, now: Instant) -> Verdict {
        if self.puzzles.contains_key(user) {
            return Verdict::Handled { reply: None };
        }
        if let Some(wait) = self.waits.get_mut(user) {
            let first_time = !std::mem::replace(&mut wait.told, true);
            let seconds = (wait.until - now).as_secs().max(1);
            return Verdict::Handled {
                reply: first_time.then(|| notice(user, &format!("you can ping again in {seconds}s"))),
            };
        }
        if self.last_accepted.is_some_and(|last| now < last + CHANNEL_GAP) {
            return Verdict::Handled { reply: None };
        }
        self.last_accepted = Some(now);

        if self.humans.contains(user) {
            return self.ping(user, message.to_string(), now);
        }
        let (question, answer) = new_puzzle();
        self.puzzles.insert(
            user.to_string(),
            Puzzle { answer, message: message.to_string(), expires: now + ANSWER_TIME, wrong: 0 },
        );
        let seconds = ANSWER_TIME.as_secs();
        Verdict::Handled {
            reply: Some(notice(user, &format!("prove you're human! Within {seconds}s, {question}"))),
        }
    }

    fn on_answer(&mut self, user: &str, text: &str, now: Instant) -> Verdict {
        // Only a lone word is a guess: people keep chatting while they think.
        let (Some(puzzle), Some(guess)) = (self.puzzles.get_mut(user), lone_word(text)) else {
            return Verdict::Chat;
        };
        if guess == puzzle.answer {
            let message = std::mem::take(&mut puzzle.message);
            self.puzzles.remove(user);
            self.humans.insert(user.to_string());
            return self.ping(user, message, now);
        }
        puzzle.wrong += 1;
        let left = MAX_TRIES - puzzle.wrong;
        let reply = if left == 0 {
            self.puzzles.remove(user);
            self.waits.insert(user.to_string(), Wait { until: now + LOCKOUT, told: true });
            format!("that's not it. You can try {COMMAND} again in {}s", LOCKOUT.as_secs())
        } else {
            format!("that's not it, tries left: {left}")
        };
        Verdict::Handled { reply: Some(notice(user, &reply)) }
    }

    fn ping(&mut self, user: &str, message: String, now: Instant) -> Verdict {
        self.waits.insert(user.to_string(), Wait { until: now + PING_COOLDOWN, told: false });
        Verdict::Ping { message, reply: notice(user, "ping sent!") }
    }

    #[cfg(test)]
    fn answer_for(&self, user: &str) -> Option<String> {
        self.puzzles.get(user).map(|puzzle| puzzle.answer.clone())
    }
}

/// Whether this is one of the bot's own messages about pings.
pub fn is_bot_notice(text: &str) -> bool {
    text.starts_with(NOTICE_MARK)
}

fn notice(user: &str, text: &str) -> String {
    format!("{NOTICE_MARK}@{user} {text}")
}

/// What follows `!ping`, or `None` if the message isn't that command.
fn ping_message(text: &str) -> Option<&str> {
    let text = text.trim();
    let (command, message) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    command.eq_ignore_ascii_case(COMMAND).then(|| message.trim())
}

/// The message's only word, in lowercase and without punctuation.
fn lone_word(text: &str) -> Option<String> {
    let mut words = text
        .split_whitespace()
        .map(|word| word.chars().filter(|c| c.is_alphanumeric()).collect::<String>())
        .filter(|word| !word.is_empty());
    let word = words.next()?;
    words.next().is_none().then(|| word.to_lowercase())
}

/// A random question and its answer.
fn new_puzzle() -> (String, String) {
    let mut rng = rand::rng();
    let words: Vec<&str> = WORDS.choose_multiple(&mut rng, PUZZLE_WORDS).copied().collect();
    let pick = rng.random_range(0..words.len());
    let question = format!("type the {} word backwards: {}", ORDINALS[pick], words.join(", "));
    (question, words[pick].chars().rev().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: Duration = Duration::from_secs(1);

    /// The bot's reply, for messages the gate kept out of normal chat.
    fn reply(verdict: Verdict) -> Option<String> {
        match verdict {
            Verdict::Handled { reply } => reply,
            other => panic!("expected Handled, got {other:?}"),
        }
    }

    /// Sends `!ping` and returns the right answer to the puzzle that comes back.
    fn ask(gate: &mut PingGate, user: &str, text: &str, now: Instant) -> String {
        assert!(reply(gate.on_message(user, text, now)).is_some(), "no puzzle was sent");
        gate.answer_for(user).expect("a puzzle is waiting")
    }

    fn is_ping(verdict: &Verdict) -> bool {
        matches!(verdict, Verdict::Ping { .. })
    }

    #[test]
    fn first_ping_gets_a_puzzle_instead_of_pinging() {
        let mut gate = PingGate::default();
        let puzzle = reply(gate.on_message("amy", "!ping", Instant::now())).expect("a puzzle");
        assert!(puzzle.contains("@amy") && puzzle.contains("backwards"), "{puzzle}");
        assert!(is_bot_notice(&puzzle));
    }

    #[test]
    fn puzzle_does_not_contain_its_answer() {
        for _ in 0..200 {
            let mut gate = PingGate::default();
            let puzzle = reply(gate.on_message("amy", "!ping", Instant::now())).unwrap();
            let answer = gate.answer_for("amy").unwrap();
            assert!(!puzzle.contains(&answer), "{puzzle} gives away {answer}");
        }
    }

    #[test]
    fn right_answer_pings_with_the_original_message() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!PING check your mic", t0);
        match gate.on_message("amy", &answer, t0 + SECOND) {
            Verdict::Ping { message, reply } => {
                assert_eq!(message, "check your mic");
                assert!(reply.contains("@amy"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn answer_ignores_case_punctuation_and_invisible_characters() {
        // Some chat apps append U+E0000 to repeated messages.
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0).to_uppercase();
        assert!(is_ping(&gate.on_message("amy", &format!(" \"{answer}\". \u{E0000}"), t0)));
    }

    #[test]
    fn someone_elses_answer_is_just_chat() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0);
        assert_eq!(gate.on_message("bob", &answer, t0), Verdict::Chat);
    }

    #[test]
    fn late_answer_is_just_chat() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0);
        assert_eq!(gate.on_message("amy", &answer, t0 + ANSWER_TIME), Verdict::Chat);
    }

    #[test]
    fn sentences_are_chat_and_do_not_use_up_tries() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0);
        for _ in 0..10 {
            assert_eq!(gate.on_message("amy", "nice play there", t0), Verdict::Chat);
        }
        assert!(is_ping(&gate.on_message("amy", &answer, t0)));
    }

    #[test]
    fn three_wrong_answers_lock_the_viewer_out_for_a_while() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0);
        for _ in 0..3 {
            assert!(reply(gate.on_message("amy", "wrong", t0)).is_some());
        }
        assert_eq!(gate.on_message("amy", &answer, t0), Verdict::Chat);
        reply(gate.on_message("amy", "!ping", t0 + 10 * SECOND));
        assert_eq!(gate.answer_for("amy"), None, "no new puzzle while locked out");
        ask(&mut gate, "amy", "!ping", t0 + LOCKOUT);
    }

    #[test]
    fn cooldown_after_a_ping_is_announced_once() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0);
        gate.on_message("amy", &answer, t0);
        let notice = reply(gate.on_message("amy", "!ping", t0 + 20 * SECOND)).expect("a notice");
        assert!(notice.contains("100"), "says how long is left: {notice}");
        assert_eq!(reply(gate.on_message("amy", "!ping", t0 + 30 * SECOND)), None);
    }

    #[test]
    fn proven_viewers_ping_again_without_a_puzzle() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0);
        gate.on_message("amy", &answer, t0);
        assert!(is_ping(&gate.on_message("amy", "!ping", t0 + PING_COOLDOWN)));
        assert!(!is_ping(&gate.on_message("amy", "!ping", t0 + PING_COOLDOWN + 10 * SECOND)));
    }

    #[test]
    fn a_crowd_of_accounts_gets_one_puzzle_every_few_seconds() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let puzzles = (0..50)
            .filter(|i| reply(gate.on_message(&format!("bot{i}"), "!ping", t0)).is_some())
            .count();
        assert_eq!(puzzles, 1);
        ask(&mut gate, "amy", "!ping", t0 + CHANNEL_GAP);
    }

    #[test]
    fn repeating_ping_keeps_the_same_puzzle() {
        let mut gate = PingGate::default();
        let t0 = Instant::now();
        let answer = ask(&mut gate, "amy", "!ping", t0);
        assert_eq!(reply(gate.on_message("amy", "!ping", t0 + 10 * SECOND)), None);
        assert_eq!(gate.answer_for("amy"), Some(answer));
    }

    #[test]
    fn other_messages_are_chat() {
        let mut gate = PingGate::default();
        for text in ["hi", "!pingpong", "what does !ping do", "!bot hi", ""] {
            assert_eq!(gate.on_message("amy", text, Instant::now()), Verdict::Chat, "{text}");
        }
    }

    #[test]
    fn ordinary_chat_is_not_a_bot_notice() {
        assert!(!is_bot_notice("@amy hello there"));
    }
}
