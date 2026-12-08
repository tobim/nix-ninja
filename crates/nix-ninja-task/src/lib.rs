pub mod derived_file;

/// The build directory that tasks run in, below the sandbox's build top.
pub const TASK_BUILD_DIR: &str = "/build/source/build";

/// The value of a derivation's `passAsFile` attribute that passes the lists
/// of inputs and outputs as files.
///
/// A single environment variable is limited to 128 KiB on Linux, which the
/// list of inputs of a large step can exceed.
pub const PASS_LISTS_AS_FILES: &str = "NIX_NINJA_INPUTS NIX_NINJA_OUTPUTS";

/// Reads a list a derivation passes in the environment variable `name`, or,
/// when the derivation passes it as a file, from the file in `<name>Path`.
///
/// Returns an empty list when the derivation passes neither.
pub fn read_passed_list(name: &str) -> anyhow::Result<String> {
    use anyhow::Context as _;
    if let Ok(path) = std::env::var(format!("{name}Path")) {
        return std::fs::read_to_string(&path)
            .with_context(|| format!("reading {name} from {path}"));
    }
    Ok(std::env::var(name).unwrap_or_default())
}
pub mod patchelf;
pub mod summary;
