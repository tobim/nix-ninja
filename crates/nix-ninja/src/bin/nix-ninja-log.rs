use anyhow::Result;
use std::process::ExitCode;

fn main() -> Result<ExitCode> {
    nix_ninja::log::run()
}
