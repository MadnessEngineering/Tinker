use clap::{Parser, Subcommand};
use tracing::{debug, error, info, warn};
use std::{sync::{Arc, Mutex}, env};

// The binary links against the library rather than re-declaring its modules.
// Declaring them here as well compiled the whole crate a second time and ran
// every shared test twice, once per target. Only `tinker ctl`, a plain HTTP
// client of the API, lives in the binary alone.
mod ctl;
mod launch;

use tinker::{
    api, mcp,
    browser::{self, session::default_session_path, BrowserEngine},
    event::EventSystem,
};

#[derive(Parser, Debug)]
#[command(author, version, about = "A craftsperson's browser", long_about = None)]
struct Args {
    /// URL to load
    #[arg(short, long)]
    url: Option<String>,

    /// Run in headless mode
    #[arg(short = 'H', long)]
    headless: bool,

    /// Event broker URL
    #[arg(short, long)]
    broker_url: Option<String>,

    /// Let the broker's browser/command topic drive this browser (needs --broker-url).
    /// Anyone who can publish there can then run JavaScript in your signed-in pages. Also
    /// TINKER_MQTT_CONTROL=1
    #[arg(long, env = "TINKER_MQTT_CONTROL", value_parser = clap::builder::BoolishValueParser::new())]
    mqtt_control: bool,

    /// Number of tabs to open
    #[arg(long)]
    tabs: Option<usize>,

    /// Enable event recording
    #[arg(long)]
    record: bool,

    /// Path to save recorded events
    #[arg(long)]
    record_path: Option<String>,

    /// Path to replay events from
    #[arg(long)]
    replay: Option<String>,

    /// Speed multiplier for replay
    #[arg(long)]
    replay_speed: Option<f32>,

    /// Debug mode
    #[arg(long)]
    debug: bool,

    /// Enable API server (also TINKER_API=1; the macOS app bundle sets it)
    #[arg(long, env = "TINKER_API", value_parser = clap::builder::BoolishValueParser::new())]
    api: bool,

    /// API server port
    #[arg(long, default_value = "3003")]
    api_port: u16,

    /// Enable MCP server (Model Context Protocol over stdio)
    #[arg(long)]
    mcp: bool,

    /// Do not restore the previous session on startup
    #[arg(long)]
    no_restore_session: bool,

    /// Run as a shared display (~/.tinker/display.json): agents show its named
    /// views over MQTT. Never restores or saves tabs. Also TINKER_DISPLAY=1
    #[arg(long, env = "TINKER_DISPLAY", value_parser = clap::builder::BoolishValueParser::new())]
    display: bool,

    /// Full screen with no toolbar, for a wall monitor. Also TINKER_KIOSK=1
    #[arg(long, env = "TINKER_KIOSK", value_parser = clap::builder::BoolishValueParser::new())]
    kiosk: bool,

    /// Use a named cookie profile: its own cookies, storage and saved tabs
    /// (~/.tinker/profiles/NAME/). macOS 14+. Also TINKER_PROFILE
    #[arg(long, env = "TINKER_PROFILE", conflicts_with = "ephemeral")]
    profile: Option<String>,

    /// Start with an empty cookie jar and storage that are thrown away
    /// afterwards; tabs aren't restored or saved. macOS 14+. Also TINKER_EPHEMERAL=1
    #[arg(long, env = "TINKER_EPHEMERAL", value_parser = clap::builder::BoolishValueParser::new())]
    ephemeral: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Drive a running Tinker (one started with --api) from the command line
    Ctl(ctl::CtlArgs),
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // The program as one future is large in a debug build: boxed, it lives on
    // the heap rather than the main thread's stack (1 MB on Windows, which it
    // overflowed before any command ran).
    tokio::runtime::Builder::new_multi_thread().enable_all().build()?.block_on(Box::pin(run()))
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    // Parse first: `tinker ctl` is a plain client and must not start logging
    // (it writes to stdout) or a browser, and MCP mode speaks JSON-RPC over
    // stdout, so the subscriber has to be pointed at stderr before it writes its
    // first line. Anything on stdout that isn't a JSON-RPC message corrupts the
    // stream and the client fails to parse the response.
    let args = Args::parse();
    if let Some(Command::Ctl(ctl_args)) = args.command {
        std::process::exit(ctl::run(ctl_args).await);
    }

    // Set default debug mode if not explicitly set in environment
    if env::var("DEBUG").is_err() {
        env::set_var("DEBUG", "TRUE");
    }

    // Initialize logging with more detailed format
    let subscriber = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env()
            .add_directive("tinker=debug".parse()?)
            .add_directive("wry=debug".parse()?))
        .with_file(true)
        .with_line_number(true)
        .with_thread_ids(true)
        .with_target(true);

    // Colour codes only for a terminal: a started Tinker logs to a file
    // (`tinker ctl start`: ~/.tinker/logs).
    use std::io::IsTerminal;
    if args.mcp {
        subscriber.with_ansi(std::io::stderr().is_terminal()).with_writer(std::io::stderr).init();
    } else {
        subscriber.with_ansi(std::io::stdout().is_terminal()).init();
    }

    info!("Starting Tinker Workshop...");

    // Create broadcast channels for API server or MCP server if enabled
    // A shared display: its config, read before anything else so a bad one stops here.
    let display = if args.display {
        let path = tinker::display::default_config_path();
        let config = tinker::display::DisplayConfig::load(&path)
            .map_err(|e| format!("--display needs a valid {}: {}", path.display(), e))?;
        let broker = tinker::display::broker_url(config.broker.as_deref())
            .ok_or("--display needs a broker: \"broker\" in display.json, TINKER_BROKER, or AWSIP/AWSPORT")?;
        Some((config, broker))
    } else {
        None
    };
    browser::set_kiosk(args.kiosk);

    let (api_event_tx, api_event_rx) = if args.api || args.mcp || display.is_some() {
        let (tx, rx) = tokio::sync::broadcast::channel(1000);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    let (api_command_tx, api_command_rx) = if args.api || args.mcp || display.is_some() {
        let (tx, rx) = tokio::sync::broadcast::channel(100);
        (Some(tx), Some(rx))
    } else {
        (None, None)
    };

    // Dedicated receiver for the browser engine's command pump. Subscribing here
    // (rather than reusing api_command_rx, which is consumed by the event system)
    // gives the GUI event loop its own view of commands sent by the API/MCP servers.
    let browser_command_rx = api_command_tx.as_ref().map(|tx| tx.subscribe());

    // Initialize event system if broker URL is specified
    let events = if let Some(broker_url) = args.broker_url.as_ref() {
        let mut events = EventSystem::new(broker_url, "tinker-browser");
        
        // Set up broadcast channels for API integration
        if let (Some(event_tx), Some(command_rx)) = (api_event_tx.clone(), api_command_rx) {
            events.set_broadcast_channels(event_tx, command_rx);
        }
        
        Some(Arc::new(Mutex::new(events)))
    } else {
        None
    };

    // Get initial URL (default to about:blank if not provided)
    let url_explicitly_provided = args.url.is_some();
    // GUI runs open the control center; headless runs have nothing to show it.
    let display_home = display.as_ref().and_then(|(config, _)| config.views.get(&config.home).cloned());
    let initial_url = args.url.or(display_home).or_else(|| Some(if args.headless {
        "about:blank".to_string()
    } else {
        browser::newtab::NEWTAB_URL.to_string()
    }));

    // Create browser instance with default URL if none provided
    let mut browser = BrowserEngine::new(
        args.headless,
        events.clone(),
        initial_url.clone(),
    );

    // Connect to event system after browser is initialized
    if let Some(ref events) = events {
        if let Ok(mut events) = events.lock() {
            if let Err(e) = events.connect() {
                error!("Failed to connect to event broker: {}. Continuing without event system.", e);
            } else {
                // Subscribe to all browser events using wildcard
                if let Err(e) = events.subscribe("browser/#") {
                    error!("Failed to subscribe to events: {}. Continuing without event subscription.", e);
                } else {
                    info!("Connected to event broker and subscribed to events");
                }
            }
        }
    }

    // Whose cookies: the default jar, a named profile, or a throwaway one.
    let profile = match (args.profile.as_deref(), args.ephemeral) {
        (Some(name), _) if !browser::cookies::valid_profile_name(name) => {
            return Err(format!("--profile {:?}: use letters, digits, '-', '_' or '.'", name).into());
        }
        (Some(name), _) => {
            // A renamed jar may own the store this name hashes to; a profile
            // under that name gets one of its own (and a colour, as a jar).
            if browser::cookies::profiles_supported() {
                browser::cookies::ensure_jar(name);
            }
            Some(browser::cookies::Profile::named(name))
        }
        (None, true) => Some(browser::cookies::Profile::ephemeral()),
        (None, false) => None,
    };
    if let Some(ref profile) = profile {
        if !args.headless && !browser::cookies::profiles_supported() {
            return Err("--profile and --ephemeral need macOS 14 or later (WebKit data stores by id)".into());
        }
        info!("🍪 Cookie profile: {}", profile.label());
        api::set_profile_label(profile.label());
        browser.profile = profile.clone();
    }
    let ephemeral = browser.profile.ephemeral;

    // Restore previous session unless a URL was explicitly provided or the flag is set.
    // A profile keeps its own tabs; an ephemeral run keeps none.
    let session_path = match browser.profile.name {
        Some(ref name) => default_session_path().with_file_name("profiles").join(name).join("session.json"),
        None => default_session_path(),
    };
    if !args.no_restore_session && !url_explicitly_provided && !args.headless && display.is_none() && !ephemeral {
        if let Err(e) = browser.restore_session(&session_path) {
            error!("Failed to restore session: {}", e);
        }
    }

    // In headless mode, pre-create tabs so run_headless() sees them
    if args.headless {
        if let Some(tab_count) = args.tabs {
            for _ in 0..tab_count {
                let url = initial_url.clone().unwrap_or_else(|| "about:blank".to_string());
                if let Err(e) = browser.create_tab(&url) {
                    error!("Failed to create tab: {}", e);
                } else {
                    info!("Created new tab");
                }
            }
        }
    }

    // Start recording if enabled
    if args.record {
        if let Some(path) = args.record_path.as_deref() {
            // Generate recording name from path
            let name = std::path::Path::new(path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("recording")
                .to_string();

            // Use the initial URL
            let start_url = initial_url.clone().unwrap_or_else(|| "about:blank".to_string());

            if let Err(e) = browser.start_recording(name, start_url) {
                error!("Failed to start recording: {}", e);
            } else {
                info!("Recording will be saved to {}", path);
            }
        } else {
            return Err("--record-path is required when --record is specified".into());
        }
    }

    // Start replay if enabled
    if let Some(path) = args.replay {
        if !std::path::Path::new(&path).exists() {
            error!("Replay file not found: {}", path);
            return Err("Replay file not found".into());
        }
        browser.load_recording(&path)?;
        if let Some(speed) = args.replay_speed {
            let _ = browser.set_replay_speed(speed);
        }
        let _ = browser.start_replay();
        info!("Replaying events from {}", path);
    }

    // Start API server and/or MCP server if enabled
    // The display answers agents over MQTT and shows views through the same
    // command channel the API uses.
    if let (Some((config, broker)), Some(command_tx)) = (display.clone(), api_command_tx.as_ref()) {
        info!("📺 Display {} on {}", config.screen, broker);
        tinker::display::spawn_screen(config, broker, command_tx.clone());
    }

    let mut mcp_task = None;
    if let (Some(command_tx), Some(event_rx)) = (api_command_tx, api_event_rx) {
        // One set of MCP tools for both transports. They share the engine's
        // JS-result registry (page reads) and its own state (monitor reads);
        // both live in this process.
        let mcp_tools = mcp::McpServer::new(
            command_tx.clone(),
            browser.pending_js.clone(),
            browser.next_js_id.clone(),
        )
        .with_state(mcp::BrowserState {
            console: browser.console_monitor.clone(),
            performance: browser.performance_monitor.clone(),
            network: browser.network_monitor.clone(),
            player: browser.player.clone(),
        });

        // The API server, with MCP over streamable HTTP at /mcp.
        if args.api {
            let command_tx_clone = command_tx.clone();
            let event_rx_clone = event_rx.resubscribe();
            // Share the browser's JS-result registry so API handlers can await
            // results that the browser engine resolves from page IPC replies.
            let pending_js = browser.pending_js.clone();
            let next_js_id = browser.next_js_id.clone();
            let mcp_http = mcp_tools.clone();
            let api_port = args.api_port;
            info!("🚀 Starting API server on port {}", api_port);
            tokio::spawn(async move {
                if let Err(e) = api::start_api_server(command_tx_clone, event_rx_clone, pending_js, next_js_id, mcp_http, api_port).await {
                    error!("API server error: {}", e);
                }
            });
        }

        // MCP over stdio, for clients that launch Tinker themselves.
        if args.mcp {
            info!("🚀 Starting MCP server on stdio");
            mcp_task = Some(tokio::spawn(async move {
                if let Err(e) = mcp_tools.serve_stdio().await {
                    error!("MCP server error: {}", e);
                }
            }));
        }
    }

    // The GUI event loop never returns, so the engine saves the session itself
    // when the loop is destroyed (window close or Cmd+Q).
    if !args.headless && !args.no_restore_session && display.is_none() && !ephemeral {
        browser.session_path = Some(session_path.clone());
    }
    // Shown on the new-tab page's status panel.
    browser.api_port = args.api.then_some(args.api_port);
    browser.broker_url = args.broker_url.clone();

    browser.api_events = api_event_tx;
    browser.mqtt_control = args.mqtt_control;
    // The broker's commands reach the window's event loop through the engine's command pump,
    // which a headless run doesn't have.
    if args.mqtt_control && (args.headless || args.broker_url.is_none()) {
        warn!("--mqtt-control needs --broker-url and a window; MQTT control is off");
    }

    info!("✅ Tinker Workshop fully operational!");
    info!("🔗 API Server: http://127.0.0.1:{}", args.api_port);
    info!("🔗 WebSocket: ws://127.0.0.1:{}/ws", args.api_port);
    info!("🔗 Health Check: curl http://127.0.0.1:{}/health", args.api_port);
    info!("🔗 MCP (HTTP): http://127.0.0.1:{}/mcp", args.api_port);
    info!("🌐 Starting browser engine on main thread...");

    // Browser engine must run on main thread (platform requirement)
    // API server runs in background tokio tasks - this is correct!
    browser.run(browser_command_rx)?;

    // Reached only in headless mode (GUI event loop never returns).
    // Save then stop recording if one was active (save first — stop moves recording out of the struct).
    if args.record {
        if let Some(path) = args.record_path.as_deref() {
            if let Err(e) = browser.save_recording(path) {
                error!("Failed to save recording: {}", e);
            }
            if let Err(e) = browser.stop_recording() {
                error!("Failed to stop recording: {}", e);
            }
        }
    }

    // A headless engine is done once its page has loaded and any replay has
    // run, but an MCP client still owns the session. Serve stdio until the
    // client closes stdin; returning here would exit mid-reply and the client
    // would read EOF instead of its response.
    if let Some(mcp_task) = mcp_task {
        let _ = mcp_task.await;
    }

    info!("👋 Tinker Workshop shutting down...");
    Ok(())
}
