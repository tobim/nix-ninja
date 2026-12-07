use anyhow::Result;
use clap::Parser;
use harmonia_store_path::StoreDir;
use nix_ninja_task::derived_file::{create_symlinks, DerivedFile};
use nix_ninja_task::patchelf;
use std::env;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Parser)]
#[command(author, disable_version_flag = true)]
pub struct Cli {
    /// Specify the Nix store directory.
    #[arg(long = "store-dir", env = "NIX_STORE", default_value = "/nix/store")]
    pub store_dir: StoreDir,

    /// Directory prefix to recreate sources via symlinks.
    #[arg(long = "build-dir", default_value = nix_ninja_task::TASK_BUILD_DIR)]
    pub build_dir: PathBuf,

    /// Optional build target description.
    #[arg(long)]
    pub description: Option<String>,

    /// Directory tree to copy to the parent of the build directory before
    /// linking the inputs, such as the source tree as it was after
    /// configuring.
    #[arg(long)]
    pub source: Option<PathBuf>,

    /// Directory in which to replace symlinks into the store with copies of
    /// their targets after the command ran, for example an install prefix.
    #[arg(long)]
    pub materialize: Option<PathBuf>,

    // Encoded derived files to prepare the source directory. Defaults to the
    // derivation's NIX_NINJA_INPUTS.
    #[arg(long)]
    pub inputs: Option<String>,

    // Encoded derived files that build outputs should be copied to. Defaults
    // to the derivation's NIX_NINJA_OUTPUTS.
    #[arg(long)]
    pub outputs: Option<String>,

    // Command to run.
    pub cmdline: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Some(source) = &cli.source {
        let parent = cli
            .build_dir
            .parent()
            .ok_or_else(|| anyhow::anyhow!("build directory has no parent"))?;
        copy_tree(source, parent)?;
        println!(
            "nix-ninja-task: Copied {} to {}",
            source.display(),
            parent.display()
        );
    }

    fs::create_dir_all(&cli.build_dir)?;
    std::env::set_current_dir(&cli.build_dir)?;

    let encoded_inputs = match &cli.inputs {
        Some(inputs) => inputs.clone(),
        None => nix_ninja_task::read_passed_list("NIX_NINJA_INPUTS")?,
    };
    let encoded_outputs = match &cli.outputs {
        Some(outputs) => outputs.clone(),
        None => nix_ninja_task::read_passed_list("NIX_NINJA_OUTPUTS")?,
    };

    let mut inputs = Vec::new();
    for encoded in encoded_inputs.split_whitespace() {
        // println!("Processing input {}", encoded);
        let input = DerivedFile::from_encoded(&cli.store_dir, encoded)?;
        inputs.push(input);
    }

    let mut outputs = Vec::new();
    for encoded in encoded_outputs.split_whitespace() {
        // println!("Processing output {}", encoded);
        let output = DerivedFile::from_encoded(&cli.store_dir, encoded)?;
        outputs.push(output);
    }

    // The store paths of the inputs, which are the outputs of other steps or
    // source files. An installation must not need them.
    let input_store_paths: std::collections::HashSet<std::ffi::OsString> = inputs
        .iter()
        .filter_map(|input| {
            let path = input.absolute_path(&cli.store_dir);
            let relative = path.strip_prefix(cli.store_dir.to_path()).ok()?;
            Some(relative.components().next()?.as_os_str().to_os_string())
        })
        .collect();

    // The source directory of the derivation needs to have all build inputs
    // symlinked while preserving the original directory hierarchy of the
    // sources. This ensures relative includes and other path-dependent
    // references remain valid.
    // Inputs may replace files of a copied source tree.
    create_symlinks(&cli.build_dir, &cli.store_dir, inputs, cli.source.is_some())?;
    println!(
        "nix-ninja-task: Setup source directory in {}",
        cli.build_dir.display()
    );

    // Outputs are written to the same directory structure as the build
    // directory because if the output is a shared library the filename must
    // match the soname and it must be in a directory to add to the linking
    // binary's RUNPATH.
    create_output_dirs(&outputs)?;

    if let Some(desc) = cli.description {
        println!("nix-ninja-task: {desc}");
    }

    // Spawn cmdline process via sh like ninja upstream does.
    println!("nix-ninja-task: Running: /bin/sh -c \"{}\"", cli.cmdline);
    let exit_code = spawn_process(&cli.cmdline)?;
    if exit_code != 0 {
        println!("nix-ninja-task: Failed with exit code {exit_code}");
        std::process::exit(exit_code);
    }

    create_missing_outputs(&outputs)?;

    // Fix ELF RPATH to ensure it's linked against /nix/store paths rather
    // than relative path binaries in the build dir.
    patchelf::fix_rpaths(cli.store_dir.to_path(), &outputs)?;

    // Outputs must be created in build directory and then copied out because
    // ninja build rules can have implicit outputs that we have no way of
    // knowing. For example, a custom command that doesn't leverage the `$out`
    // implicit variable in the ninja evaluation context.
    println!(
        "nix-ninja-task: Finished! Copying {} build outputs to derivation output paths",
        outputs.len(),
    );
    copy_outputs_to_placeholders(&cli.store_dir, &outputs)?;

    if let Some(dir) = &cli.materialize {
        let root = fs::canonicalize(dir)?;
        materialize_store_symlinks(cli.store_dir.to_path(), &root, &root)?;
        patchelf::fix_installed_rpaths(cli.store_dir.to_path(), &root, &input_store_paths)?;
    }

    Ok(())
}

/// Copies a directory tree, keeping symlinks and making everything writable,
/// because the copy is the working tree of the command.
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_tree(&from, &to)?;
        } else if file_type.is_symlink() {
            symlink(fs::read_link(&from)?, &to)?;
        } else {
            fs::copy(&from, &to)?;
            let mut permissions = fs::metadata(&to)?.permissions();
            permissions.set_mode(permissions.mode() | 0o200);
            fs::set_permissions(&to, permissions)?;
        }
    }
    Ok(())
}

/// Replaces symlinks under `dir` that point into the store outside of `root`
/// with copies of their targets.
///
/// Inputs are symlinks into the store, and tools like `cmake --install` copy
/// a symlink as a symlink. The result must contain the files themselves.
/// Symlinks within `root`, such as `libfoo.so -> libfoo.so.1`, stay.
fn materialize_store_symlinks(store_dir: &Path, root: &Path, dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.is_symlink() {
            let Ok(target) = fs::canonicalize(&path) else {
                continue;
            };
            if !target.starts_with(store_dir) || target.starts_with(root) {
                continue;
            }
            fs::remove_file(&path)?;
            if target.is_dir() {
                copy_tree(&target, &path)?;
            } else {
                fs::copy(&target, &path)?;
            }
        } else if metadata.is_dir() {
            materialize_store_symlinks(store_dir, root, &path)?;
        }
    }
    Ok(())
}

/// Creates an empty file for each output the command didn't produce.
///
/// Ninja doesn't require a command to produce its outputs. CMake, for
/// example, declares an output for every custom target that never exists.
/// A derivation output must exist, though. A symlink whose target doesn't
/// exist counts as missing too, because its target can't be copied.
fn create_missing_outputs(outputs: &[DerivedFile]) -> Result<()> {
    for output in outputs {
        let path = &output.build_path;
        if path.exists() {
            continue;
        }
        if fs::symlink_metadata(path).is_ok() {
            fs::remove_file(path)?;
        }
        println!(
            "nix-ninja-task: The command didn't produce {}, creating it empty",
            path.display()
        );
        fs::write(path, b"")?;
    }
    Ok(())
}

fn copy_outputs_to_placeholders(store_dir: &StoreDir, outputs: &[DerivedFile]) -> Result<()> {
    for output in outputs {
        let target_path = output.absolute_path(store_dir);
        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&output.build_path, &target_path)?;
    }
    Ok(())
}

fn create_output_dirs(outputs: &Vec<DerivedFile>) -> Result<()> {
    let mut dirs: Vec<&std::path::Path> = Vec::new();
    for output in outputs {
        if let Some(parent) = output.build_path.parent() {
            if dirs.contains(&parent) {
                continue;
            }
            std::fs::create_dir_all(parent)?;
            dirs.push(parent);
        }
    }
    Ok(())
}

fn spawn_process(cmdline: &str) -> Result<i32> {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", cmdline])
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .envs(env::vars());

    let output = cmd.status()?;
    Ok(output.code().unwrap_or(1))
}
