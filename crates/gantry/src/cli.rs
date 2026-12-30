//! Gantry CLI commands (`run`, `init`, `doctor`, `status`, `reload`, `theme`, `toggle`, `shoot`).

use anyhow::{Context, Result, bail};
use gantry_core::config::Config;
use gantry_core::discover::{config_from_discovered, discover_system_path};
use gantry_core::ipc::{Command as IpcCommand, Reply, lamps_socket_path, socket_path};
use gantry_core::protocol::LampFrame;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

pub fn run_cli(args: &[String]) -> Result<()> {
    let sub = args.first().map(String::as_str).unwrap_or("run");
    let rest = if args.is_empty() { &[] } else { &args[1..] };
    match sub {
        "run" => launch_bar(rest),
        "init" => cmd_init(rest),
        "doctor" => cmd_doctor(),
        "status" => cmd_status(rest),
        "reload" => send_simple(IpcCommand::Reload),
        "theme" => {
            let Some(name) = rest.first() else {
                bail!(
                    "usage: gantry theme <nord|gruvbox|catppuccin|tokyo-night|rose-pine|kanagawa|paper|latte|daypress|lamproom>"
                );
            };
            send_simple(IpcCommand::SetTheme { name: name.clone() })
        }
        "ws-style" => {
            let Some(style) = rest.first() else {
                bail!("usage: gantry ws-style <tape|rail|shapes|blueprint|heat|text>");
            };
            send_simple(IpcCommand::SetWorkspaceStyle {
                style: style.clone(),
            })
        }
        "lamp-style" => {
            let Some(style) = rest.first() else {
                bail!("usage: gantry lamp-style <instruments|waybar|fresnel>");
            };
            send_simple(IpcCommand::SetLampStyle {
                style: style.clone(),
            })
        }
        "edit" => send_simple(IpcCommand::ToggleEdit),
        "push" => cmd_push(rest),
        "demo-pulse" => send_simple(IpcCommand::DemoPulse {
            id: rest.first().cloned(),
        }),
        "toggle" => send_simple(IpcCommand::ToggleVisible),
        "shoot" => {
            let Some(out) = rest.first() else {
                bail!(
                    "usage: gantry shoot <out.png> [--demo] [--theme <name>] [--form <pills|rail|island>] [--ws-style <mode>] [--lamp-style <mode>]"
                );
            };
            let mut forward = vec!["--shoot".to_owned(), out.clone()];
            forward.extend_from_slice(&rest[1..]);
            launch_bar(&forward)
        }
        "-V" | "--version" | "version" => {
            println!("gantry {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "-h" | "--help" | "help" => {
            print_help();
            Ok(())
        }
        other => bail!("unknown command '{other}'; run 'gantry --help'"),
    }
}

fn print_help() {
    println!(
        "gantry {} - GTK4 layer-shell bar for Lamproom\n\n\
         Commands:\n  \
           run [args...]       Start gantry-bar\n  \
           init [--dry-run] [--write] [--force] [--path <file>]\n                      \
                               Detect Lamproom apps and generate gantry.toml\n  \
           doctor              Check compositor, GTK4, config and installed apps\n  \
           status [--json]     Query running gantry instance\n  \
           reload              Hot-reload gantry.toml (0 ms lamp downtime)\n  \
           theme <name>        Switch palette (nord, gruvbox, catppuccin, paper, daypress, lamproom)\n  \
           ws-style <mode>     Switch workspace mode (tape, rail, shapes, blueprint, heat, text)\n  \
           lamp-style <mode>   Switch lamp style (instruments, waybar, fresnel)\n  \
           edit                Toggle live bar inspector and layout editor\n  \
           push <id> <json>    Push a frame onto lamps.sock (Day 2 push bus)\n  \
           demo-pulse [id]     Preview escalation and drain animations live\n  \
           toggle              Show or hide the bar\n  \
           shoot <out.png> ... Render headless screenshot via gantry-bar\n",
        env!("CARGO_PKG_VERSION")
    );
}

fn find_bar_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("gantry-bar");
        if sibling.exists() {
            return sibling;
        }
    }
    PathBuf::from("gantry-bar")
}

fn launch_bar(args: &[String]) -> Result<()> {
    let bin = find_bar_binary();
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = Command::new(&bin).args(args).exec();
        Err(err).with_context(|| format!("failed to exec {}", bin.display()))
    }
    #[cfg(not(unix))]
    {
        let status = Command::new(&bin)
            .args(args)
            .status()
            .with_context(|| format!("failed to start {}", bin.display()))?;
        if !status.success() {
            bail!("gantry-bar exited with {status}");
        }
        Ok(())
    }
}

fn cmd_init(args: &[String]) -> Result<()> {
    let mut dry_run = false;
    let mut write = false;
    let mut force = false;
    let mut path_override: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--dry-run" => dry_run = true,
            "--write" => write = true,
            "--force" => force = true,
            "--path" => {
                i += 1;
                let p = args.get(i).context("--path requires a file path")?;
                path_override = Some(PathBuf::from(p));
            }
            other => bail!("unknown flag '{other}' for gantry init"),
        }
        i += 1;
    }

    let comp = bar_anchor::compositor().unwrap_or("unknown");
    let found = discover_system_path();
    let cfg = config_from_discovered(&found);
    let toml_text = cfg.to_toml_pretty()?;

    let target = path_override.or_else(Config::default_path);
    println!("compositor : {comp}");
    println!("lamproom   : found {} apps", found.len());
    for grp in ["lamps", "audio", "desk"] {
        if let Some(items) = cfg.layout.groups.get(grp)
            && !items.is_empty()
        {
            println!("  {grp:<8} : {}", items.join(", "));
        }
    }
    if found.iter().any(|f| f.spec == "tannoy") {
        println!("  media    : tannoy");
    }
    if found.iter().any(|f| f.spec == "timetable") {
        println!("  clock    : timetable");
    }
    let quiet: Vec<&str> = cfg
        .lamp
        .iter()
        .filter(|(_, l)| l.quiet_in.is_some())
        .map(|(id, _)| id.as_str())
        .collect();
    if !quiet.is_empty() {
        println!(
            "  quiet    : {} (native promotion, 0 lamp.sh/jq)",
            quiet.join(", ")
        );
    }

    if dry_run || (!write && target.as_ref().is_some_and(|p| p.exists())) {
        println!(
            "\n--- gantry.toml ({} lines) ---",
            toml_text.lines().count()
        );
        print!("{toml_text}");
        if !dry_run && let Some(p) = &target {
            eprintln!(
                "note: {} already exists; pass --write --force to overwrite",
                p.display()
            );
        }
        return Ok(());
    }

    if let Some(p) = target {
        if p.exists() && !force {
            bail!("{} already exists; pass --force to overwrite", p.display());
        }
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&p, &toml_text)?;
        println!(
            "wrote      : {} ({} lines)",
            p.display(),
            toml_text.lines().count()
        );
    } else {
        print!("{toml_text}");
    }
    Ok(())
}

fn cmd_doctor() -> Result<()> {
    let comp = bar_anchor::compositor();
    println!(
        "compositor : {}",
        comp.unwrap_or("none detected (Wayland required)")
    );
    match Config::load_or_default() {
        Ok((cfg, path)) => {
            println!(
                "config     : ok ({}, theme={}, form={}, height={})",
                path.map_or_else(|| "defaults".into(), |p| p.display().to_string()),
                cfg.theme,
                serde_json::to_string(&cfg.form)
                    .unwrap_or_default()
                    .trim_matches('"'),
                cfg.height
            );
        }
        Err(e) => println!("config     : error ({e})"),
    }
    let found = discover_system_path();
    println!(
        "lamproom   : {} of {} apps found in PATH",
        found.len(),
        bar_anchor::catalog::lamps().count()
    );
    let gtk_ok = Command::new("pkg-config")
        .args(["--exists", "gtk4", "gtk4-layer-shell-0"])
        .status()
        .is_ok_and(|s| s.success());
    println!(
        "gtk4/ls    : {}",
        if gtk_ok {
            "ok"
        } else {
            "missing dev headers (runtime may still exist)"
        }
    );
    let bar_bin = find_bar_binary();
    println!(
        "gantry-bar : {}",
        if bar_bin.exists() {
            bar_bin.display().to_string()
        } else {
            "not built yet".into()
        }
    );
    let waybar_up = Command::new("pgrep")
        .args(["-x", "waybar"])
        .stdout(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    println!(
        "waybar     : {}",
        if waybar_up {
            "running (stop before enabling gantry.service to avoid overlap)"
        } else {
            "not running"
        }
    );
    println!(
        "socket     : {}",
        socket_path().map_or_else(|| "unavailable".into(), |p| p.display().to_string())
    );
    println!(
        "handoff    : BAR_ANCHOR_JSON + bar-click.json (TTL {} ms)",
        bar_anchor::handoff::CLICK_TTL_MS
    );
    Ok(())
}

fn cmd_push(args: &[String]) -> Result<()> {
    let (Some(id), Some(json)) = (args.first(), args.get(1)) else {
        bail!("usage: gantry push <lamp-id> '<json-frame>'");
    };
    if id.trim().is_empty() {
        bail!("the lamp id is empty");
    }
    let frame: serde_json::Value = serde_json::from_str(json).context("invalid frame JSON")?;
    // lamps.sock answers nothing, so a frame the bar would drop is refused here.
    serde_json::from_value::<LampFrame>(frame.clone()).context("not a lamp frame")?;
    let path = lamps_socket_path().context("no runtime directory for lamps.sock")?;
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("gantry lamps.sock is not listening ({})", path.display()))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let payload = serde_json::json!({ "id": id, "frame": frame });
    writeln!(stream, "{payload}")?;
    stream.flush()?;
    println!("ok");
    Ok(())
}

/// The first line of what a lamp shows, without Tannoy's cover art prefix.
fn status_text(raw: &str) -> String {
    let frame = LampFrame {
        text: raw.to_owned(),
        ..Default::default()
    };
    let (_, body) = frame.split_icon_and_text_ref();
    LampFrame::strip_pango(body)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn send_command(cmd: &IpcCommand) -> Result<Reply> {
    let path = socket_path().context("no runtime directory for gantry socket")?;
    let mut stream = UnixStream::connect(&path)
        .with_context(|| format!("gantry is not running ({})", path.display()))?;
    // A bar that hangs must not hang its callers. A reload waits for lamps that
    // are slow to stop, so this is generous.
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let line = serde_json::to_string(cmd)?;
    writeln!(stream, "{line}")?;
    stream.flush()?;
    let mut reader = BufReader::new(stream);
    let mut buf = String::new();
    reader
        .read_line(&mut buf)
        .context("gantry did not answer")?;
    serde_json::from_str(buf.trim()).context("invalid reply from gantry")
}

fn send_simple(cmd: IpcCommand) -> Result<()> {
    match send_command(&cmd)? {
        Reply::Ok | Reply::Pong => {
            println!("ok");
            Ok(())
        }
        Reply::Error { message } => bail!("{message}"),
        Reply::Status(s) => {
            println!("{}", serde_json::to_string_pretty(&s)?);
            Ok(())
        }
    }
}

fn cmd_status(args: &[String]) -> Result<()> {
    let want_json = args.iter().any(|a| a == "--json");
    match send_command(&IpcCommand::Status) {
        Ok(Reply::Status(s)) => {
            if want_json {
                println!("{}", serde_json::to_string_pretty(&s)?);
            } else {
                println!(
                    "gantry {} (pid {}, theme={}, visible={})",
                    s.version, s.pid, s.theme, s.visible
                );
                println!("monitors: {}", s.monitors.join(", "));
                println!(
                    "lamps   : {} procs ({:.1} MiB RSS)",
                    s.total_lamp_procs,
                    s.total_lamp_rss_kib as f64 / 1024.0
                );
                for l in &s.lamps {
                    println!(
                        "  {:<12} pid={:<8} rss={:>5.1}M  quiet={:<5} latency={}us  {}",
                        l.id,
                        l.pid.map_or_else(|| "-".into(), |p| p.to_string()),
                        l.rss_kib as f64 / 1024.0,
                        l.quiet,
                        l.last_latency_us,
                        status_text(&l.text)
                    );
                }
            }
            Ok(())
        }
        Ok(Reply::Error { message }) => bail!("{message}"),
        Ok(_) => bail!("unexpected reply"),
        Err(e) => {
            if want_json {
                println!(
                    "{}",
                    serde_json::json!({ "running": false, "error": e.to_string() })
                );
                Ok(())
            } else {
                println!("offline: {e}");
                Ok(())
            }
        }
    }
}
