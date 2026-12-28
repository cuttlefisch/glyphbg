// SPDX-License-Identifier: GPL-3.0-or-later
mod config;
mod control;
mod daemon;
mod power;
mod render;
mod scene;
mod sway;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use control::Request;

/// Live ASCII wallpapers for Sway.
///
/// Without a command, runs the wallpaper until Sway exits.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Configuration file [default: ~/.config/glyphbg/config.toml]
    #[arg(short, long)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// List the scenes
    List,
    /// Change the scene
    Set {
        /// A name from `list`, or "random"
        scene: String,
        /// Only on this monitor
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Go to the next scene
    Next {
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Go to the previous scene
    Prev {
        #[arg(short, long)]
        output: Option<String>,
    },
    /// Hold the picture still
    Pause,
    /// Undo `pause`
    Resume,
    /// Pause or resume
    Toggle,
    /// Read the configuration again
    Reload,
    /// Show the power source and what each monitor is doing
    Status,
    /// Stop the wallpaper
    Quit,
    /// Check the configuration file
    Check,
    /// Save a picture of a scene as a PNG; needs no Sway
    Snapshot {
        scene: String,
        file: PathBuf,
        #[arg(long, default_value_t = 1920)]
        width: i32,
        #[arg(long, default_value_t = 1080)]
        height: i32,
        /// Frames to run first
        #[arg(long, default_value_t = 60)]
        ticks: u32,
    },
    /// Draw one monitor (started by the daemon)
    #[command(hide = true)]
    Render {
        #[arg(long)]
        output: String,
        #[arg(long)]
        scene: String,
        #[arg(long, value_enum, default_value = "auto")]
        detail: config::Detail,
        #[arg(long, value_enum, default_value = "auto")]
        layer: config::Layer,
        #[arg(long)]
        frozen: bool,
        #[arg(long)]
        pointer: bool,
    },
}

fn sway_socket() -> Result<PathBuf> {
    std::env::var_os("SWAYSOCK")
        .map(PathBuf::from)
        .context("SWAYSOCK is not set; run this inside Sway")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let request = match cli.command {
        None => return daemon::run(cli.config, &sway_socket()?),
        Some(Cmd::List) => {
            println!("{}", scene::names().join("\n"));
            return Ok(());
        }
        Some(Cmd::Check) => {
            config::Config::load(cli.config.as_deref())?;
            println!("configuration is valid");
            return Ok(());
        }
        Some(Cmd::Snapshot {
            scene,
            file,
            width,
            height,
            ticks,
        }) => {
            return scene::snapshot(&scene, width, height, ticks, (0.3, 0.6), &file);
        }
        Some(Cmd::Render {
            output,
            scene,
            detail,
            layer,
            frozen,
            pointer,
        }) => {
            return render::run(render::Options {
                output,
                scene,
                detail,
                layer,
                frozen,
                pointer,
            });
        }
        Some(Cmd::Set { scene, output }) => Request::Set { scene, output },
        Some(Cmd::Next { output }) => Request::Next { output },
        Some(Cmd::Prev { output }) => Request::Prev { output },
        Some(Cmd::Pause) => Request::Pause,
        Some(Cmd::Resume) => Request::Resume,
        Some(Cmd::Toggle) => Request::Toggle,
        Some(Cmd::Reload) => Request::Reload,
        Some(Cmd::Status) => Request::Status,
        Some(Cmd::Quit) => Request::Quit,
    };
    let reply = control::send(&control::socket_path(&sway_socket()?)?, &request)?;
    if !reply.ok {
        bail!(reply.text);
    }
    println!("{}", reply.text);
    Ok(())
}
