//! Collects the files of a build into one output, optionally by running an
//! install command in a recreated build tree.

use crate::task::{extract_store_paths, output_location, store_path_regex, Tools};
use anyhow::{anyhow, Context as _, Result};
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::derivation::{Derivation, DerivationOutput};
use harmonia_store_derivation::derived_path::{OutputName, SingleDerivedPath};
use harmonia_store_derivation::placeholder::Placeholder;
use harmonia_store_path::{StoreDir, StorePath};
use nix_builder_rpc_client::BuilderRpcClient;
use nix_ninja_task::derived_file::DerivedFile;
use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;

/// How to turn the built files into the output.
pub enum Collect<'a> {
    /// Copy the files to their build paths below the output.
    Copy,
    /// Run a command in the build directory with `$out` set to the output.
    Install { command: &'a str },
}

/// Writes a derivation whose `out` output contains the collected files and
/// returns its store path.
///
/// For [`Collect::Install`], the derivation recreates the source tree at its
/// original absolute path as it was after configuring, because generated
/// install scripts refer to files by absolute path. `files` are linked into
/// the build directory on top of it.
pub fn collect_derivation(
    rpc_client: &Arc<BuilderRpcClient>,
    store_dir: &StoreDir,
    build_dir: &Path,
    files: &[DerivedFile],
    collect: Collect,
) -> Result<StorePath> {
    let tools = Tools::new(store_dir)?;
    let placeholder = Placeholder::standard_output(&OutputName::from_str("out")?)
        .render()
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow!("output placeholder was not UTF-8"))?;

    let mut drv = Derivation::new(
        "ninja-collect".parse()?,
        b"x86_64-linux"[..].into(),
        format!(
            "{}/bin/nix-ninja-task",
            store_dir.display(&tools.nix_ninja_task)
        )
        .into_bytes()
        .into(),
    );

    let cmdline = match collect {
        Collect::Copy => {
            // Each file goes where its task output holds it, so a file
            // outside the build directory can't escape the output.
            let mut steps = Vec::new();
            for file in files {
                let path = file
                    .build_path
                    .to_str()
                    .context("build path was not UTF-8")?;
                let location = output_location(&file.build_path);
                let location = location.to_str().context("build path was not UTF-8")?;
                let dest = format!("\"$out\"/{}", shell_words::quote(location));
                steps.push(format!(
                    "mkdir -p \"$(dirname {dest})\" && cp -L -- {} {dest}",
                    shell_words::quote(path)
                ));
            }
            steps.insert(0, r#"mkdir -p "$out""#.to_string());
            steps.join(" && ")
        }
        Collect::Install { command } => {
            let source_dir = build_dir
                .parent()
                .ok_or_else(|| anyhow!("build directory has no parent"))?;
            // Nothing was built in the build directory itself, so this is the
            // state after configuring.
            let source = rpc_client
                .add_to_store_nar("source", source_dir)
                .with_context(|| format!("uploading {}", source_dir.display()))?;
            drv.inputs.insert(SingleDerivedPath::Opaque(source.clone()));
            let build_dir = build_dir
                .to_str()
                .context("build directory was not UTF-8")?;
            drv.args
                .push(format!("--build-dir={build_dir}").into_bytes().into());
            drv.args.push(
                format!("--source={}", store_dir.display(&source))
                    .into_bytes()
                    .into(),
            );
            drv.args
                .push(format!("--materialize={placeholder}").into_bytes().into());
            command.to_string()
        }
    };

    let store_regex = store_path_regex(store_dir)?;
    for store_path in extract_store_paths(store_dir, &store_regex, &cmdline)? {
        drv.inputs.insert(SingleDerivedPath::Opaque(store_path));
    }
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.coreutils.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.patchelf.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix_ninja_task.clone()));

    let mut inputs = Vec::new();
    for file in files {
        drv.inputs.insert(file.derived_path.clone());
        inputs.push(file.to_encoded(store_dir));
    }
    inputs.sort();
    inputs.dedup();

    drv.args
        .push(b"--description=Collecting outputs"[..].into());
    drv.args.push(cmdline.into_bytes().into());
    drv.env.insert(
        b"NIX_NINJA_INPUTS"[..].into(),
        inputs.join(" ").into_bytes().into(),
    );
    drv.env.insert(
        b"passAsFile"[..].into(),
        nix_ninja_task::PASS_LISTS_AS_FILES.as_bytes().into(),
    );
    drv.env.insert(
        b"PATH"[..].into(),
        format!(
            "{}/bin:{}/bin",
            store_dir.display(&tools.coreutils),
            store_dir.display(&tools.patchelf)
        )
        .into_bytes()
        .into(),
    );
    drv.env
        .insert(b"out"[..].into(), placeholder.into_bytes().into());
    drv.outputs.insert(
        "out".parse()?,
        DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(
            harmonia_utils_hash::Algorithm::SHA256,
        )),
    );

    Ok(rpc_client.add_drv_to_store(store_dir, &drv)?)
}
