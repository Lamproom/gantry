mod anim;
mod bar;
mod compositor;
mod edit;
mod gsk_view;
mod hypr_ipc;
mod lamp_view;
mod peek;
mod pill;
mod tray;
mod workspace_view;

use bar::BarOptions;
use gtk::glib;
use gtk::prelude::*;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;

/// Reaps a detached child process on the GTK main loop without ignoring `SIGCHLD`.
pub fn reap_child(child: std::process::Child) {
    let pid = glib::Pid(child.id() as i32);
    let ctx = glib::MainContext::default();
    if ctx.is_owner() {
        let _ = glib::child_watch_add_local(pid, |_, _| {});
    } else {
        ctx.invoke(move || {
            let _ = glib::child_watch_add_local(pid, |_, _| {});
        });
    }
}

/// Reaps a click or scroll action like [`reap_child`], and logs it when it failed:
/// nothing else says why a click did nothing.
pub fn reap_action(child: std::process::Child, cmd: &str) {
    let pid = glib::Pid(child.id() as i32);
    let cmd = cmd.to_owned();
    let watch = move || {
        let _ = glib::child_watch_add_local(pid, move |_, status| {
            let status = std::process::ExitStatus::from_raw(status);
            if !status.success() {
                eprintln!("gantry-bar: action `{cmd}` failed: {status}");
            }
        });
    };
    let ctx = glib::MainContext::default();
    if ctx.is_owner() {
        watch();
    } else {
        ctx.invoke(watch);
    }
}

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("gantry-bar {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
    }

    // Default to GTK's Cairo renderer when unset (every micro-instrument is already
    // Cairo-rendered; avoids Vulkan/GL startup latency, threads, and upload overhead).
    if std::env::var_os("GSK_RENDERER").is_none()
        && std::env::var_os("GDK_BACKEND").as_deref() != Some(std::ffi::OsStr::new("broadway"))
    {
        // SAFETY: Called at process startup before GTK init or spawning any threads.
        unsafe {
            std::env::set_var("GSK_RENDERER", "cairo");
        }
        gantry::runner::set_strip_gsk_renderer(true);
    }

    let mut opts = BarOptions::default();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--shoot" => {
                i += 1;
                if let Some(p) = args.get(i) {
                    opts.shoot = Some(PathBuf::from(p));
                }
            }
            "--demo" => opts.demo = true,
            "--theme" => {
                i += 1;
                opts.theme_override = args.get(i).cloned();
            }
            "--form" => {
                i += 1;
                opts.form_override = args.get(i).cloned();
            }
            "--ws-style" => {
                i += 1;
                opts.ws_style_override = args.get(i).cloned();
            }
            "--lamp-style" => {
                i += 1;
                opts.lamp_style_override = args.get(i).cloned();
            }
            _ => {}
        }
        i += 1;
    }

    let app = bar_anchor::boot::application("io.github.lamproom.Gantry");
    let opts_cell = std::cell::RefCell::new(Some(opts));
    bar_anchor::boot::on_activate_once(&app, move |app| {
        if let Some(o) = opts_cell.borrow_mut().take() {
            bar::run(app, o);
        }
    });
    app.run_with_args::<&str>(&[])
}
