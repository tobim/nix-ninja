//! The line a step prints when it succeeds, for tools that show the build
//! log, such as `nix-ninja-log`, to find and format.
//!
//! The line holds only what the step measured, so that how it is shown
//! never changes the step's derivation.

/// What the line starts with, followed by a JSON object.
pub const MARKER: &str = "@nix-ninja ";

/// What a successful step measured.
#[derive(Debug, PartialEq)]
pub struct StepSummary {
    /// The build path of the step's first output.
    pub output: String,
    /// The wall-clock time the step took.
    pub seconds: f64,
    /// The largest resident set size of any process the step ran.
    pub peak_rss: Option<u64>,
}

impl StepSummary {
    /// The line for the build log.
    pub fn to_line(&self) -> String {
        let json = serde_json::json!({
            "output": self.output,
            "seconds": (self.seconds * 1000.0).round() / 1000.0,
            "peak_rss": self.peak_rss,
        });
        format!("{MARKER}{json}")
    }

    /// Finds a summary in a line of a build log. Returns the text in front
    /// of it, such as the prefix Nix adds, and the summary.
    pub fn find(line: &str) -> Option<(&str, Self)> {
        let start = line.find(MARKER)?;
        let json: serde_json::Value =
            serde_json::from_str(line[start + MARKER.len()..].trim_end()).ok()?;
        let summary = StepSummary {
            output: json.get("output")?.as_str()?.to_string(),
            seconds: json.get("seconds")?.as_f64()?,
            peak_rss: json.get("peak_rss").and_then(serde_json::Value::as_u64),
        };
        Some((&line[..start], summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summary_survives_the_build_log() {
        let summary = StepSummary {
            output: "lib/a b.o".to_string(),
            seconds: 49.4,
            peak_rss: Some(1 << 30),
        };
        let line = format!("a b.o> {}", summary.to_line());
        assert_eq!(StepSummary::find(&line), Some(("a b.o> ", summary)));
        assert_eq!(StepSummary::find("a b.o> compiling"), None);
    }
}
