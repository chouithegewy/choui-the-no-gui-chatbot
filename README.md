# Choui - The No-GUI Chatbot

![Choui TUI Demo](assets/demo.png)

I started streaming on Twitch and wanted a chatbot from the terminal to avoid CPU overhead from Chrome, other browsers too. So, I made this.

I made this for me but others can use it too.

**Choui** (pronounced *Chewy*) the-NOT-gui is a high-performance, fully terminal-based Twitch Chatbot written in Rust.

Built with **Ratatui** (TUI), Tokio-tungstenite (WebSocket client), and Serde (JSON serialization), Choui-the-NOT-gui is designed to be fast, efficient, and customizable.

First thing I ever vibecoded. Google Antigravity ftw. Made this in like a couple hours.

## Chat commands

- `!ping [message]`: get the streamer's attention with a chime and a highlighted line on the overlay. The first time, the bot asks a small word puzzle to check that you're human: type the answer in chat within 30 seconds. After that you can ping every 2 minutes.
- `!bot <message>`: talk to the bot.

## Automatic

- **Greetings**: the bot welcomes everyone who joins, once each until Choui is closed.
- **Link bans**: anyone who posts something that looks like a link is banned for good. The streamer and moderators are exempt. Choui shows every ban in its chat box; undo one with `/unban <name>` in Twitch chat. Set `BAN_LINKS=off` in `.env` to turn this off.

## Terminal commands

Type these in Choui's input box. They are not sent to chat, and viewers can't use them.

- `/title <new title>`: change the stream title.
- `/game <category>`: change the stream category, for example `/game Just Chatting`.
- `/help`: list all commands.

`/title` and `/game` need Choui to be logged in as the channel's own account, not a separate bot account.

F2 shows a test ping. Ctrl+L redraws the screen: use it if the emotes are blank after you reattach tmux in a new terminal window.
