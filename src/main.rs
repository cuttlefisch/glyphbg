// SPDX-License-Identifier: GPL-3.0-or-later
mod config;
mod control;
mod daemon;
mod mixer;
mod palette;
mod power;
mod render;
mod scene;
mod span;
mod sway;

use std::path::{Path, PathBuf};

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
    /// Open the volume mixer in this terminal
    ///
    /// When the output is not a terminal, prints the levels once.
    Mixer {
        /// The loudest level it will set, in percent
        #[arg(long, default_value_t = 100, value_parser = clap::value_parser!(i64).range(1..=150))]
        max: i64,
    },
    /// Print a ready-made Sway configuration to include in yours
    SwayConfig,
    /// Check the configuration file
    Check,
    /// Draw a scene by itself, as the background of a screen locker
    ///
    /// For a locker that runs a wallpaper program, such as swaylock-plugin:
    /// `swaylock-plugin --command-each 'glyphbg screensaver'`. Draws on the
    /// monitor it is given, with the configured palette and detail, and needs
    /// neither the wallpaper running nor Sway. Nothing moves a mouse over a
    /// locked screen, so the scene watches a point that drifts by itself.
    Screensaver {
        /// Instead of the configured scene
        scene: Option<String>,
    },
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
        /// Draw it in this palette: one that comes with glyphbg, or one of
        /// yours from the configuration file
        #[arg(long)]
        palette: Option<String>,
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
        #[arg(long, default_value_t = 0)]
        idle_fps: u32,
        /// Nine colours, as `Palette::to_arg` writes them
        #[arg(long, value_parser = palette::Palette::from_arg)]
        palette: Option<palette::Palette>,
        #[arg(long, default_value_t = 1.0)]
        scale: f32,
    },
    /// Draw one scene across every monitor (started by the daemon)
    #[command(hide = true)]
    Span {
        #[arg(long)]
        scene: String,
        #[arg(long, value_enum, default_value = "auto")]
        layer: config::Layer,
        #[arg(long)]
        frozen: bool,
        #[arg(long)]
        pointer: bool,
        #[arg(long, default_value_t = 1.0)]
        scale: f32,
        #[arg(long, value_enum, default_value = "auto")]
        detail: config::Detail,
        #[arg(long, default_value_t = 0)]
        idle_fps: u32,
        #[arg(long, value_parser = palette::Palette::from_arg)]
        palette: Option<palette::Palette>,
    },
    /// Save the union canvas and each output's crop as PNGs; needs no Wayland
    #[command(hide = true)]
    SpanSnapshot {
        scene: String,
        /// Directory for union.png and one PNG per output
        dir: PathBuf,
        /// Layout as `name:x,y,w,h[,scale[,transform]]` entries, `;`-joined.
        /// Omit to read the live Sway layout.
        #[arg(long)]
        layout: Option<String>,
        #[arg(long, default_value_t = 60)]
        ticks: u32,
        #[arg(long, default_value_t = 0.5)]
        aim_x: f32,
        #[arg(long, default_value_t = 0.5)]
        aim_y: f32,
    },
}

/// The reference configuration, pointing at this very binary.
fn sway_config(binary: &Path) -> Result<String> {
    const TEMPLATE: &str = include_str!("../contrib/sway/glyphbg.conf");
    const DEFAULT: &str = "~/.cargo/bin/glyphbg\n";
    let path = binary.to_str().context("the path to glyphbg is not UTF-8")?;
    // This ends up in Sway variables and in a shell, which quote differently.
    if !path.chars().all(|c| c.is_alphanumeric() || "/._-+".contains(c)) {
        bail!("glyphbg is installed at {path:?}; move it to a path without spaces or symbols");
    }
    Ok(TEMPLATE.replacen(
        &format!("set $glyphbg {DEFAULT}"),
        &format!("set $glyphbg {path}\n"),
        1,
    ))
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
        Some(Cmd::Mixer { max }) => return mixer::run(max),
        Some(Cmd::SwayConfig) => {
            print!("{}", sway_config(&std::env::current_exe()?)?);
            return Ok(());
        }
        Some(Cmd::Snapshot {
            scene,
            file,
            width,
            height,
            ticks,
            palette,
        }) => {
            let palette = match palette {
                Some(name) => config::Config::load(cli.config.as_deref())?.palette(&name)?,
                None => None,
            };
            return scene::snapshot(
                &scene,
                palette.as_ref(),
                (width, height),
                ticks,
                (0.3, 0.6),
                &file,
            );
        }
        Some(Cmd::Screensaver { scene }) => {
            let config = config::Config::load(cli.config.as_deref())?;
            if let Some(scene) = &scene {
                config::check_scene(scene)?;
            }
            return render::run(render::Options::screensaver(
                &config,
                scene,
                power::root(),
                power::poll_gap(render::POWER_CHECK),
            ));
        }
        Some(Cmd::Render {
            output,
            scene,
            detail,
            layer,
            frozen,
            pointer,
            idle_fps,
            palette,
            scale,
        }) => {
            return render::run(render::Options {
                output: Some(output),
                scene,
                detail,
                layer,
                frozen,
                pointer,
                idle: render::idle_gap(idle_fps),
                palette,
                scale,
                saver: None,
            });
        }
        Some(Cmd::Span {
            scene,
            layer,
            frozen,
            pointer,
            scale,
            detail,
            idle_fps,
            palette,
        }) => {
            return span::run(
                span::Options {
                    scene,
                    layer,
                    frozen,
                    pointer,
                    scale,
                    detail,
                    idle: render::idle_gap(idle_fps),
                    palette,
                },
                &sway_socket()?,
            );
        }
        Some(Cmd::SpanSnapshot {
            scene,
            dir,
            layout,
            ticks,
            aim_x,
            aim_y,
        }) => {
            let geoms = match layout {
                Some(spec) => span::parse_layout(&spec)?,
                None => span::geoms(&sway::Ipc::connect(&sway_socket()?)?.outputs()?),
            };
            let written = span::snapshot(&scene, &geoms, ticks, (aim_x, aim_y), &dir)?;
            for p in written {
                println!("{}", p.display());
            }
            return Ok(());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sway_config_names_the_binary() {
        let text = sway_config(Path::new("/opt/bin/glyphbg")).unwrap();
        assert!(text.contains("\nset $glyphbg /opt/bin/glyphbg\n"));
        assert!(!text.contains("\nset $glyphbg ~"));
        assert!(sway_config(Path::new("/opt/my bin/glyphbg")).is_err());
        assert!(sway_config(Path::new("/opt/$(id)/glyphbg")).is_err());
    }

    #[test]
    fn cli_is_consistent() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }
}
