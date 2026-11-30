//! `spitfirectl` — a thin CLI client for spitfire's control socket, in the
//! spirit of `niri msg`/`hyprctl`.

use spitfire_ipc::{default_socket_path, send_request, Request};

fn usage() -> ! {
    eprintln!(
        "USAGE: spitfirectl <command>\n\
         \n\
         Commands:\n\
         \x20 reload                 reload config.lua without restarting\n\
         \x20 quit [--skip-confirmation]\n\
         \x20                        quit the compositor (asks on screen first)\n\
         \x20 layout <mode>          tile | floating | fibonacci | monocle\n\
         \x20 workspace focus <n>    switch to workspace n (1-based)\n\
         \x20 overview               toggle the workspace overview\n\
         \x20 screenshot <what> [--pointer] [--path FILE]\n\
         \x20                        screen | window | region: save a PNG\n\
         \x20                        (~/Pictures/Screenshots) and copy it\n\
         \x20 list-windows           list every window as JSON\n\
         \x20 list-outputs           list outputs (modes, scale, ...) as JSON\n\
         \x20 output NAME [mode WxH[@Hz]] [scale S] [position X Y] [transform T]\n\
         \x20                        change a monitor until the next reload\n\
         \x20                        (T: normal 90 180 270 flipped flipped-90 ...)\n\
         \x20 list-workspaces        list workspaces as JSON\n"
    );
    std::process::exit(2);
}

fn main() {
    let mut args = std::env::args().skip(1);
    let request = match args.next().as_deref() {
        Some("reload") => Request::ReloadConfig,
        Some("quit") => Request::Quit {
            skip_confirmation: args.any(|a| a == "--skip-confirmation"),
        },
        Some("layout") => {
            let Some(mode) = args.next() else {
                eprintln!("spitfirectl layout: missing <mode>");
                usage();
            };
            Request::SetLayout { mode }
        }
        Some("workspace") => match args.next().as_deref() {
            Some("focus") => {
                let Some(index) = args.next().and_then(|s| s.parse().ok()) else {
                    eprintln!("spitfirectl workspace focus: missing/invalid <n>");
                    usage();
                };
                Request::FocusWorkspace { index }
            }
            _ => {
                eprintln!("spitfirectl workspace: expected 'focus <n>'");
                usage();
            }
        },
        Some("overview") => Request::ToggleOverview,
        Some("screenshot") => {
            let Some(kind) = args.next() else {
                eprintln!("spitfirectl screenshot: missing screen | window | region");
                usage();
            };
            let mut pointer = false;
            let mut path = None;
            while let Some(arg) = args.next() {
                match arg.as_str() {
                    "--pointer" => pointer = true,
                    "--path" => path = args.next(),
                    other => {
                        eprintln!("spitfirectl screenshot: unknown option '{other}'");
                        usage();
                    }
                }
            }
            Request::Screenshot {
                kind,
                pointer,
                path,
            }
        }
        Some("list-windows") => Request::ListWindows,
        Some("list-outputs") => Request::ListOutputs,
        Some("output") => {
            let Some(name) = args.next() else {
                eprintln!("spitfirectl output: missing the output's name");
                usage();
            };
            let (mut mode, mut scale, mut position, mut transform) = (None, None, None, None);
            while let Some(key) = args.next() {
                let mut value = || {
                    args.next().unwrap_or_else(|| {
                        eprintln!("spitfirectl output: '{key}' needs a value");
                        usage();
                    })
                };
                match key.as_str() {
                    "mode" => mode = Some(value()),
                    "scale" => {
                        scale = Some(value().parse().unwrap_or_else(|_| {
                            eprintln!("spitfirectl output: scale must be a number");
                            usage();
                        }))
                    }
                    "position" => {
                        let x = value().parse().ok();
                        let y = value().parse().ok();
                        let (Some(x), Some(y)) = (x, y) else {
                            eprintln!("spitfirectl output: position needs two whole numbers");
                            usage();
                        };
                        position = Some((x, y));
                    }
                    "transform" => transform = Some(value()),
                    other => {
                        eprintln!("spitfirectl output: unknown setting '{other}'");
                        usage();
                    }
                }
            }
            Request::SetOutput {
                name,
                mode,
                scale,
                position,
                transform,
            }
        }
        Some("list-workspaces") => Request::ListWorkspaces,
        Some(other) => {
            eprintln!("spitfirectl: unknown command '{other}'");
            usage();
        }
        None => usage(),
    };

    let path = default_socket_path();
    let response = match send_request(&path, &request) {
        Ok(resp) => resp,
        Err(err) => {
            eprintln!(
                "spitfirectl: couldn't reach spitfire at {}: {err}",
                path.display()
            );
            std::process::exit(1);
        }
    };

    if !response.ok {
        eprintln!(
            "spitfirectl: {}",
            response.error.as_deref().unwrap_or("unknown error")
        );
        std::process::exit(1);
    }

    if let Some(data) = response.data {
        match serde_json::to_string_pretty(&data) {
            Ok(pretty) => println!("{pretty}"),
            Err(_) => println!("{data}"),
        }
    }
}
