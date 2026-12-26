mod clip;
mod config;
mod core;
mod events;
mod hypr;
mod log;
mod nearby;
mod net;
mod proto;
mod ring;
mod watch;
mod wl;

use std::process::ExitCode;

use config::Config;

const USAGE: &str = "\
Reach: one keyboard and mouse across your Omarchy machines.

Move the cursor off the edge of the screen and it carries on onto the next
machine, with the keyboard and clipboard following along.

Usage:
  reach                    Run (started for you at login)
  reach arrange A B C      Put your machines in a row, left to right, on all of them
  reach arrange            Clear the arrangement on all of them
  reach status [--json]    Show the arrangement
  reach check              Check the arrangement, the network and Hyprland support
  reach help               Show this help

Arrange your machines from the Reach panel, or with `reach arrange`. Reach
running on each machine hands the newest arrangement to the others.

Config: ~/.config/reach/config.toml (REACH_CONFIG overrides)
Release: hold left Ctrl+Shift+Alt+Super to pull input back to this machine
Debug logging: REACH_DEBUG=1 reach
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let command = args.first().map(String::as_str);
    let config = match command {
        None | Some("run" | "check" | "status" | "arrange") => match Config::load() {
            Ok(config) => Some(config),
            Err(e) => {
                eprintln!("reach: {e}");
                // 78 = the config can't be read: the unit doesn't restart-loop on it.
                return ExitCode::from(78);
            }
        },
        _ => None,
    };
    let result = match command {
        None | Some("run") => wl::run(config.unwrap()),
        Some("check") => check(&config.unwrap()),
        Some("status") => status(&config.unwrap(), args.get(1).map(String::as_str) == Some("--json")),
        // Run over SSH by the other machines in this Circle, not by hand.
        Some("accept") => ring::accept(args.get(1).map(String::as_str) == Some("--check")),
        Some("arrange") => arrange(&config.unwrap(), &args[1..]),
        Some("-V" | "--version" | "version") => {
            println!("reach {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("-h" | "--help" | "help") => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => {
            eprint!("reach: unknown command `{other}`\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("reach: {e}");
            ExitCode::FAILURE
        }
    }
}

fn arrange(config: &Config, names: &[String]) -> Result<(), String> {
    let config = config.arrange(names)?;
    config::save_arrangement(&Config::path(), &config.arrangement, config::Save::Always)?;
    if names.is_empty() {
        println!("cleared the row");
    } else {
        println!("arranged: {}", config.describe());
    }
    Ok(())
}

fn status(config: &Config, json: bool) -> Result<(), String> {
    if json {
        let value = serde_json::json!({
            "me": config.my_name(),
            "screens": config.row(),
            "arranged": config.arrangement.stamp,
        });
        println!("{value}");
        return Ok(());
    }
    println!("this machine: {}{}", config.my_name(), if config.is_arranged() { "" } else { " (not in the row)" });
    println!("row: {}", config.describe());
    Ok(())
}

fn check(config: &Config) -> Result<(), String> {
    let layout = &config.layout;
    println!("this machine: {}", config.my_name());
    if config.is_arranged() {
        println!("row: {}", config.describe());
    } else {
        println!("not arranged yet: set the row in the Reach panel, or run `reach arrange` with your machines left to right");
    }
    for side in layout.my_edges() {
        println!("{side:?} edge leads to {}", config.name(layout.neighbor(&layout.me, side).unwrap()));
    }
    let circle = nearby::query();
    match &circle.name {
        Some(name) => {
            let near = circle.peers.iter().filter(|p| p.nearby).count();
            println!("circle: in it as {name}, with {} other machines ({near} close by)", circle.peers.len());
        }
        None => println!("circle: no other machines yet; add one with `omarchy circle add <machine>`"),
    }
    for peer in config.peers() {
        let name = config.name(peer);
        match ring::check(&name) {
            Ok(()) => println!("{name}: Reach is running there"),
            Err(e) => println!("{name}: {e}"),
        }
    }
    wl::check(config)?;
    println!("all good");
    Ok(())
}
