//! Starting Tinker from `tinker ctl`: how this machine runs it (Tinker.app
//! through `open` on a Mac, else this binary), whether one is already running
//! for a profile, and launching it detached with its log under ~/.tinker/logs.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

/// What to start.
#[derive(Debug, Clone)]
pub struct Want {
    pub port: u16,
    /// `--profile NAME`; None for the default jar.
    pub profile: Option<String>,
    /// Leave the terminal in front (macOS: `open -g`).
    pub background: bool,
    /// The bare binary even when this one lives in Tinker.app.
    pub binary: bool,
}

/// How it was started.
pub enum Started {
    /// Through Launch Services: a normal app, with its Dock icon and menu bar.
    App { bundle: PathBuf, log: PathBuf },
    /// This binary, detached; `child` tells whether it died on the way up.
    Binary { child: Child, log: PathBuf },
}

impl Started {
    pub fn log(&self) -> &Path {
        match self {
            Started::App { log, .. } | Started::Binary { log, .. } => log,
        }
    }
}

/// A Tinker window running on this machine.
#[derive(Debug, Clone, PartialEq)]
pub struct Running {
    pub pid: u32,
    /// `--profile NAME`; None for the default jar.
    pub profile: Option<String>,
    pub ephemeral: bool,
}

/// The port of an endpoint on this machine; Tinker can't be started for one
/// anywhere else.
pub fn local_port(endpoint: &str) -> Result<u16, String> {
    let url = url::Url::parse(endpoint).map_err(|e| format!("bad endpoint {}: {}", endpoint, e))?;
    match url.host_str() {
        Some("127.0.0.1") | Some("localhost") | Some("[::1]") | Some("::1") => {}
        _ => return Err(format!("{} isn't this machine: start Tinker there", endpoint)),
    }
    url.port_or_known_default().ok_or_else(|| format!("{} has no port", endpoint))
}

/// The Tinker.app this binary lives in (`tinker` on PATH is a link into it).
/// None when this is a bare build (`cargo run`, target/debug/tinker): that
/// build is the one to start, not whatever is installed.
pub fn app_bundle() -> Option<PathBuf> {
    if !cfg!(target_os = "macos") {
        return None;
    }
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    bundle_of(&exe)
}

fn bundle_of(exe: &Path) -> Option<PathBuf> {
    // …/Tinker.app/Contents/MacOS/tinker
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS" && contents.file_name()? == "Contents" && bundle.extension()? == "app")
        .then(|| bundle.to_path_buf())
}

/// Where a started Tinker writes its log: ~/.tinker/logs/tinker.log, or
/// tinker-PROFILE.log.
pub fn log_path(profile: Option<&str>) -> PathBuf {
    let name = match profile {
        Some(p) => format!("tinker-{}.log", p),
        None => "tinker.log".to_string(),
    };
    tinker::browser::session::default_session_path().with_file_name("logs").join(name)
}

/// Tinker windows running now (not `tinker ctl`, not this process). Read
/// from `ps`; empty where there's none (Windows).
pub fn running() -> Vec<Running> {
    if cfg!(windows) {
        return Vec::new();
    }
    let Ok(out) = Command::new("ps").args(["-axo", "pid=,args="]).output() else {
        return Vec::new();
    };
    parse_ps(&String::from_utf8_lossy(&out.stdout), std::process::id())
}

/// `ps -axo pid=,args=` lines that are Tinker windows.
pub fn parse_ps(text: &str, me: u32) -> Vec<Running> {
    text.lines()
        .filter_map(|line| {
            let line = line.trim_start();
            let (pid, args) = line.split_once(char::is_whitespace)?;
            let pid: u32 = pid.parse().ok()?;
            let mut words = args.split_whitespace();
            let exe = words.next()?;
            let name = exe.rsplit('/').next()?;
            if pid == me || name != "tinker" {
                return None;
            }
            let rest: Vec<&str> = words.collect();
            // `tinker ctl …` is a client, not a window.
            if rest.first() == Some(&"ctl") {
                return None;
            }
            let mut profile = None;
            let mut i = 0;
            while i < rest.len() {
                if rest[i] == "--profile" {
                    profile = rest.get(i + 1).map(|p| p.to_string());
                    i += 1;
                } else if let Some(p) = rest[i].strip_prefix("--profile=") {
                    profile = Some(p.to_string());
                }
                i += 1;
            }
            Some(Running { pid, profile, ephemeral: rest.contains(&"--ephemeral") })
        })
        .collect()
}

/// The log settings a started Tinker.app takes from this shell, as `open --env` values: those
/// set and not empty, read through `var`.
pub fn forwarded_env(var: impl Fn(&str) -> Option<String>) -> Vec<String> {
    ["RUST_LOG", "TINKER_LOG_MAX_MB"]
        .into_iter()
        .filter_map(|name| var(name).filter(|value| !value.is_empty()).map(|value| format!("{name}={value}")))
        .collect()
}

/// The arguments a started Tinker gets.
pub fn tinker_args(want: &Want) -> Vec<String> {
    let mut args = vec!["--api".to_string(), "--api-port".to_string(), want.port.to_string()];
    if let Some(ref profile) = want.profile {
        args.push("--profile".to_string());
        args.push(profile.clone());
    }
    args
}

/// Start Tinker, detached: it outlives this command and the terminal.
pub fn launch(want: &Want) -> Result<Started, String> {
    // Under `cargo test`, this binary is the test harness: never start it.
    if cfg!(test) {
        return Err("not starting Tinker from a test".to_string());
    }
    let log = log_path(want.profile.as_deref());
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("couldn't create {}: {}", dir.display(), e))?;
    }
    // One run per log (capped by TINKER_LOG_MAX_MB), and the one before kept as .1.
    if log.exists() {
        let _ = std::fs::rename(&log, log.with_extension("log.1"));
    }
    let args = tinker_args(want);

    if !want.binary {
        if let Some(bundle) = app_bundle() {
            // -n: a second Tinker (another profile) is its own instance;
            // the caller has checked none runs for this one.
            let mut open = Command::new("/usr/bin/open");
            open.arg("-n");
            if want.background {
                open.arg("-g");
            }
            open.arg("--stdout").arg(&log).arg("--stderr").arg(&log);
            // Launch Services starts the app without this shell's environment, so the log
            // settings go with it. The bare binary below inherits them.
            for setting in forwarded_env(|name| std::env::var(name).ok()) {
                open.arg("--env").arg(setting);
            }
            open.arg("-a").arg(&bundle).arg("--args").args(&args);
            let out = open.output().map_err(|e| format!("couldn't run open: {}", e))?;
            if !out.status.success() {
                return Err(format!(
                    "open couldn't start {}: {}",
                    bundle.display(),
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            return Ok(Started::App { bundle, log });
        }
    }

    let exe = std::env::current_exe().map_err(|e| format!("can't find this tinker binary: {}", e))?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&log)
        .map_err(|e| format!("couldn't open {}: {}", log.display(), e))?;
    let err = file.try_clone().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command.args(&args).stdin(Stdio::null()).stdout(file).stderr(err);
    // Its own process group: Ctrl+C here, or the terminal closing, isn't
    // meant for it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    let child = command.spawn().map_err(|e| format!("couldn't start tinker: {}", e))?;
    Ok(Started::Binary { child, log })
}

/// The last `lines` lines of a log, for when a start fails.
pub fn log_tail(log: &Path, lines: usize) -> String {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

/// Launch at login (macOS): a LaunchAgent that opens Tinker.app in the
/// background. Not KeepAlive: quitting Tinker keeps it quit.
pub mod login {
    use std::path::PathBuf;

    pub const LABEL: &str = "cc.madnessinteractive.tinker.autostart";

    pub fn agent_path() -> Option<PathBuf> {
        let home = std::env::var("HOME").ok()?;
        Some(PathBuf::from(home).join("Library/LaunchAgents").join(format!("{}.plist", LABEL)))
    }

    pub fn plist(bundle: &std::path::Path) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <!-- Written by `tinker ctl autostart on`; `tinker ctl autostart off` removes it. -->
  <key>ProgramArguments</key>
  <array>
    <string>/usr/bin/open</string>
    <string>-g</string>
    <string>-a</string>
    <string>{bundle}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#,
            label = LABEL,
            bundle = xml_escape(&bundle.to_string_lossy()),
        )
    }

    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ports_only() {
        assert_eq!(local_port("http://127.0.0.1:3003").unwrap(), 3003);
        assert_eq!(local_port("http://localhost:3010/").unwrap(), 3010);
        assert_eq!(local_port("http://127.0.0.1").unwrap(), 80);
        assert!(local_port("http://192.168.1.20:3003").unwrap_err().contains("isn't this machine"));
        assert!(local_port("not a url").is_err());
    }

    #[test]
    fn finds_the_bundle_a_binary_lives_in() {
        assert_eq!(
            bundle_of(Path::new("/Applications/Tinker.app/Contents/MacOS/tinker")),
            Some(PathBuf::from("/Applications/Tinker.app"))
        );
        assert_eq!(bundle_of(Path::new("/Users/me/Tinker/target/debug/tinker")), None);
        assert_eq!(bundle_of(Path::new("/Applications/Tinker.app/Contents/Resources/tinker")), None);
    }

    #[test]
    fn reads_tinker_windows_from_ps() {
        let ps = "\
  101 /Applications/Tinker.app/Contents/MacOS/tinker
  102 /Applications/Tinker.app/Contents/MacOS/tinker --api --api-port 3010 --profile wos31
  103 /Users/me/.cargo/bin/tinker ctl status
  104 ./target/debug/tinker --ephemeral --api
  105 /usr/bin/tinkerbell --profile x
  106 /bin/zsh -c tinker
  107 /Users/me/Tinker/target/debug/tinker --profile=agent-a
";
        let found = parse_ps(ps, 104);
        assert_eq!(found, vec![
            Running { pid: 101, profile: None, ephemeral: false },
            Running { pid: 102, profile: Some("wos31".into()), ephemeral: false },
            Running { pid: 107, profile: Some("agent-a".into()), ephemeral: false },
        ]);
    }

    #[test]
    fn started_tinker_gets_api_port_and_profile() {
        let want = Want { port: 3010, profile: Some("wos31".into()), background: true, binary: false };
        assert_eq!(tinker_args(&want), vec!["--api", "--api-port", "3010", "--profile", "wos31"]);
        let default = Want { port: 3003, profile: None, background: false, binary: false };
        assert_eq!(tinker_args(&default), vec!["--api", "--api-port", "3003"]);
        assert!(log_path(Some("wos31")).ends_with("logs/tinker-wos31.log"));
    }

    #[test]
    fn the_app_gets_the_log_settings_that_are_set() {
        let shell = |name: &str| match name {
            "RUST_LOG" => Some("tinker=debug".to_string()),
            "TINKER_LOG_MAX_MB" => Some(String::new()),
            _ => Some("unrelated".to_string()),
        };
        assert_eq!(forwarded_env(shell), vec!["RUST_LOG=tinker=debug"]);
        let both = |name: &str| Some(format!("{}-value", name.len()));
        assert_eq!(forwarded_env(both), vec!["RUST_LOG=8-value", "TINKER_LOG_MAX_MB=17-value"]);
        assert!(forwarded_env(|_| None).is_empty());
    }

    #[test]
    fn login_agent_opens_the_app_in_the_background() {
        let plist = login::plist(Path::new("/Applications/Tinker.app"));
        assert!(plist.contains("<string>/Applications/Tinker.app</string>"));
        assert!(plist.contains("<string>-g</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(!plist.contains("KeepAlive"), "quitting Tinker keeps it quit");
    }
}
