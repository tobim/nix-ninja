use crate::build::{self, BuildConfig, BuildOutput};
use crate::collect::{self, Collect};
use crate::local;
use crate::stats;
use crate::subtool::dynamic_task;
use anyhow::{anyhow, Context as _, Result};
use clap::Parser;
use harmonia_store_derivation::derivation::OutputPathName;
use harmonia_store_derivation::derived_path::{OutputName, SingleDerivedPath};
use harmonia_store_path::{StoreDir, StorePath};
use nix_builder_rpc_client::{aterm, BuilderRpcClient};
use nix_ninja_task::derived_file::DerivedFile;
use std::sync::Arc;
use std::{
    env,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(
    author,
    disable_version_flag = true,
    about = "nix-ninja: Incremental compilation of Ninja build files via Nix Dynamic Derivations"
)]
pub struct Cli {
    /// Change to DIR before doing anything else
    #[arg(short = 'C')]
    pub dir: Option<PathBuf>,

    /// Specify input build file [default=build.ninja]
    #[arg(short = 'f', default_value = "build.ninja")]
    pub build_filename: PathBuf,

    /// Run a subtool (use '-t list' to list subtools)
    #[arg(short = 't')]
    pub tool: Option<String>,

    /// Run N jobs in parallel (0 means infinity)
    #[arg(short = 'j', default_value = "0", hide = true)]
    pub jobs: usize,

    /// Do not start new jobs if the load average is greater than N
    #[arg(short = 'l', default_value = "0.0", hide = true)]
    pub load_average: f64,

    /// Show all command lines while building
    #[arg(short = 'v', long = "verbose", default_value = "false")]
    pub verbose: bool,

    /// Print ninja version
    #[arg(long = "version", default_value = "false")]
    pub print_version: bool,

    /// Specify the Nix store directory
    #[arg(long = "store-dir", default_value = "/nix/store", env = "NIX_STORE")]
    pub store_dir: StoreDir,

    #[arg(long, default_value = "false", env = "NIX_NINJA_DRV", hide = true)]
    pub is_output_derivation: bool,

    /// Discover the includes of every generated header a compile step uses,
    /// not only of a generated source it compiles
    #[arg(
        long,
        default_value = "false",
        env = "NIX_NINJA_SCAN_GENERATED_HEADERS",
        hide = true
    )]
    pub scan_generated_headers: bool,

    /// Inside a derivation, collect the files of all targets into one output
    #[arg(long, default_value = "false", env = "NIX_NINJA_COLLECT", hide = true)]
    pub collect: bool,

    /// Inside a derivation, run COMMAND in the build tree with every built
    /// file to fill the output `$out`, e.g. `cmake --install . --prefix "$out"`
    #[arg(long, value_name = "COMMAND", env = "NIX_NINJA_INSTALL", hide = true)]
    pub install: Option<String>,

    /// Target to build (only used with certain subtools)
    #[arg(trailing_var_arg = true)]
    pub targets: Vec<String>,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();

    if cli.print_version {
        // For compatibility with meson, it expects >= 1.8.2.
        println!("1.8.2");
        return Ok(());
    }

    // Change directory if specified
    if let Some(dir) = &cli.dir {
        std::env::set_current_dir(dir)
            .with_context(|| format!("set_current_dir({})", dir.display()))?;
    }
    let build_dir = std::env::current_dir().context("current_dir")?;

    // Handle subtool if specified
    if let Some(tool) = cli.tool.clone() {
        return subtool(&build_dir, &cli.store_dir, &tool, cli.targets.clone());
    }

    if !cli.is_output_derivation && (cli.collect || cli.install.is_some()) {
        return Err(anyhow!(
            "collecting and installing work only inside a derivation"
        ));
    }

    let rpc_client = Arc::new(BuilderRpcClient::connect_from_env()?);
    let output = stats::time("build graph (wall clock)", || {
        build(&cli, &build_dir, &rpc_client)
    })?;
    stats::report();
    if cli.is_output_derivation {
        let final_drv = if let Some(command) = &cli.install {
            collect::collect_derivation(
                &rpc_client,
                &cli.store_dir,
                &build_dir,
                &output.built,
                Collect::Install { command },
            )?
        } else if cli.collect {
            collect::collect_derivation(
                &rpc_client,
                &cli.store_dir,
                &build_dir,
                &output.targets,
                Collect::Copy,
            )?
        } else {
            building_drv(single_file(&cli.targets, &output.targets)?)?
        };
        submit_outer_output(&cli.store_dir, &final_drv, &rpc_client)?;
    } else {
        local::symlink_derived_files(&rpc_client, &cli.store_dir, &build_dir, &output.targets)?;
    }
    Ok(())
}

/// Returns the derivation that builds a file.
fn building_drv(derived_file: &DerivedFile) -> Result<StorePath> {
    // When the last step needed dependency discovery, the derivation that
    // builds the file is itself an output of the discovery derivation, so
    // there is no fixed derivation to submit.
    if let SingleDerivedPath::Built { drv_path, .. } = &derived_file.derived_path {
        if !matches!(**drv_path, SingleDerivedPath::Opaque(_)) {
            return Err(anyhow!(
                "{} is built by a derivation that only exists after dependency \
                 discovery, so it can't be the output of the outer derivation",
                derived_file.build_path.display()
            ));
        }
    }
    Ok(derived_file.derived_path.root_path().clone())
}

fn single_file<'a>(
    targets: &[String],
    derived_files: &'a [DerivedFile],
) -> Result<&'a DerivedFile> {
    match derived_files {
        [derived_file] => Ok(derived_file),
        _ => Err(anyhow!(
            "targets {targets:?} resolve to {} files, but exactly one is supported here",
            derived_files.len()
        )),
    }
}

/// builder-rpc-v0 requires the submitted path's name to match the caller's
/// `outputPathName`; legacy mode copies the drv into `$out`.
fn submit_outer_output(
    store_dir: &StoreDir,
    final_drv: &StorePath,
    rpc_client: &Arc<BuilderRpcClient>,
) -> Result<()> {
    let final_drv_path = final_drv.to_absolute_path(store_dir);

    let outer_name = env::var("name")
        .map_err(|_| anyhow!("Expected $name to be set inside the outer derivation"))?
        .parse()
        .context("parsing $name as a store path name")?;
    let output_name = OutputName::default();
    let canonical_name = OutputPathName {
        drv_name: &outer_name,
        output_name: &output_name,
    }
    .to_string();
    let bytes = rpc_client.clone_drv(final_drv).ok_or_else(|| {
        anyhow!(
            "final drv {} not in uploaded_drvs cache",
            final_drv_path.display()
        )
    })?;
    let renamed = rpc_client
        .add_to_store_text(&canonical_name, &bytes)
        .with_context(|| format!("re-uploading drv as {canonical_name}"))?;
    rpc_client
        .submit_output(&SingleDerivedPath::Opaque(renamed), &OutputName::default())
        .context("submitting outer output")?;
    Ok(())
}

fn build(cli: &Cli, build_dir: &Path, rpc_client: &Arc<BuilderRpcClient>) -> Result<BuildOutput> {
    let config = BuildConfig {
        build_dir: build_dir.to_path_buf(),
        store_dir: cli.store_dir.clone(),
        is_output_derivation: cli.is_output_derivation,
        scan_generated_headers: cli.scan_generated_headers,
    };

    build::build(
        cli.build_filename
            .to_str()
            .context("Filename was not valid UTF-8")?,
        cli.targets.clone(),
        config,
        rpc_client,
    )
    .with_context(|| {
        format!(
            "building targets {:?} from {}",
            cli.targets,
            cli.build_filename.display()
        )
    })
}

fn subtool(
    build_dir: &Path,
    store_dir: &StoreDir,
    subtool_name: &str,
    targets: Vec<String>,
) -> Result<()> {
    match subtool_name {
        "list" => {
            println!("nix-ninja subtools:");
            println!("  drv           show Nix derivation generated for a target");
            println!("  dynamic-task  generate task derivation from task + discovered deps");
            Ok(())
        }
        "drv" => {
            let cli = Cli::parse();
            let rpc_client = Arc::new(BuilderRpcClient::connect_from_env()?);
            let output = build(&cli, build_dir, &rpc_client)?;
            let derived_file = single_file(&cli.targets, &output.targets)?;
            let drv_path = derived_file.derived_path.root_path();
            let bytes = rpc_client.clone_drv(drv_path).ok_or_else(|| {
                anyhow!(
                    "drv {} not in uploaded_drvs cache",
                    drv_path.to_absolute_path(store_dir).display()
                )
            })?;
            let name = drv_path
                .name()
                .as_ref()
                .strip_suffix(".drv")
                .unwrap_or(drv_path.name().as_ref())
                .parse()
                .context("deriving name from drv store path")?;
            let drv = aterm::parse_derivation_aterm(store_dir, &bytes, name)
                .map_err(|e| anyhow!("parsing drv aterm: {e}"))?;
            // Mimic `nix derivation show`: a JSON object keyed by drv path.
            let shown = serde_json::json!({
                drv_path.to_absolute_path(store_dir).display().to_string(): drv,
            });
            println!("{}", serde_json::to_string_pretty(&shown)?);
            Ok(())
        }
        "dynamic-task" => dynamic_task::run(store_dir, targets),
        // Meson compatibility tools.
        "restat" | "clean" | "cleandead" | "compdb" => {
            // TODO: Implement what's necessary, I think only compdb needs to
            // work and the rest can no-op.
            Ok(())
        }
        _ => {
            anyhow::bail!(
                "Unknown subtool '{subtool_name}'. Use '-t list' to get a list of available subtools."
            );
        }
    }
}
