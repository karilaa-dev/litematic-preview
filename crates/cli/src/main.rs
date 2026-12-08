use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use litematic_engine::{asset_path, Engine, Image, Quality, Timings, MAX_INPUT, MAX_SIDE};
use std::{
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

#[derive(Clone, Copy, ValueEnum)]
enum Profile {
    Fast,
    Detailed,
}
impl From<Profile> for Quality {
    fn from(p: Profile) -> Self {
        match p {
            Profile::Fast => Self::Fast,
            Profile::Detailed => Self::Detailed,
        }
    }
}
#[derive(Parser)]
#[command(version, about = "Generate isometric images of Litematica schematics")]
struct Args {
    #[command(subcommand)]
    command: Command,
}
#[derive(Subcommand)]
enum Command {
    /// Render a schematic to a transparent PNG.
    Render {
        input: PathBuf,
        output: PathBuf,
        #[arg(long, default_value_t = 256)]
        size: u32,
        #[arg(long, value_enum, default_value = "fast")]
        quality: Profile,
    },
    /// Prepare a locally owned Java client jar or resource-pack ZIP.
    PrepareAssets {
        input: PathBuf,
        /// Write a build input instead of selecting a per-user runtime override.
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Time both profiles, export images, and print a CSV row for each measurement.
    Bench {
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        #[arg(long, default_value = "bench-output")]
        output: PathBuf,
        #[arg(long, default_value_t = 3)]
        repeats: u32,
    },
}

fn read_input(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    ensure!(
        file.metadata()?.len() <= MAX_INPUT as u64,
        "compressed input too large"
    );
    let mut bytes = Vec::new();
    file.take(MAX_INPUT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_INPUT, "compressed input too large");
    Ok(bytes)
}

fn png(path: &Path, image: &Image) -> Result<()> {
    let mut writer = BufWriter::new(File::create(path)?);
    let mut enc = png::Encoder::new(&mut writer, image.width, image.height);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut png = enc.write_header()?;
    png.write_image_data(&image.rgba)?;
    png.finish()?;
    writer.flush()?;
    Ok(())
}

fn row(name: &str, repeat: u32, profile: Quality, label: &str, t: &Timings) {
    let fields = [
        name.to_string(),
        repeat.to_string(),
        format!("{profile:?}"),
        label.to_string(),
        t.hit.to_string(),
        t.adapter.clone(),
    ];
    for field in fields {
        print!("\"{}\",", field.replace('"', "\"\""));
    }
    let times = [t.lookup, t.parse, t.setup, t.mesh, t.render, t.total];
    println!(
        "{}",
        times
            .map(|d| format!("{:.3}", d.as_secs_f64() * 1000.0))
            .join(",")
    );
}

fn main() -> Result<()> {
    let cancel = AtomicBool::new(false);
    match Args::parse().command {
        Command::PrepareAssets { input, output } => {
            let path = output.unwrap_or_else(asset_path);
            litematic_render::prepare_assets(&input, &path)?;
            println!("{}", path.display());
        }
        Command::Render {
            input,
            output,
            size,
            quality,
        } => {
            ensure!(
                (1..=MAX_SIDE).contains(&size),
                "size must be 1..={MAX_SIDE}"
            );
            let (image, stats) = Engine::global().measured(
                &read_input(&input)?,
                size,
                quality.into(),
                false,
                &cancel,
            )?;
            png(&output, &image)?;
            eprintln!("{stats:?}");
        }
        Command::Bench {
            inputs,
            output,
            repeats,
        } => {
            ensure!((1..=100).contains(&repeats), "repeats must be 1..=100");
            fs::create_dir_all(&output)?;
            println!("input,repeat,quality,condition,cache,adapter,lookup_ms,parse_ms,setup_ms,mesh_ms,render_ms,total_ms");
            for input in inputs {
                let bytes = read_input(&input)?;
                let name = input.file_stem().unwrap_or_default().to_string_lossy();
                for rep in 1..=repeats {
                    for (profile, size) in [(Quality::Fast, 256), (Quality::Detailed, 640)] {
                        let engine = Engine::new(Some(asset_path()), None);
                        for (label, side) in [("cold", size), ("memory", size), ("mesh", size + 1)]
                        {
                            let (image, times) =
                                engine.measured(&bytes, side, profile, false, &cancel)?;
                            row(&name, rep, profile, label, &times);
                            if label == "cold" && rep == 1 {
                                png(&output.join(format!("{name}-{profile:?}.png")), &image)?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}
