use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;

use agy_computer_use::engine::DesktopEngine;
use agy_computer_use::installer::{self, VERSION};
use agy_computer_use::mcp;
use agy_computer_use::platform::create_platform_backend;

fn print_help() {
    println!(
        "agy-computer-use v{VERSION} — Pure Rust Millisecond Desktop & 10-Way Parallel MCP Server\n\n\
         USAGE:\n\
           agy-computer-use [COMMAND] [OPTIONS]\n\n\
         COMMANDS:\n\
           serve                         Run MCP JSON-RPC 2.0 stdio server (default)\n\
           hud [--demo] [--port <PORT>]  Run in-process MacBook Dynamic Island & Guide HUD daemon\n\
           install [--skip-doctor]       Install binary, SKILL.md, and Antigravity mcp_config.json\n\
           doctor                        Run OS permissions, display, window & live capture check\n\
           bench                         Run live ScreenCaptureKit, 10-way parallel & AX+OCR benchmark\n\
           --version, -V                 Print version and exit\n\
           --help, -h                    Print this help message"
    );
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("serve");

    match cmd {
        "--version" | "-V" | "version" => {
            println!("agy-computer-use {VERSION}");
            Ok(())
        }
        "--help" | "-h" | "help" => {
            print_help();
            Ok(())
        }
        "hud" => {
            let mut demo = false;
            let mut port: u16 = std::env::var("AGY_HUD_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(47866);
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--demo" => demo = true,
                    "--port" => {
                        if let Some(p) = args.get(i + 1).and_then(|v| v.parse().ok()) {
                            port = p;
                        }
                        i += 1;
                    }
                    _ => {}
                }
                i += 1;
            }
            let platform = create_platform_backend();
            let code = platform.run_hud_daemon(port, demo);
            std::process::exit(code);
        }
        "install" => {
            let mut skip_doctor = false;
            let mut custom_config_path: Option<PathBuf> = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--skip-doctor" => skip_doctor = true,
                    "--config-path" => {
                        if let Some(p) = args.get(i + 1) {
                            custom_config_path = Some(PathBuf::from(p));
                        }
                        i += 1;
                    }
                    _ => {}
                }
                i += 1;
            }
            let platform = if skip_doctor {
                None
            } else {
                Some(create_platform_backend())
            };
            installer::run_install(platform.as_ref(), skip_doctor, custom_config_path)
        }
        "doctor" => {
            let platform = create_platform_backend();
            let ok = installer::run_doctor(&platform)?;
            if !ok {
                std::process::exit(1);
            }
            Ok(())
        }
        "bench" => {
            let platform = create_platform_backend();
            installer::run_bench(&platform)
        }
        "serve" => {
            let platform = create_platform_backend();
            let engine = Arc::new(DesktopEngine::new(platform));
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?;
            rt.block_on(mcp::run_mcp_stdio(engine))
        }
        other => {
            eprintln!("Unknown subcommand: {other}");
            print_help();
            std::process::exit(2);
        }
    }
}
