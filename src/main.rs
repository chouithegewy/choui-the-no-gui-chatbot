use anyhow::Result;
use crossterm::{
    event::{self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use dotenv::dotenv;

use futures_util::StreamExt;
use ratatui::{backend::CrosstermBackend, Terminal};

use std::fs;
use tokio::sync::mpsc;
use tui_input::backend::crossterm::EventHandler;

use choui_the_no_gui_chatbot::{
    ai::ask_ai,
    command::{Command, HELP},
    config::{is_on, Config},
    overlay::run_overlay,
    overlay_model::{
        is_overlay_event, overlay_enabled, supervise_overlay, OverlayPosition,
        OVERLAY_MAX_RESTARTS,
    },
    state::{App, AppEvent, Greeter},
    ping::{self, PingGate, Verdict},
    twitch::{
        authenticate_via_device_flow, ban_user, check_login, get_user_id, get_user_login, load_token_cache,
        refresh_token, save_token_cache, send_chat_message, set_game, set_title, LoginStatus,
    },
    ui::{default_image_protocol, ui},
    ws::{run_eventsub, run_irc},
};

mod audio;

fn main() -> Result<()> {
    dotenv().ok();

    // Chat and join events for the overlay.
    let (tx, _rx) = tokio::sync::broadcast::channel(100);
    // Everything the terminal UI shows. Created here so the overlay can report
    // its status into it.
    let (ui_tx, ui_rx) = mpsc::unbounded_channel();

    if overlay_enabled(std::env::var("OVERLAY").ok().as_deref()) {
        start_overlay(tx.clone(), ui_tx.clone());
    }

    // The bot and terminal UI own the main thread: when they finish (Esc,
    // Ctrl+C or an error), the process exits and takes the overlay with it.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(run_bot(tx, ui_tx, ui_rx))
}

/// Seconds between overlay restarts.
const OVERLAY_RESTART_DELAY: std::time::Duration = std::time::Duration::from_secs(5);

/// Starts the overlay on its own thread and restarts it if it stops. Problems
/// go to the terminal UI's chat box; nothing here stops chat.
fn start_overlay(
    events: tokio::sync::broadcast::Sender<AppEvent>,
    ui: mpsc::UnboundedSender<AppEvent>,
) {
    // Startup problems are printed too: this runs before the terminal UI opens.
    let report = |message: String| {
        eprintln!("{message}");
        let _ = ui.send(AppEvent::Error(message));
    };

    let position =
        OverlayPosition::from_setting(std::env::var("OVERLAY_POSITION").ok().as_deref())
            .unwrap_or_else(|msg| {
                report(format!("Overlay: {msg}, using top-right"));
                OverlayPosition::TopRight
            });

    if ["WAYLAND_DISPLAY", "DISPLAY"].iter().all(|v| std::env::var_os(v).is_none()) {
        report("Overlay disabled: not a graphical session".to_string());
        return;
    }

    let thread_ui = ui.clone();
    let spawned = std::thread::Builder::new()
        .name("overlay".into())
        .spawn(move || {
            supervise_overlay(
                || run_overlay_once(&events, position),
                |event| {
                    let _ = thread_ui.send(event);
                },
                || std::thread::sleep(OVERLAY_RESTART_DELAY),
                OVERLAY_MAX_RESTARTS,
            );
        });
    if let Err(e) = spawned {
        report(format!("Overlay disabled: {e}"));
    }
}

/// Runs the overlay until it closes. A panic in the drawing libraries
/// becomes an error with its message.
fn run_overlay_once(
    events: &tokio::sync::broadcast::Sender<AppEvent>,
    position: OverlayPosition,
) -> std::result::Result<(), String> {
    let rx = events.subscribe();
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_overlay(rx, position))) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(payload) => Err(payload
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "the overlay crashed".to_string())),
    }
}

/// Runs a command from the input box. The result goes to the chat box.
async fn run_command(command: Command, config: &Config) -> Vec<AppEvent> {
    let result = match command {
        Command::Help => return HELP.iter().map(|line| AppEvent::Info(line.to_string())).collect(),
        Command::SetTitle(title) => match set_title(&title, config).await {
            Ok(()) => AppEvent::Info(format!("Stream title is now: {title}")),
            Err(e) => AppEvent::Error(format!("Title not changed: {e:#}")),
        },
        Command::SetGame(name) => match set_game(&name, config).await {
            Ok(game) => AppEvent::Info(format!("Stream category is now: {game}")),
            Err(e) => AppEvent::Error(format!("Category not changed: {e:#}")),
        },
        Command::Usage(usage) => AppEvent::Info(format!("Usage: {usage}")),
    };
    vec![result]
}

async fn run_bot(
    broadcast_tx: tokio::sync::broadcast::Sender<AppEvent>,
    tx: mpsc::UnboundedSender<AppEvent>,
    mut rx: mpsc::UnboundedReceiver<AppEvent>,
) -> Result<()> {
    // env_logger::init(); // Disable logger output to stdout to avoid breaking TUI

    println!("Twitch EventSub Chat Bot (Rust) starting...");

    let mut config = Config::from_env()?;

    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open("debug.log")
    {
        use std::io::Write;
        let key_status = if config.gemini_api_key.is_some() {
            "Present"
        } else {
            "MISSING"
        };
        writeln!(
            file,
            "Startup Config Check: GEMINI_API_KEY is {}",
            key_status
        )
        .unwrap_or(());
        writeln!(
            file,
            "Startup Config Check: GEMINI_MODEL is '{}'",
            config.gemini_model
        )
        .unwrap_or(());

        // Also check raw env var just in case parsing failed silently
        let raw_env =
            std::env::var("GEMINI_API_KEY").unwrap_or_else(|_| "Not found in env".to_string());
        writeln!(
            file,
            "Raw Env Check: GEMINI_API_KEY is '{}'",
            if raw_env.len() > 5 {
                "Set (masked)"
            } else {
                &raw_env
            }
        )
        .unwrap_or(());
    }

    let client = reqwest::Client::new();

    // Authenticate (Device Flow or Cache)
    println!("Authenticating...");
    let token = 'auth: {
        if let Ok(cached) = load_token_cache() {
            println!("Found cached token. Validating...");
            let mut status = check_login(&client, &cached.access_token)
                .await
                .unwrap_or(LoginStatus::Expired);
            if status == LoginStatus::Good {
                println!("Token is valid!");
                break 'auth cached.access_token;
            }

            if status == LoginStatus::Expired {
                println!("Token expired or invalid.");
                if let Some(rt) = cached.refresh_token {
                    println!("Attempting refresh...");
                    if let Ok(new_token) = refresh_token(&client, &config, &rt).await {
                        println!("Refresh successful!");
                        let _ = save_token_cache(&new_token);
                        // A renewed login has only the permissions of the old one.
                        status = check_login(&client, &new_token.access_token)
                            .await
                            .unwrap_or(LoginStatus::Good);
                        if status != LoginStatus::MissingPermissions {
                            break 'auth new_token.access_token;
                        }
                    } else {
                        println!("Refresh failed.");
                    }
                }
            }
            if status == LoginStatus::MissingPermissions {
                println!("Choui needs new permissions: seeing who joins, banning people who post links,");
                println!("and changing the stream title and category.");
                println!("Please log in once more, with the bot's account.");
            }
        }

        println!("Starting Device Authorization Flow...");
        let token_resp = authenticate_via_device_flow(&client, &config).await?;
        token_resp.access_token
    };
    config.oauth_token.set(token);
    println!("Authentication successful!");

    // Resolve bot_user_id if it's not a numeric ID
    if config.bot_user_id.chars().any(|c| !c.is_numeric()) {
        println!(
            "Detected username for BOT_USER_ID: {}. Resolving to ID...",
            config.bot_user_id
        );
        let id = get_user_id(&client, &config, &config.bot_user_id).await?;
        println!("Resolved Bot ID: {}", id);
        config.bot_user_id = id;
    }

    // Resolve channel_user_id if missing
    if config.channel_user_id.is_none() {
        if let Some(name) = &config.channel_name {
            println!("Resolving ID for channel: {}", name);
            let id = get_user_id(&client, &config, name).await?;
            println!("Resolved ID: {}", id);
            config.channel_user_id = Some(id);
        } else {
            // Panic or error if neither is set, but Config::from_env might handle it differently?
            // Actually Config::from_env just loads vars.
            // Let's rely on logic.
            anyhow::bail!("Neither CHANNEL_USER_ID nor CHANNEL_NAME is set");
        }
    }

    // Ensure we have channel_name (needed for IRC)
    if config.channel_name.is_none() {
        if let Some(id) = &config.channel_user_id {
            println!("Resolving Name for channel ID: {}", id);
            let name = get_user_login(&client, &config, id).await?;
            println!("Resolved Name: {}", name);
            config.channel_name = Some(name);
        }
    }

    // Fetch bot login name
    println!("Resolving Bot Login...");
    let bot_login = get_user_login(&client, &config, &config.bot_user_id).await?;
    println!("Bot Login: {}", bot_login);

    println!("Starting UI...");
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // --- TUI Setup ---
    enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen, EnableMouseCapture)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(config.clone(), bot_login);

    // Use automatic detection for font size; the image mode depends on the terminal
    let mut picker = ratatui_image::picker::Picker::from_termios()
        .unwrap_or(ratatui_image::picker::Picker::new((8, 12)));
    picker.protocol_type = default_image_protocol(
        std::env::var("TMUX").ok().as_deref(),
        std::env::var("TERM").ok().as_deref(),
    );
    app.protocol_name = format!("{:?}", picker.protocol_type);
    app.picker = Some(picker.clone());

    // Fetch Global Emotes (Async in background, but updating state needs care)
    // For simplicity, let's fetch BEFORE event loop or in separate task that sends Event?
    // Let's do it before TUI starts to keep it simple for now, or use channel?
    // Better: Helper function to populate App.
    // Fetching 300 emotes will be SLOW sequentially.
    // Let's try to fetch just the GLOBAL ones first.

    println!("Fetching Global Emotes...");
    let client_clone = client.clone();
    let config_clone = config.clone();

    // We can't easily wait here because TUI isn't up, but we want status.
    // Let's spawn a task to load them and send AppEvent::EmotesLoaded?
    // Implementation:
    // 1. Fetch map
    // 2. Filter map for EMOJIS list (so we only download what we need)
    // 3. Download images
    // 4. Decode
    // 5. Send to main thread

    // Since AppEvent doesn't carry images easily (Protocol is not Send/Sync sometimes?),
    // Actually Protocol IS Send.
    // But `dyn Protocol`...
    // Let's simplify: Just load for "Kappa" and "PogChamp" first to verify.
    // Or try to load all in background.

    // Let's spawn the loader.

    let tx_loader = tx.clone();
    tokio::spawn(async move {
        use choui_the_no_gui_chatbot::state::EMOJIS;
        use choui_the_no_gui_chatbot::twitch::{download_emote, get_global_emotes};

        match get_global_emotes(&client_clone, &config_clone).await {
            Ok(map) => {
                let _ = tx_loader.send(AppEvent::Info("Global emote map fetched.".into()));
                // Ensure assets directory exists
                let _ = fs::create_dir_all("assets/emotes");

                for &name in EMOJIS {
                    let file_path = format!("assets/emotes/{}.png", name);
                    let path = std::path::Path::new(&file_path);

                    let img_data = if path.exists() {
                        // Load from file
                        fs::read(path).ok()
                    } else {
                        // Download
                        if let Some(url) = map.get(name) {
                            match download_emote(&client_clone, url).await {
                                Ok(bytes) => {
                                    // Save to file
                                    let _ = fs::write(path, &bytes);
                                    Some(bytes)
                                }
                                Err(_) => None,
                            }
                        } else {
                            None
                        }
                    };

                    if let Some(bytes) = img_data {
                        if let Ok(dyn_img) = image::load_from_memory(&bytes) {
                            let _ = tx_loader.send(AppEvent::EmoteImage(name.to_string(), dyn_img));
                        }
                    }
                }
            }
            Err(e) => {
                let _ = tx_loader.send(AppEvent::Error(format!("Failed to fetch emotes: {}", e)));
            }
        }
    });

    // Oops, I can't easily modify AppEvent without another step.
    // Let's MODIFY src/state.rs FIRST to accept Images.
    // Aborting this specific edit to fix state first.

    // Actually, I can use `write_to_file` to update AppEvent?
    // No, I should do it in `src/state.rs`.

    // Let's continue with basic TUI setup but without the loader task fully wired yet.
    // I will return to state.rs.

    // --- Broadcast Channel for Overlay ---
    // --- Broadcast Channel passed in ---

    // Start Web Server -> REMOVED

    // Both keep themselves connected and report into the chat box.
    tokio::spawn(run_eventsub(client.clone(), config.clone(), tx.clone()));
    tokio::spawn(run_irc(client.clone(), config.clone(), tx.clone()));

    let mut event_stream = crossterm::event::EventStream::new();

    // Flag to control redraws
    let mut should_render = true;
    let mut ping_gate = PingGate::default();
    let mut greeter = Greeter::new(&app.bot_login);
    let ban_links = is_on(std::env::var("BAN_LINKS").ok().as_deref());
    let mut last_ai_reply = std::time::Instant::now()
        .checked_sub(std::time::Duration::from_secs(10))
        .unwrap();

    loop {
        if should_render {
            terminal.draw(|f| ui(f, &mut app))?;
            should_render = false;
        }

        tokio::select! {
           Some(evt) = rx.recv() => {
               should_render = true;

               // Links stay out of the overlay, voice and AI too. The bot's own are fine.
               let evt = match evt {
                   AppEvent::LinkPosted { user, user_id, text }
                       if ban_links && !user.eq_ignore_ascii_case(&app.bot_login) =>
                   {
                       app.messages.push(format!("{user}: {text}"));
                       let config = app.config.clone();
                       let tx = tx.clone();
                       tokio::spawn(async move {
                           let _ = tx.send(match ban_user(&user_id, "Posted a link", &config).await {
                               Ok(()) => AppEvent::Info(format!("Banned {user} for posting a link")),
                               Err(e) => AppEvent::Error(format!("{user} posted a link but was not banned: {e:#}")),
                           });
                       });
                       continue;
                   }
                   AppEvent::LinkPosted { user, text, .. } => AppEvent::ChatMessage { user, text },
                   other => other,
               };

               // `!ping`, the puzzle and its answers stay out of the overlay, voice and AI.
               if let AppEvent::ChatMessage { user, text } = &evt {
                   let own = user.eq_ignore_ascii_case(&app.bot_login);
                   let verdict = if own && ping::is_bot_notice(text) {
                       Verdict::Handled { reply: None }
                   } else {
                       ping_gate.on_message(user, text, std::time::Instant::now())
                   };
                   let reply = match verdict {
                       Verdict::Chat => None,
                       Verdict::Handled { reply } => Some(reply),
                       Verdict::Ping { message, reply } => {
                           let _ = tx.send(AppEvent::Ping { user: user.clone(), message });
                           Some(Some(reply))
                       }
                   };
                   if let Some(reply) = reply {
                       app.messages.push(format!("{user}: {text}"));
                       if let Some(reply) = reply {
                           let config = app.config.clone();
                           let err_tx = tx.clone();
                           tokio::spawn(async move {
                               if let Err(e) = send_chat_message(&reply, &config).await {
                                   let _ = err_tx.send(AppEvent::Error(format!("Ping reply not sent: {e:#}")));
                               }
                           });
                       }
                       continue;
                   }
               }

               // Forward only what the overlay shows (not the startup emote images).
               if is_overlay_event(&evt) {
                   let _ = broadcast_tx.send(evt.clone());
               }

               match evt {
                   AppEvent::ChatMessage { user, text } => {
                       app.messages.push(format!("{}: {}", user, text));

                       // TTS: Speak the message (runs in bot thread, always plays)
                       let tts_msg = format!("{} says: {}", user, text);
                       std::thread::spawn(move || {
                           let _ = std::process::Command::new("espeak").arg(&tts_msg).spawn();
                       });

                       // Ignore own messages for AI response
                       if user.eq_ignore_ascii_case(&app.bot_login) {
                           continue;
                       }

                       let bot_name = app.config.channel_name.as_deref().unwrap_or("unknown");

                       // Logic:
                       // 1. Incognito (only reply if "hey", "hello", "intro", OR direct mention/!bot)
                       // 2. Mocking/Antagonistic (handled by AI prompt, but we just trigger)
                       // 3. Rate Limit (1s)

                       let text_lower = text.to_lowercase();
                       let is_trigger = text_lower.contains("hey") ||
                                        text_lower.contains("hello") ||
                                        text_lower.contains("hi ") || // "hi " to avoid matching "this"
                                        text_lower.contains("intro") ||
                                        text.ends_with("?") ||
                                        text_lower.starts_with("!bot");

                        if is_trigger {
                            // Check Rate Limit
                            if last_ai_reply.elapsed() >= std::time::Duration::from_secs(1) {
                                last_ai_reply = std::time::Instant::now();

                                let prompt = if text_lower.starts_with("!bot") {
                                    text.trim_start_matches("!bot ").trim()
                                } else {
                                    text.trim()
                                };

                                if !prompt.is_empty() {
                                    let config_clone = app.config.clone();
                                    // Format prompt with username for context
                                    let user_clone = user.clone();
                                    let prompt_string = format!("User {}: {}", user_clone, prompt);

                                    let err_tx = tx.clone();
                                    tokio::spawn(async move {
                                        match ask_ai(&prompt_string, &config_clone).await {
                                            Ok(reply) => {
                                                let full_reply = format!("@{} {}", user_clone, reply);
                                                if let Err(e) = send_chat_message(&full_reply, &config_clone).await {
                                        let _ = err_tx.send(AppEvent::Error(format!("Bot reply not sent: {e:#}")));
                                                }
                                            }
                                            Err(e) => {
                                                let _ = err_tx.send(AppEvent::Error(format!("AI reply failed: {e}")));
                                            }
                                        }
                                    });
                                }
                            }
                        }
                   }
                    AppEvent::UserJoined(user) => {
                        app.messages.push(format!("-> {} joined", user));
                        audio::play_sound("assets/sounds/join.mp3".to_string());

                        // TTS: Announce the join (runs in bot thread, always plays)
                        let join_msg = format!("{} has joined the chat!", user);
                        std::thread::spawn(move || {
                            let _ = std::process::Command::new("espeak").arg(&join_msg).spawn();
                        });
                        if !greeter.should_greet(&user) {
                            continue;
                        }
                        // Generate AI Greeting
                        let config_clone = app.config.clone();
                        let user_clone = user.clone();
                        let err_tx = tx.clone();
                        tokio::spawn(async move {
                            let prompt = format!("User {} just joined. Welcome them excitedly with a single short sentence. Do not ask any questions.", user_clone);
                             match ask_ai(&prompt, &config_clone).await {
                                Ok(reply) => {
                                    let full_reply = format!("@{} {}", user_clone, reply);
                                    if let Err(e) = send_chat_message(&full_reply, &config_clone).await {
                                        let _ = err_tx.send(AppEvent::Error(format!("Bot reply not sent: {e:#}")));
                                    }
                                }
                                Err(e) => {
                                    let _ = err_tx.send(AppEvent::Error(format!("AI reply failed: {e}")));
                                }
                            }
                        });
                    }
                    AppEvent::Ping { user, message } => {
                        app.messages.push(format!("🔔 PING from {user} {message}"));
                        let err_tx = tx.clone();
                        std::thread::spawn(move || {
                            if let Err(e) = audio::play_chime() {
                                let _ = err_tx.send(AppEvent::Error(format!("Ping sound failed: {e}")));
                            }
                        });
                    }
                    // Became a ban or a ChatMessage above.
                    AppEvent::LinkPosted { .. } => {}
                    AppEvent::UserLeft(user) => {
                        app.messages.push(format!("<- {} left", user));
                    }
                    AppEvent::EmoteImage(name, dyn_img) => {
                        // Create Protocol
                        if let Some(picker) = &mut app.picker {
                             if let Ok(protocol) = picker.new_protocol(dyn_img.clone(), ratatui::layout::Rect::new(0,0,3,2), ratatui_image::Resize::Fit(None)) {
                                 // Store Name, Source Image, and Protocol
                                 app.emote_images.push((name, dyn_img, protocol));
                             }
                        }
                    }
                    AppEvent::Error(msg) => {
                        app.messages.push(format!("Error: {}", msg));
                    }
                    AppEvent::Info(msg) => {
                        app.messages.push(format!("Info: {}", msg));
                    }
               }
           }
           Some(Ok(event)) = event_stream.next() => {
               match event {
                    Event::Key(key) => {
                       should_render = true;
                       if key.kind == event::KeyEventKind::Press {
                           match key.code {
                               KeyCode::Esc => {
                                   app.exit = true;
                               }
                               KeyCode::F(1) => {
                                   let _ = tx.send(AppEvent::UserJoined("TestUser".to_string()));
                                   app.messages.push("Debug: Simulated User Join".to_string());
                               }
                               KeyCode::F(2) => {
                                   let _ = tx.send(AppEvent::Ping {
                                       user: "TestUser".to_string(),
                                       message: "this is a test".to_string(),
                                   });
                               }
                               KeyCode::Char('c') | KeyCode::Char('d') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                   app.exit = true;
                               }
                               // Cycle Protocol: Ctrl+P
                               KeyCode::Char('p') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                   if let Some(current_picker) = &app.picker {
                                       let current_proto = current_picker.protocol_type;
                                       let next_proto = match current_proto {
                                           ratatui_image::picker::ProtocolType::Halfblocks => ratatui_image::picker::ProtocolType::Sixel,
                                           ratatui_image::picker::ProtocolType::Sixel => ratatui_image::picker::ProtocolType::Kitty,
                                           ratatui_image::picker::ProtocolType::Kitty => ratatui_image::picker::ProtocolType::Iterm2,
                                           ratatui_image::picker::ProtocolType::Iterm2 => ratatui_image::picker::ProtocolType::Halfblocks,
                                       };

                                       // Create new picker
                                       let mut new_picker = ratatui_image::picker::Picker::new((8, 12));
                                       new_picker.protocol_type = next_proto;
                                       app.protocol_name = format!("{:?}", next_proto);
                                       app.picker = Some(new_picker.clone());

                                       // Regenerate all protocols
                                       let mut new_list = Vec::new();
                                       for (name, dyn_img, _) in &app.emote_images {
                                           if let Ok(protocol) = new_picker.new_protocol(dyn_img.clone(), ratatui::layout::Rect::new(0,0,3,2), ratatui_image::Resize::Fit(None)) {
                                               new_list.push((name.clone(), dyn_img.clone(), protocol));
                                           }
                                       }
                                       app.emote_images = new_list;
                                   }
                               }
                               KeyCode::Enter => {
                                   let text: String = app.input.value().into();
                                   if let Some(command) = Command::parse(&text) {
                                       // Usage help leaves the text there to finish.
                                       if !matches!(command, Command::Usage(_)) {
                                           app.input.reset();
                                       }
                                       let config = app.config.clone();
                                       let tx = tx.clone();
                                       tokio::spawn(async move {
                                           for event in run_command(command, &config).await {
                                               let _ = tx.send(event);
                                           }
                                       });
                                   } else if !text.trim().is_empty() {
                                       let config_clone = app.config.clone();
                                       let text_clone = text.clone();
                                       app.messages.push(format!("Me: {}", text));
                                       app.input.reset();
                                       let err_tx = tx.clone();

                                       tokio::spawn(async move {
                                          if let Err(e) = send_chat_message(&text_clone, &config_clone).await {
                                              let _ = err_tx.send(AppEvent::Error(format!("Message not sent: {e:#}")));
                                          }
                                       });
                                   }
                               }
                               _ => {
                                   app.input.handle_event(&Event::Key(key));
                               }
                           }
                       }
                    }
                    Event::Mouse(mouse) => {
                       match mouse.kind {
                            event::MouseEventKind::Down(_) | event::MouseEventKind::Up(_) | event::MouseEventKind::Drag(_) | event::MouseEventKind::ScrollDown | event::MouseEventKind::ScrollUp => {
                                should_render = true;
                            }
                            _ => {
                                // Ignore Move events for rendering
                                should_render = false;
                            }
                       }

                       if mouse.kind == event::MouseEventKind::Down(event::MouseButton::Left) {
                            // Check if mouse is within Emoji Chunk using Stored Area
                            let area = app.emote_area;
                            if mouse.column >= area.x && mouse.column < area.x + area.width &&
                               mouse.row >= area.y && mouse.row < area.y + area.height
                            {
                                match mouse.kind {
                                    event::MouseEventKind::ScrollDown => {
                                        should_render = true; // Ensure render

                                        // Calculate max scroll
                                        let img_width = 3 + 1;
                                        // let img_height = 2; // Unused
                                        // Use area.width (which is the Block outer width, or inner? ui.rs stored chunks[1] = outer)
                                        // Wait, ui.rs stored "chunks[1]". That is the OUTER rect.
                                        // So input area needs to account for borders.
                                        let inner_width = area.width.saturating_sub(2) as usize;
                                        let inner_height = area.height.saturating_sub(2) as usize;
                                        let img_height = 2;

                                        let items_per_row = (inner_width / img_width).max(1);
                                        let total_rows = (app.emote_images.len() + items_per_row - 1) / items_per_row;
                                        let visible_rows = inner_height / img_height;

                                        let max_scroll = total_rows.saturating_sub(visible_rows);

                                        if app.emote_scroll < max_scroll {
                                            app.emote_scroll += 1;
                                        }
                                    }
                                    event::MouseEventKind::ScrollUp => {
                                        should_render = true;
                                        app.emote_scroll = app.emote_scroll.saturating_sub(1);
                                    }
                                    event::MouseEventKind::Down(event::MouseButton::Left) => {
                                        should_render = true;

                                        // Scrollbar Interaction Logic
                                        if mouse.column == area.x + area.width - 1 {
                                            // Clicked on the Scrollbar/Right Border
                                            if mouse.row == area.y {
                                                // Top Arrow
                                                app.emote_scroll = app.emote_scroll.saturating_sub(1);
                                            } else if mouse.row == area.y + area.height - 1 {
                                                // Bottom Arrow
                                                // Re-calculate max scroll to be safe
                                                let img_width = 3 + 1;
                                                let inner_width = area.width.saturating_sub(2) as usize;
                                                let inner_height = area.height.saturating_sub(2) as usize;
                                                let img_height = 2; // Fixed height for Sixels

                                                let items_per_row = (inner_width / img_width).max(1);
                                                let total_rows = (app.emote_images.len() + items_per_row - 1) / items_per_row;
                                                let visible_rows = inner_height / img_height;
                                                let max_scroll = total_rows.saturating_sub(visible_rows);

                                                if app.emote_scroll < max_scroll {
                                                    app.emote_scroll += 1;
                                                }
                                            } else {
                                                // Clicked middle of scrollbar?
                                                // Maybe implement Page Up/Down later.
                                                // For now, do nothing, just preventing Emote Click.
                                            }
                                            // RETURN EARLY to prevent falling into grid logic
                                            continue;
                                        }


                                        // Image Grid Logic (Unified for Text too for now, or split?)
                                        if !app.emote_images.is_empty() {
                                            let rel_x = mouse.column.saturating_sub(area.x);
                                            let rel_y = mouse.row.saturating_sub(area.y);
                                            // Debug
                                            // app.messages.push(format!("Click in Emote Area! Rel: {},{}", rel_x, rel_y));

                                            let img_width = 3 + 1; // 3 width + 1 spacing
                                            let img_height = 2; // 2 height

                                            let grid_row = rel_y as usize / img_height as usize;
                                            let grid_col = rel_x as usize / img_width as usize;

                                            let items_per_row = (area.width as usize / img_width as usize).max(1);

                                            let absolute_row = grid_row + app.emote_scroll;
                                            let index = absolute_row * items_per_row + grid_col;

                                            if index < app.emote_images.len() {
                                                let (name, _, _) = &app.emote_images[index];
                                                // app.messages.push(format!("Selected: {}", name));
                                                let new_val = format!("{}{}{} ", app.input.value(), if app.input.value().is_empty() { "" } else { " " }, name);
                                                app.input = app.input.with_value(new_val);
                                            }
                                        } else {
                                           // Text Mode Logic using Area
                                            let rel_x = mouse.column.saturating_sub(area.x);
                                            let rel_y = mouse.row.saturating_sub(area.y);

                                            // Reuse old text logic but with simple relative coords
                                            let width = area.width as usize;
                                            let click_x = rel_x as usize;
                                            let click_y = rel_y as usize;

                                            use choui_the_no_gui_chatbot::state::EMOJIS;
                                            let mut current_x = 0;
                                            let mut current_y = 0;

                                            for emoji in EMOJIS {
                                                 let emoji_len = emoji.chars().count();
                                                 let item_width = emoji_len + 2;

                                                 if current_x + item_width > width {
                                                     current_x = 0;
                                                     current_y += 1;
                                                 }

                                                 if current_y == click_y && click_x >= current_x && click_x < current_x + emoji_len {
                                                     let new_val = format!("{}{}", app.input.value(), emoji);
                                                     app.input = app.input.with_value(new_val);
                                                     break;
                                                 }
                                                 current_x += item_width;
                                            }
                                        }
                                    }
                                   _ => {}
                               }
                           }
                       }
                    }
                    Event::Resize(_, _) => {
                         should_render = true;
                         let _ = terminal.autoresize(); // Ensure backend knows about resize logic if needed
                    }
                    _ => {}
                }
            }
        }

        if app.exit {
            break;
        }
    }

    // Restore terminal
    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    Ok(())
}
