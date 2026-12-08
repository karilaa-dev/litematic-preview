use anyhow::{bail, ensure, Context, Result};
use litematic_engine::{asset_path, Engine, Image, Quality, Timings, MAX_INPUT, MAX_SIDE};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    io::{BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

const USAGE: &str = "\
Generate isometric images of Minecraft schematics (.litematic, .schem)

Usage:
  litematic-preview render <INPUT> <OUTPUT> [--size <N>] [--quality <fast|detailed>]
  litematic-preview prepare-assets <INPUT> [--output <PATH>]
  litematic-preview bench <INPUT>... [--output <DIR>] [--repeats <N>]
  litematic-preview (-h | --help | -V | --version)";

#[derive(Debug, PartialEq, Eq)]
enum Command {
    Help,
    Version,
    Render {
        input: PathBuf,
        output: PathBuf,
        size: u32,
        quality: Quality,
    },
    PrepareAssets {
        input: PathBuf,
        output: Option<PathBuf>,
    },
    Bench {
        inputs: Vec<PathBuf>,
        output: PathBuf,
        repeats: u32,
    },
}

fn next_value(
    flag: &str,
    inline: Option<&str>,
    iter: &mut impl Iterator<Item = OsString>,
) -> Result<OsString> {
    if let Some(v) = inline {
        return Ok(OsString::from(v));
    }
    iter.next()
        .with_context(|| format!("missing value for {flag}"))
}

fn parse_u32(flag: &str, value: OsString) -> Result<u32> {
    let text = value
        .to_str()
        .with_context(|| format!("invalid UTF-8 for {flag}"))?;
    text.parse()
        .with_context(|| format!("invalid integer for {flag}: {text}"))
}

fn parse_quality(value: OsString) -> Result<Quality> {
    let text = value.to_str().context("invalid UTF-8 for --quality")?;
    match text.to_ascii_lowercase().as_str() {
        "fast" => Ok(Quality::Fast),
        "detailed" => Ok(Quality::Detailed),
        _ => bail!("invalid --quality '{text}' (expected fast or detailed)"),
    }
}

fn split_flag(arg: &OsString) -> Option<(&str, Option<&str>)> {
    let s = arg.to_str()?;
    if !s.starts_with('-') || s == "-" {
        return None;
    }
    Some(match s.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (s, None),
    })
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Command> {
    let mut iter = args.into_iter();
    let Some(first) = iter.next() else {
        bail!("missing subcommand\n\n{USAGE}");
    };
    let sub = first.to_str().context("subcommand must be valid UTF-8")?;
    match sub {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" => Ok(Command::Version),
        "render" => {
            let mut pos = Vec::new();
            let mut size = 256u32;
            let mut quality = Quality::Fast;
            let mut literal = false;
            while let Some(arg) = iter.next() {
                if !literal {
                    if arg == "--" {
                        literal = true;
                        continue;
                    }
                    if let Some((flag, inline)) = split_flag(&arg) {
                        match flag {
                            "-h" | "--help" => return Ok(Command::Help),
                            "--size" => {
                                size = parse_u32(flag, next_value(flag, inline, &mut iter)?)?
                            }
                            "--quality" => {
                                quality = parse_quality(next_value(flag, inline, &mut iter)?)?;
                            }
                            _ => bail!("unknown option {flag}"),
                        }
                        continue;
                    }
                }
                pos.push(PathBuf::from(arg));
            }
            ensure!(pos.len() == 2, "usage: litematic-preview render <INPUT> <OUTPUT> [--size <N>] [--quality <fast|detailed>]");
            let mut it = pos.into_iter();
            Ok(Command::Render {
                input: it.next().unwrap(),
                output: it.next().unwrap(),
                size,
                quality,
            })
        }
        "prepare-assets" => {
            let mut pos = Vec::new();
            let mut output = None;
            let mut literal = false;
            while let Some(arg) = iter.next() {
                if !literal {
                    if arg == "--" {
                        literal = true;
                        continue;
                    }
                    if let Some((flag, inline)) = split_flag(&arg) {
                        match flag {
                            "-h" | "--help" => return Ok(Command::Help),
                            "--output" => {
                                output = Some(PathBuf::from(next_value(flag, inline, &mut iter)?));
                            }
                            _ => bail!("unknown option {flag}"),
                        }
                        continue;
                    }
                }
                pos.push(PathBuf::from(arg));
            }
            ensure!(
                pos.len() == 1,
                "usage: litematic-preview prepare-assets <INPUT> [--output <PATH>]"
            );
            Ok(Command::PrepareAssets {
                input: pos.into_iter().next().unwrap(),
                output,
            })
        }
        "bench" => {
            let mut inputs = Vec::new();
            let mut output = PathBuf::from("bench-output");
            let mut repeats = 3u32;
            let mut literal = false;
            while let Some(arg) = iter.next() {
                if !literal {
                    if arg == "--" {
                        literal = true;
                        continue;
                    }
                    if let Some((flag, inline)) = split_flag(&arg) {
                        match flag {
                            "-h" | "--help" => return Ok(Command::Help),
                            "--output" => {
                                output = PathBuf::from(next_value(flag, inline, &mut iter)?);
                            }
                            "--repeats" => {
                                repeats = parse_u32(flag, next_value(flag, inline, &mut iter)?)?;
                            }
                            _ => bail!("unknown option {flag}"),
                        }
                        continue;
                    }
                }
                inputs.push(PathBuf::from(arg));
            }
            ensure!(
                !inputs.is_empty(),
                "usage: litematic-preview bench <INPUT>... [--output <DIR>] [--repeats <N>]"
            );
            Ok(Command::Bench {
                inputs,
                output,
                repeats,
            })
        }
        other => bail!("unknown subcommand '{other}'\n\n{USAGE}"),
    }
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

fn write_png(path: &Path, image: &Image) -> Result<()> {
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

fn print_row(name: &str, repeat: u32, profile: Quality, label: &str, t: &Timings) {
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
    match parse_args(env::args_os().skip(1))? {
        Command::Help => println!("{USAGE}"),
        Command::Version => println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION")),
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
            let (image, stats) =
                Engine::global().measured(&read_input(&input)?, size, quality, false, &cancel)?;
            write_png(&output, &image)?;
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
                            print_row(&name, rep, profile, label, &times);
                            if label == "cold" && rep == 1 {
                                write_png(&output.join(format!("{name}-{profile:?}.png")), &image)?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(s: &[&str]) -> Result<Command> {
        parse_args(s.iter().map(OsString::from))
    }

    #[test]
    fn parses_all_subcommands_and_flags() {
        assert_eq!(
            args(&[
                "render",
                "a.litematic",
                "a.png",
                "--size",
                "640",
                "--quality=detailed"
            ])
            .unwrap(),
            Command::Render {
                input: PathBuf::from("a.litematic"),
                output: PathBuf::from("a.png"),
                size: 640,
                quality: Quality::Detailed,
            }
        );
        assert_eq!(
            args(&["prepare-assets", "client.jar", "--output", "out.pack"]).unwrap(),
            Command::PrepareAssets {
                input: PathBuf::from("client.jar"),
                output: Some(PathBuf::from("out.pack")),
            }
        );
        assert_eq!(
            args(&[
                "bench",
                "s.litematic",
                "m.litematic",
                "--repeats=5",
                "--output",
                "dir"
            ])
            .unwrap(),
            Command::Bench {
                inputs: vec![PathBuf::from("s.litematic"), PathBuf::from("m.litematic")],
                output: PathBuf::from("dir"),
                repeats: 5,
            }
        );
        assert_eq!(args(&["--version"]).unwrap(), Command::Version);
        assert_eq!(args(&["--help"]).unwrap(), Command::Help);
        assert!(args(&["render", "only-one"]).is_err());
        assert!(args(&["render", "a", "b", "--quality", "ultra"]).is_err());
        assert!(args(&["bench"]).is_err());
    }
}
