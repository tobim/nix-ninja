//! `nix-ninja-log` shows the log of a build with nix-ninja, with the summary
//! each step prints when it succeeds as aligned, colored measurements:
//!
//! ```text
//! sample.cpp.o>                      49.4 s,   1.7 GiB RSS
//! processes.cpp.o>                  129.0 s,   1.7 GiB RSS
//! ```
//!
//! It runs a command, such as `nix build -L`, and reads both its output
//! streams, or reads a log from standard input. Every other line passes
//! through unchanged.
//!
//! A project sets thresholds that sort the measurements into levels, such
//! as fast, slow and too slow. Each level has a color, which users choose
//! for themselves.

use anyhow::{anyhow, bail, Context as _, Result};
use clap::{Parser, ValueEnum};
use nix_ninja_task::summary::StepSummary;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::process::{Command, ExitCode, Stdio};

/// The column in which the duration ends, counting the prefix Nix puts in
/// front of each line of a step's log.
const TIME_END_COLUMN: usize = 41;

/// The width of the peak RSS, such as `  1.7 GiB` or `375 MiB`.
const RSS_WIDTH: usize = 9;

/// Shows a build log with the summaries of nix-ninja's steps as aligned,
/// colored measurements.
#[derive(Parser)]
#[command(name = "nix-ninja-log")]
struct Cli {
    /// Durations in seconds, in ascending order, that sort steps into
    /// levels, such as `20,60` for fast, slow and too slow steps.
    #[arg(long, env = "NIX_NINJA_TIME_THRESHOLDS", value_parser = parse_time_thresholds)]
    time_thresholds: Option<Thresholds>,

    /// Peak RSS sizes in bytes, with an optional `K`, `M` or `G` suffix, in
    /// ascending order, that sort steps into levels, such as `1G,4G`.
    #[arg(long, env = "NIX_NINJA_RSS_THRESHOLDS", value_parser = parse_rss_thresholds)]
    rss_thresholds: Option<Thresholds>,

    /// The colors of the levels, from the lowest to the highest, such as
    /// `green,yellow,red`. With fewer levels than colors, the levels take
    /// the colors at both ends and spread over those between. Colors:
    /// black, red, green, yellow, blue, magenta, cyan, white, gray, orange.
    #[arg(
        long,
        env = "NIX_NINJA_LOG_COLORS",
        default_value = "blue,orange,red",
        value_parser = parse_palette
    )]
    colors: Palette,

    /// When to color the measurements.
    #[arg(long, value_enum, default_value_t = When::Auto)]
    color: When,

    /// The command to run, such as `nix build -L .#foo`. Without one, reads
    /// the log from standard input.
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    command: Vec<String>,
}

#[derive(Clone, Copy, ValueEnum)]
enum When {
    /// When standard output is a terminal and `NO_COLOR` is unset.
    Auto,
    Always,
    Never,
}

pub fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let colored = match cli.color {
        When::Always => true,
        When::Never => false,
        When::Auto => std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
    };
    let format = Format {
        palette: colored.then_some(cli.colors),
        time_thresholds: cli.time_thresholds,
        rss_thresholds: cli.rss_thresholds,
    };

    let Some((program, args)) = cli.command.split_first() else {
        format.copy(std::io::stdin().lock())?;
        return Ok(ExitCode::SUCCESS);
    };
    // Both streams through one pipe, so that their lines keep their order.
    let mut child = Command::new("sh")
        .args(["-c", r#"exec "$@" 2>&1"#, "sh", program])
        .args(args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .spawn()
        .with_context(|| format!("running {program}"))?;
    let output = child
        .stdout
        .take()
        .context("reading the command's output")?;
    format.copy(output)?;
    let status = child.wait()?;
    Ok(match status.code() {
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

struct Format {
    /// The colors of the levels, when coloring.
    palette: Option<Palette>,
    time_thresholds: Option<Thresholds>,
    rss_thresholds: Option<Thresholds>,
}

impl Format {
    fn copy(&self, input: impl Read) -> Result<()> {
        let mut input = BufReader::new(input);
        let mut stdout = std::io::stdout().lock();
        let mut line = Vec::new();
        while input.read_until(b'\n', &mut line)? > 0 {
            let text = String::from_utf8_lossy(&line);
            match StepSummary::find(&text) {
                Some((prefix, summary)) => {
                    writeln!(stdout, "{prefix}{}", self.measurements(prefix, &summary))?;
                }
                None => stdout.write_all(&line)?,
            }
            // A line at a time, so that the log keeps up with the build.
            stdout.flush()?;
            line.clear();
        }
        Ok(())
    }

    /// The measurements of a step, aligned with those of other steps after
    /// `prefix`, the text in front of them in the line.
    fn measurements(&self, prefix: &str, summary: &StepSummary) -> String {
        let time = format!("{:.1} s", summary.seconds);
        let width = visible_width(prefix);
        let padding = TIME_END_COLUMN.saturating_sub(width + time.len()).max(1);
        let mut line = " ".repeat(padding);
        line.push_str(&self.paint(self.time_thresholds.as_ref(), summary.seconds, &time));
        if let Some(bytes) = summary.peak_rss {
            let rss = format_bytes(bytes);
            line.push_str(", ");
            line.push_str(&" ".repeat(RSS_WIDTH.saturating_sub(rss.len())));
            line.push_str(&self.paint(self.rss_thresholds.as_ref(), bytes as f64, &rss));
            line.push_str(" RSS");
        }
        line
    }

    /// Colors `text` by the level of `value` among `thresholds`.
    fn paint(&self, thresholds: Option<&Thresholds>, value: f64, text: &str) -> String {
        let color = self
            .palette
            .as_ref()
            .zip(thresholds)
            .and_then(|(palette, thresholds)| palette.color(thresholds, value));
        match color {
            Some(color) => format!("\x1b[{color}m{text}\x1b[0m"),
            None => text.to_string(),
        }
    }
}

/// The width of `text` on a terminal, without its escape sequences.
fn visible_width(text: &str) -> usize {
    let mut width = 0;
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            // A CSI sequence ends with a letter.
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            width += 1;
        }
    }
    width
}

fn format_bytes(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    let mib = bytes as f64 / MIB;
    if mib < 1024.0 {
        format!("{mib:.0} MiB")
    } else {
        format!("{:.1} GiB", mib / 1024.0)
    }
}

/// Ascending values that sort measurements into levels: a value is on the
/// level of the number of thresholds it reaches.
#[derive(Clone, Debug, PartialEq)]
struct Thresholds(Vec<f64>);

impl Thresholds {
    fn parse(spec: &str, parse_value: fn(&str) -> Result<f64>) -> Result<Self> {
        let mut values: Vec<f64> = Vec::new();
        for value in spec.split(',').map(str::trim) {
            let value = parse_value(value)?;
            if values.last().is_some_and(|previous| value <= *previous) {
                bail!("the thresholds must ascend");
            }
            values.push(value);
        }
        Ok(Thresholds(values))
    }

    fn level(&self, value: f64) -> usize {
        self.0
            .iter()
            .take_while(|threshold| value >= **threshold)
            .count()
    }
}

/// The colors of the levels, as SGR parameters, from the lowest level to
/// the highest.
#[derive(Clone, Debug, PartialEq)]
struct Palette(Vec<&'static str>);

impl Palette {
    /// The color of `value`'s level among `thresholds`. With fewer levels
    /// than colors, the lowest and the highest level take the colors at the
    /// ends, and the others spread over the colors between.
    fn color(&self, thresholds: &Thresholds, value: f64) -> Option<&'static str> {
        let highest = thresholds.0.len();
        if highest == 0 || self.0.is_empty() {
            return None;
        }
        let level = thresholds.level(value);
        let last = self.0.len() - 1;
        let index = (level * last + highest / 2) / highest;
        Some(self.0[index.min(last)])
    }
}

fn parse_time_thresholds(spec: &str) -> Result<Thresholds> {
    Thresholds::parse(spec, parse_seconds)
}

fn parse_rss_thresholds(spec: &str) -> Result<Thresholds> {
    Thresholds::parse(spec, parse_bytes)
}

fn parse_palette(spec: &str) -> Result<Palette> {
    spec.split(',')
        .map(|color| sgr(color.trim()))
        .collect::<Result<_>>()
        .map(Palette)
}

/// The SGR parameters of a named color.
fn sgr(color: &str) -> Result<&'static str> {
    Ok(match color {
        "black" => "30",
        "red" => "31",
        "green" => "32",
        "yellow" => "33",
        "blue" => "34",
        "magenta" => "35",
        "cyan" => "36",
        "white" => "37",
        "gray" | "grey" => "90",
        "orange" => "38;5;208",
        _ => bail!(
            "unknown color `{color}`; use black, red, green, yellow, blue, magenta, cyan, \
             white, gray or orange"
        ),
    })
}

/// Parses a duration in seconds, with an optional `s` suffix.
fn parse_seconds(limit: &str) -> Result<f64> {
    let number = limit.strip_suffix('s').unwrap_or(limit);
    number
        .parse()
        .map_err(|_| anyhow!("`{limit}` is not a number of seconds"))
}

/// Parses a size in bytes, with an optional `K`, `M` or `G` suffix, also
/// written `KiB`, `MiB` or `GiB`.
fn parse_bytes(limit: &str) -> Result<f64> {
    let digits = limit.trim_end_matches(|c: char| c.is_ascii_alphabetic());
    let factor = match &limit[digits.len()..] {
        "" => 1.0,
        "K" | "KiB" => 1024.0,
        "M" | "MiB" => 1024.0 * 1024.0,
        "G" | "GiB" => 1024.0 * 1024.0 * 1024.0,
        _ => bail!("`{limit}` is not a size, such as `512M` or `2G`"),
    };
    let number: f64 = digits
        .parse()
        .map_err(|_| anyhow!("`{limit}` is not a size, such as `512M` or `2G`"))?;
    Ok(number * factor)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;

    fn shown(format: &Format, name: &str, seconds: f64) -> String {
        let prefix = format!("{name}> ");
        let summary = StepSummary {
            output: format!("dir/{name}"),
            seconds,
            peak_rss: Some(GIB * 17 / 10),
        };
        format!("{prefix}{}", format.measurements(&prefix, &summary))
    }

    fn plain() -> Format {
        Format {
            palette: None,
            time_thresholds: None,
            rss_thresholds: None,
        }
    }

    #[test]
    fn measurements_line_up_after_the_nix_prefix() {
        let format = plain();
        assert_eq!(
            shown(&format, "sample.cpp.o", 49.4),
            "sample.cpp.o>                      49.4 s,   1.7 GiB RSS"
        );
        assert_eq!(
            shown(&format, "processes.cpp.o", 129.0),
            "processes.cpp.o>                  129.0 s,   1.7 GiB RSS"
        );
    }

    #[test]
    fn thresholds_pick_the_color_of_a_level() {
        let palette = parse_palette("blue,orange,red").unwrap();
        let two = parse_time_thresholds("20,60").unwrap();
        assert_eq!(palette.color(&two, 5.0), Some("34"));
        assert_eq!(palette.color(&two, 20.0), Some("38;5;208"));
        assert_eq!(palette.color(&two, 61.0), Some("31"));
        let one = parse_rss_thresholds("2G").unwrap();
        assert_eq!(palette.color(&one, 1.0), Some("34"));
        assert_eq!(palette.color(&one, 3.0 * GIB as f64), Some("31"));
        for spec in ["60,20", "x", "20,20"] {
            assert!(parse_time_thresholds(spec).is_err(), "{spec}");
        }
        assert!(parse_palette("blue,purple").is_err());
    }

    #[test]
    fn colors_do_not_move_the_columns() {
        let format = Format {
            palette: Some(parse_palette("blue,orange,red").unwrap()),
            time_thresholds: Some(parse_time_thresholds("20,60").unwrap()),
            rss_thresholds: None,
        };
        assert_eq!(
            shown(&format, "x.o", 129.0),
            "x.o>                              \x1b[31m129.0 s\x1b[0m,   1.7 GiB RSS"
        );
        assert_eq!(visible_width("\x1b[1mx.o>\x1b[0m "), 5);
    }
}
