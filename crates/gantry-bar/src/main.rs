mod anim;
mod bar;
mod compositor;
mod edit;
mod hypr_ipc;
mod lamp_view;
mod peek;
mod tray;
mod workspace_view;

use bar::BarOptions;
use gtk::glib;
use gtk::prelude::*;
use std::path::PathBuf;

fn main() -> glib::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("gantry-bar {}", env!("CARGO_PKG_VERSION"));
        return glib::ExitCode::SUCCESS;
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
