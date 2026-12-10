use crate::local;
use crate::relative_from::relative_from;
use crate::stats;
use crate::subtool::dynamic_task;
use anyhow::{anyhow, Context, Error, Result};
use deps_infer::c_include_parser;
use harmonia_store_content_address::ContentAddressMethodAlgorithm;
use harmonia_store_derivation::derivation::{Derivation, DerivationOutput};
use harmonia_store_derivation::derived_path::{OutputName, SingleDerivedPath};
use harmonia_store_derivation::placeholder::Placeholder;
use harmonia_store_path::{StoreDir, StorePath};
use n2::{
    canon,
    graph::{self, Build, BuildDependencies, BuildId, FileId},
};
use nix_builder_rpc_client::BuilderRpcClient;
use nix_ninja_task::derived_file::DerivedFile;
use nix_ninja_task::{PASS_LISTS_AS_FILES, TASK_BUILD_DIR};
use regex::Regex;
use sha2::{Digest, Sha256};
use std::str::FromStr;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    env, fs,
    ops::Deref,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
    sync::{mpsc, Arc, Condvar, LazyLock, Mutex},
};
use walkdir::WalkDir;
use which::which;

#[derive(Clone)]
pub struct Tools {
    pub cc: StorePath,
    pub coreutils: StorePath,
    pub nix: StorePath,
    pub nix_ninja: StorePath,
    pub nix_ninja_task: StorePath,
    pub patchelf: StorePath,
}

impl Tools {
    pub fn new(store_dir: &StoreDir) -> Result<Self> {
        Ok(Tools {
            cc: which_store_path(store_dir, "cc")?,
            coreutils: which_store_path(store_dir, "coreutils")?,
            nix: which_store_path(store_dir, "nix")?,
            nix_ninja: which_store_path(store_dir, "nix-ninja")?,
            nix_ninja_task: which_store_path(store_dir, "nix-ninja-task")?,
            patchelf: which_store_path(store_dir, "patchelf")?,
        })
    }
}

/// Task represents a fully evaluated Ninja build target.
///
/// A task contains all the context to generate a Nix derivation for the build
/// target.
#[derive(Clone)]
struct Task {
    system: String,
    wrapper_vars: HashMap<String, String>,
    input_srcs: Vec<StorePath>,

    build_dir: PathBuf,
    build_deps: BuildDependencies,
    store_dir: StoreDir,

    /// The command as the task runs it.
    cmdline: Option<String>,
    /// The command with paths relative to the build directory, for scanning
    /// its includes from here.
    scan_cmdline: Option<String>,
    desc: Option<String>,
    deps: Option<String>,

    inputs: Vec<DerivedFile>,
    /// The build path of each output file. Aliases of the same file share
    /// a build path.
    output_paths: Vec<(FileId, PathBuf)>,
    /// The distinct build paths of the outputs.
    outputs: Vec<PathBuf>,
    /// The build paths of the files the step names explicitly, such as the
    /// source a compile step compiles.
    explicit_inputs: HashSet<PathBuf>,
    /// Store paths the task already has through `input_srcs`.
    environment_paths: Arc<HashSet<StorePath>>,
}

impl Deref for Task {
    type Target = BuildDependencies;

    fn deref(&self) -> &Self::Target {
        &self.build_deps
    }
}

/// BuildResult is the output of a Task.
pub struct BuildResult {
    pub bid: BuildId,
    pub derived_path: Option<SingleDerivedPath>,
    pub derived_files: Vec<(FileId, DerivedFile)>,
    pub err: Option<Error>,
}

#[derive(Clone)]
pub struct RunnerConfig {
    pub system: String,
    pub build_dir: PathBuf,
    pub store_dir: StoreDir,
    pub is_output_derivation: bool,
    /// Discover the includes of every generated input of a compile step,
    /// not only of a generated source it compiles.
    pub scan_generated_headers: bool,
}

/// Runner is an async runtime that spawns threads for each task.
pub struct Runner {
    pub derived_files: HashMap<FileId, DerivedFile>,
    /// Outputs of phony builds, each resolved to the files it stands for.
    pub phony_files: HashMap<FileId, Vec<DerivedFile>>,
    build_dir_inputs: HashMap<FileId, DerivedFile>,
    /// The build paths of the outputs of link steps, such as executables.
    linked_outputs: HashSet<PathBuf>,

    tx: mpsc::Sender<BuildResult>,
    /// Limits how many steps are written at once.
    workers: Arc<Semaphore>,
    rx: mpsc::Receiver<BuildResult>,
    tools: Tools,
    rpc_client: Arc<BuilderRpcClient>,
    config: RunnerConfig,
    wrapper_vars: HashMap<String, String>,
    /// The store paths in the compiler wrapper's environment.
    wrapper_store_paths: Arc<HashSet<StorePath>>,
    /// A store path that refers to all of `wrapper_store_paths`.
    environment: StorePath,
    store_regex: Regex,
}

impl Runner {
    pub fn new(
        tools: Tools,
        rpc_client: Arc<BuilderRpcClient>,
        config: RunnerConfig,
    ) -> Result<Self> {
        let store_regex = store_path_regex(&config.store_dir)?;

        let mut wrapper_vars = HashMap::new();
        for (key, value) in env::vars() {
            // NIX_CFLAGS_LINK carries the flags the wrapper adds when it
            // links, such as `-fuse-ld=mold` from `useMoldLinker`.
            if key.starts_with("NIX_CFLAGS_COMPILE")
                || key.starts_with("NIX_CFLAGS_LINK")
                || key.starts_with("NIX_LDFLAGS")
                || key.starts_with("NIX_CC_WRAPPER")
                || key.starts_with("NIX_BINTOOLS_WRAPPER")
            {
                wrapper_vars.insert(key, value);
            }
        }

        // Remove -frandom-seed from NIX_CFLAGS_COMPILE* as we'll calculate it
        // per task derivation. Otherwise this will be different every time
        // breaking incrementality.
        for (key, value) in wrapper_vars.iter_mut() {
            if key.starts_with("NIX_CFLAGS_COMPILE") {
                *value = remove_frandom_seed(value);
            }
        }

        // Extract store paths from wrapper variables once
        let mut wrapper_store_paths = HashSet::new();
        for value in wrapper_vars.values() {
            let found_store_paths = extract_store_paths(&config.store_dir, &store_regex, value)?;
            wrapper_store_paths.extend(found_store_paths);
        }

        // Every task needs the packages in the compiler wrapper's
        // environment, often more than a hundred. Tasks refer to them through
        // one store path that refers to all of them, because the daemon's
        // cost of writing a derivation grows with its references. The task's
        // sandbox still contains their closure.
        let mut listing: Vec<String> = wrapper_store_paths
            .iter()
            .map(|p| config.store_dir.display(p).to_string())
            .collect();
        listing.sort();
        let environment = rpc_client.add_to_store_text_with_references(
            "nix-ninja-environment",
            listing.join("\n").as_bytes(),
            &wrapper_store_paths.iter().cloned().collect(),
        )?;

        let (tx, rx) = mpsc::channel();
        Ok(Runner {
            derived_files: HashMap::new(),
            phony_files: HashMap::new(),
            // Writing a step mostly waits for the daemon, so allow as many as
            // the connection pool to it.
            workers: Arc::new(Semaphore::new(
                std::thread::available_parallelism().map_or(4, |n| n.get() + 1),
            )),
            build_dir_inputs: HashMap::new(),
            linked_outputs: HashSet::new(),
            tx,
            rx,
            tools,
            rpc_client,
            config,
            wrapper_vars,
            wrapper_store_paths: Arc::new(wrapper_store_paths),
            environment,
            store_regex,
        })
    }

    // Build systems like Meson may generate files via `configure_file` that are
    // not listed as implicit inputs in the build.ninja file. So we must read
    // the build directory and consider them implict inputs for all tasks.
    pub fn read_build_dir(&mut self, files: &mut graph::GraphFiles) -> Result<()> {
        let mut relative_paths = Vec::new();
        for entry in WalkDir::new(&self.config.build_dir)
            .into_iter()
            .filter_entry(|e| !is_configure_internal(e.file_name()))
        {
            let entry = entry?;
            if entry.file_type().is_file() {
                let relative = entry.path().strip_prefix(&self.config.build_dir)?;
                relative_paths.push(relative.to_path_buf());
            }
        }
        if relative_paths.is_empty() {
            return Ok(());
        }

        // Every task gets all of these files, so upload them as one
        // directory: a task then refers to one store path instead of one per
        // file, which makes writing its derivation cheaper.
        let staging = env::temp_dir().join(format!("nix-ninja-build-dir-{}", std::process::id()));
        for relative in &relative_paths {
            let dest = staging.join(relative);
            if let Some(parent) = dest.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(self.config.build_dir.join(relative), &dest)?;
        }
        let uploaded = stats::time("upload a file", || {
            self.rpc_client.add_to_store_nar("build-dir", &staging)
        });
        fs::remove_dir_all(&staging)?;
        let store_path = uploaded?;

        for relative in relative_paths {
            let derived_file = DerivedFile {
                derived_path: SingleDerivedPath::Opaque(store_path.clone()),
                build_path: relative.clone(),
                rel_path: Some(relative),
            };
            let fid = self.add_derived_file(files, derived_file.clone());
            self.build_dir_inputs.insert(fid, derived_file);
        }
        Ok(())
    }

    pub fn start(
        &mut self,
        files: &mut graph::GraphFiles,
        bid: BuildId,
        build: &Build,
    ) -> Result<()> {
        let tx = self.tx.clone();

        // Phony builds have no command, so they get no derivation. Their
        // outputs stand for the union of their inputs.
        if build.cmdline.is_none() {
            self.resolve_phony(files, build)?;
            let _ = tx.send(BuildResult {
                bid,
                derived_path: None,
                derived_files: Vec::new(),
                err: None,
            });
            return Ok(());
        }

        let tools = self.tools.clone();
        let task = self.new_task(files, build)?;

        let config = self.config.clone();
        let rpc_client = self.rpc_client.clone();
        let permit = self.workers.acquire();
        std::thread::spawn(move || {
            let _permit = permit;
            let (derived_path, err) =
                match build_task_derivation(tools.clone(), &rpc_client, task.clone()) {
                    Ok(drv) => match handle_derivation_result(
                        tools.clone(),
                        &rpc_client,
                        task.clone(),
                        drv.clone(),
                        &config,
                    ) {
                        Ok(final_derived_path) => (Some(final_derived_path), None),
                        Err(err) => (None, Some(err.context(format!("Failed to handle derivation result for task (derivation: {})\nDerivation JSON:\n{}", drv.name, serde_json::to_string_pretty(&drv).unwrap_or_else(|_| "Failed to serialize derivation".to_string()))))),
                    },
                    Err(err) => (None, Some(err.context("Failed to build task derivation for task".to_string()))),
                };

            // Create DerivedFiles for all outputs if successful
            let derived_files = if let Some(ref final_derived_path) = derived_path {
                task.output_paths
                    .iter()
                    .map(|(fid, path)| {
                        (
                            *fid,
                            new_built_file(final_derived_path.clone(), path.clone()),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };

            let result = BuildResult {
                bid,
                derived_path,
                derived_files,
                err,
            };
            let _ = tx.send(result);
        });

        Ok(())
    }

    pub fn wait(&mut self, files: &mut graph::GraphFiles) -> Result<BuildId> {
        let result = self.rx.recv().unwrap();
        if let Some(err) = result.err {
            eprintln!("Error: {err}");

            eprintln!("Caused by:");
            for cause in err.chain().skip(1) {
                eprintln!("    {cause}");
            }

            eprintln!("Backtrace: {}", err.backtrace());

            let debug_info = if let Some(derived_path) = &result.derived_path {
                format!(
                    "derivation: {}",
                    self.config.store_dir.display(derived_path)
                )
            } else {
                format!("build_id: {:?}", result.bid)
            };

            return Err(anyhow!(
                "Failed to build task derivation for {}: {}",
                debug_info,
                err
            ));
        }

        for (fid, derived_file) in result.derived_files {
            self.add_derived_file(files, derived_file.clone());
            // An alias, such as CMake's absolute path for an output, refers
            // to the same file.
            self.derived_files.entry(fid).or_insert(derived_file);
        }

        Ok(result.bid)
    }

    fn add_derived_file(
        &mut self,
        files: &mut graph::GraphFiles,
        derived_file: DerivedFile,
    ) -> FileId {
        let path_str = derived_file.build_path.to_string_lossy().into_owned();
        let fid = match files.lookup(&path_str) {
            Some(fid) => fid,
            None => files.id_from_canonical(path_str),
        };

        self.derived_files.entry(fid).or_insert(derived_file);

        fid
    }

    /// Resolves an input of a build to the files that must be present in the
    /// task's build directory.
    ///
    /// A phony output resolves to the files it stands for, which may be none.
    /// A source file is uploaded to the store on first use.
    fn resolve_input(
        &mut self,
        files: &mut graph::GraphFiles,
        fid: FileId,
    ) -> Result<Vec<DerivedFile>> {
        if let Some(resolved) = self.phony_files.get(&fid) {
            return Ok(resolved.clone());
        }
        if let Some(derived_file) = self.derived_files.get(&fid) {
            return Ok(vec![derived_file.clone()]);
        }

        let file = &files.by_id[fid];
        if file.name.starts_with(&self.config.store_dir.to_string()) {
            // TODO: Perhaps need to add this as inputSrc? But will also have
            // to change DerivedFile to have source Option<PathBuf>, because
            // we don't want it to be added to $NIX_NINJA_INPUTS.
            return Ok(Vec::new());
        }

        // Ninja accepts a directory as an input and only compares its mtime.
        // A task can't use a directory that no build produces, so skip it
        // instead of copying the whole tree into the store.
        if Path::new(&file.name).is_dir() {
            return Ok(Vec::new());
        }

        let input = new_opaque_file(
            &self.rpc_client,
            &self.config.build_dir,
            file.name.clone().into(),
        )?;
        self.add_derived_file(files, input.clone());
        // CMake names sources by absolute path, which differs from the
        // relative build path the file was added under. Remember it under
        // the name the graph uses too, so it is uploaded only once.
        self.derived_files
            .entry(fid)
            .or_insert_with(|| input.clone());
        Ok(vec![input])
    }

    /// Uploads files that no build produces, such as sources, in parallel.
    ///
    /// Steps are prepared one at a time, so uploading their inputs while
    /// preparing them would upload one file at a time. Afterwards,
    /// `resolve_input` finds these files already uploaded. Files that fail to
    /// upload here fail again when a step needs them, with that step's
    /// context.
    pub fn upload_sources(&mut self, files: &mut graph::GraphFiles, fids: Vec<FileId>) {
        let store_dir = self.config.store_dir.to_string();
        let mut seen = HashSet::new();
        let jobs: Vec<(FileId, String)> = fids
            .into_iter()
            .filter(|fid| seen.insert(*fid) && !self.derived_files.contains_key(fid))
            .map(|fid| (fid, files.by_id[fid].name.clone()))
            .filter(|(_, name)| !name.starts_with(&store_dir) && !Path::new(name).is_dir())
            .collect();

        let next = AtomicUsize::new(0);
        let uploaded = Mutex::new(Vec::new());
        // As many as the connection pool to the daemon allows at once.
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get() + 1);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    while let Some((fid, name)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                        let path = PathBuf::from(name);
                        if let Ok(file) =
                            new_opaque_file(&self.rpc_client, &self.config.build_dir, path)
                        {
                            uploaded.lock().unwrap().push((*fid, file));
                        }
                    }
                });
            }
        });

        for (fid, file) in uploaded.into_inner().unwrap() {
            self.add_derived_file(files, file.clone());
            self.derived_files.entry(fid).or_insert(file);
        }
    }

    /// Records what the outputs of a phony build stand for.
    ///
    /// Like ninja, a phony build without inputs whose output exists on disk
    /// refers to that file, so it is left for `resolve_input` to upload.
    fn resolve_phony(&mut self, files: &mut graph::GraphFiles, build: &Build) -> Result<()> {
        let mut resolved: HashMap<PathBuf, DerivedFile> = HashMap::new();
        for fid in build.ordering_ins() {
            for input in self.resolve_input(files, *fid)? {
                resolved.insert(input.build_path.clone(), input);
            }
        }
        let mut resolved: Vec<DerivedFile> = resolved.into_values().collect();
        resolved.sort_by(|a, b| a.build_path.cmp(&b.build_path));

        for fid in build.outs() {
            if resolved.is_empty() {
                let path = self.config.build_dir.join(&files.by_id[*fid].name);
                if path.exists() {
                    continue;
                }
            }
            self.phony_files.insert(*fid, resolved.clone());
        }
        Ok(())
    }

    fn new_task(&mut self, files: &mut graph::GraphFiles, build: &Build) -> Result<Task> {
        // Explicit and implicit inputs are linked into the derivation's source
        // directory, and so are order-only inputs the command may read.
        let mut input_set: HashMap<PathBuf, DerivedFile> = HashMap::new();
        for fid in build.dirtying_ins() {
            for input in self.resolve_input(files, *fid)? {
                input_set.insert(input.build_path.clone(), input);
            }
        }
        // Ninja doesn't run a step again when only an order-only input
        // changed. A compile step that reports its dependencies in a depfile
        // reads an order-only input only if it includes it, which needs a
        // header. Leaving out the others, such as a generated source of the
        // same target, keeps the step's derivation the same when they change.
        // A step that links produces no header, even without an extension,
        // such as an executable that CMake orders before the objects of a
        // target depending on it.
        let reads_only_headers = build.deps.as_deref() == Some("gcc");
        for fid in &build.ordering_ins()[build.dirtying_ins().len()..] {
            for input in self.resolve_input(files, *fid)? {
                if reads_only_headers
                    && (!may_be_header(&input.build_path)
                        || self.linked_outputs.contains(&input.build_path))
                {
                    continue;
                }
                input_set.entry(input.build_path.clone()).or_insert(input);
            }
        }
        let mut explicit_inputs = HashSet::new();
        for fid in build.explicit_ins() {
            for input in self.resolve_input(files, *fid)? {
                explicit_inputs.insert(input.build_path);
            }
        }
        let links = explicit_inputs.iter().any(|path| is_link_input(path));

        // CMake also declares outputs by their absolute path, for example
        // `build gen.h | /abs/build/gen.h`. Tasks run in another directory, so
        // map absolute outputs to their path relative to the build directory.
        let mut output_paths: Vec<(FileId, PathBuf)> = Vec::new();
        let mut outputs: Vec<PathBuf> = Vec::new();
        for fid in build.outs() {
            let name = PathBuf::from(&files.by_id[*fid].name);
            let path = if name.is_absolute() {
                relative_from(&name, &self.config.build_dir).unwrap_or(name)
            } else {
                name
            };
            if !outputs.contains(&path) {
                outputs.push(path.clone());
            }
            output_paths.push((*fid, path));
        }
        if links {
            self.linked_outputs.extend(outputs.iter().cloned());
        }

        // Meson resolves `files(...)` in custom_target commands to absolute
        // paths at configure time, and CMake uses absolute paths throughout.
        // Tasks run in another build directory, with inputs symlinked at
        // their build-dir-relative locations, so move in-tree absolute paths
        // there. They stay absolute, because commands may `cd` elsewhere.
        let cmdline = build.cmdline.as_ref().map(|cmdline| {
            let cmdline =
                relocate_cmdline(cmdline, &self.config.build_dir, Path::new(TASK_BUILD_DIR));
            normalize_parent_dirs(&cmdline)
        });
        // Here, in-tree files are found relative to the build directory
        // (mirroring `relative_from` in `new_opaque_file`).
        let scan_cmdline = build
            .cmdline
            .as_ref()
            .map(|cmdline| relativize_cmdline(cmdline, &self.config.build_dir));

        // TODO: Can we avoid this? Technically the build rule isn't complete.
        //
        // The command may reference a file pre-generated by the configuration
        // step. We tracked files that existed in the build directory
        // beforehand, so we can see if there's anything that matches and add
        // it as an explicit input.
        if let Some(cmdline) = &scan_cmdline {
            let args = shell_words::split(cmdline)?;
            for arg in args {
                let Some(fid) = files.lookup(&arg) else {
                    continue;
                };
                let input = match self.derived_files.get(&fid) {
                    Some(derived_file) => derived_file,
                    None => match self.build_dir_inputs.get(&fid) {
                        Some(derived_file) => derived_file,
                        None => {
                            continue;
                        }
                    },
                };
                input_set.insert(input.build_path.clone(), input.clone());
            }
        }

        // TODO: Can we avoid this? Technically the build rule isn't complete.
        //
        // Currently need this because there are rules that depend on
        // configuration phase generated files in Cpp Nix for example
        // `src/libutil/config-util.hh` which has a command like:
        // `-Isrc/libutil -include config-util.hh`.
        //
        // One way is to parse all the includes, then add it to our search
        // path above.
        for input in self.build_dir_inputs.values() {
            input_set.insert(input.build_path.clone(), input.clone());
        }

        let mut inputs: Vec<DerivedFile> = input_set.into_values().collect();
        inputs.sort_by(|a, b| a.build_path.cmp(&b.build_path));

        // Extract store paths from cmdline and add pre-extracted wrapper store paths
        let mut input_srcs = vec![self.environment.clone()];
        if let Some(cmdline) = &cmdline {
            let found_store_paths =
                extract_store_paths(&self.config.store_dir, &self.store_regex, cmdline)?;
            input_srcs.extend(
                found_store_paths
                    .into_iter()
                    .filter(|p| !self.wrapper_store_paths.contains(p)),
            );
        }

        Ok(Task {
            system: self.config.system.clone(),
            wrapper_vars: self.wrapper_vars.clone(),
            input_srcs,
            build_dir: self.config.build_dir.clone(),
            build_deps: build.dependencies.clone(),
            store_dir: self.config.store_dir.clone(),
            cmdline,
            scan_cmdline,
            desc: build.desc.clone(),
            deps: build.deps.clone(),
            inputs,
            output_paths,
            outputs,
            explicit_inputs,
            environment_paths: self.wrapper_store_paths.clone(),
        })
    }
}

fn build_task_derivation(
    tools: Tools,
    rpc_client: &Arc<BuilderRpcClient>,
    task: Task,
) -> Result<Derivation> {
    let cmdline = match &task.cmdline {
        Some(c) => c,
        None => {
            return Err(anyhow!("Phony tasks not yet supported"));
        }
    };

    let output_names: Vec<String> = task
        .outputs
        .iter()
        .map(|path| normalize_output(&output_location(path).to_string_lossy()))
        .collect();
    let mut drv = Derivation::new(
        derivation_name(&task.outputs, &output_names).parse()?,
        task.system.clone().into_bytes().into(),
        format!(
            "{}/bin/nix-ninja-task",
            task.store_dir.display(&tools.nix_ninja_task)
        )
        .into_bytes()
        .into(),
    );
    drv.args.push(cmdline.to_string().into_bytes().into());

    if let Some(desc) = &task.desc {
        drv.args
            .push(format!("--description={desc}").into_bytes().into());
    }

    // Propagate wrapper environment variables to the task.
    for (key, value) in &task.wrapper_vars {
        let final_value = if key.starts_with("NIX_CFLAGS_COMPILE") {
            // Also add a deterministic random seed based on the task's
            // cmdline for reproducible builds.
            let deterministic_seed = generate_frandom_seed(cmdline);
            format!("{value} -frandom-seed={deterministic_seed}")
        } else {
            value.clone()
        };
        drv.env.insert(
            key.clone().into_bytes().into(),
            final_value.into_bytes().into(),
        );
    }

    // Add pre-extracted store paths from cmdline and wrapper vars
    for store_path in &task.input_srcs {
        drv.inputs
            .insert(SingleDerivedPath::Opaque(store_path.clone()));
    }

    // Needed by all tasks.
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.cc.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.coreutils.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix_ninja_task.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.patchelf.clone()));

    // Add all ninja build inputs.
    // Ordered by build path: an input's store path is a placeholder until Nix
    // resolves the derivation, which keeps the order. Ordering by placeholder
    // would change the resolved derivation whenever an input's derivation
    // changes, even when its output stays the same.
    let mut input_set: BTreeSet<(PathBuf, String)> = BTreeSet::new();
    for input in &task.inputs {
        // Declare input for derivation.
        drv.inputs.insert(input.derived_path.clone());

        // Encode input for nix-ninja-task.
        input_set.insert((input.build_path.clone(), input.to_encoded(&task.store_dir)));
    }

    // Handle when rule's dep = gcc, which means we need to find all the
    // implicit header dependencies normally handled by gcc's depfiles.
    let mut discovered_inputs: Vec<DerivedFile> = Vec::new();
    if let Some(deps) = &task.deps {
        if deps == "gcc" {
            // Only opaque inputs are processed by gcc
            let files: Vec<PathBuf> = task
                .inputs
                .iter()
                .filter_map(|input| match input.derived_path {
                    SingleDerivedPath::Opaque(_) => Some(input.build_path.clone()),
                    SingleDerivedPath::Built { .. } => None, // Will be filled in by dynamic task derivation
                })
                .collect();

            let scan_cmdline = task.scan_cmdline.as_deref().unwrap_or(cmdline);
            let (discovered_deps, discovered_store_paths) = discover_c_includes(
                rpc_client,
                &task.store_dir,
                &task.build_dir,
                scan_cmdline,
                files,
                None,
            )?;

            // Add discovered store paths as input sources only, unless the
            // environment already provides them.
            for store_path in discovered_store_paths {
                if task.environment_paths.contains(&store_path) {
                    continue;
                }
                drv.inputs
                    .insert(SingleDerivedPath::Opaque(store_path.clone()));
            }

            // Add discovered deps to NIX_NINJA_INPUTS and derivation
            let mut build_paths: HashSet<PathBuf> =
                task.inputs.iter().map(|i| i.build_path.clone()).collect();
            for derived_file in discovered_deps {
                let encoded = derived_file.to_encoded(&task.store_dir);

                // Skip files the task already has, possibly from another
                // store path, such as the bundled build directory.
                if !build_paths.insert(derived_file.build_path.clone()) {
                    continue;
                }

                input_set.insert((derived_file.build_path.clone(), encoded));
                drv.inputs.insert(derived_file.derived_path.clone());
                discovered_inputs.push(derived_file);
            }
        }
    }

    let inputs: Vec<String> = input_set.into_iter().map(|(_, encoded)| encoded).collect();

    drv.env.insert(
        b"NIX_NINJA_INPUTS"[..].into(),
        inputs.join(" ").into_bytes().into(),
    );

    // Add all ninja build outputs.
    let mut outputs: Vec<String> = Vec::new();
    for (output_path, normalized_name) in task.outputs.iter().zip(&output_names) {
        // Declare a content addressed output.
        let location = output_location(output_path);
        drv.outputs.insert(
            normalized_name.parse()?,
            DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::NixArchive(
                harmonia_utils_hash::Algorithm::SHA256,
            )),
        );

        // Create a placeholder and encode output for nix-ninja-task.
        let placeholder = Placeholder::standard_output(
            &OutputName::from_str(normalized_name).context("While creating placeholder")?,
        );
        let encoded = format!(
            "{}:{}:{}",
            placeholder.render().display(),
            output_path.display(),
            location.display(),
        );
        outputs.push(encoded);
    }
    drv.env.insert(
        b"NIX_NINJA_OUTPUTS"[..].into(),
        outputs.join(" ").into_bytes().into(),
    );
    drv.env.insert(
        b"passAsFile"[..].into(),
        PASS_LISTS_AS_FILES.as_bytes().into(),
    );

    {
        // Prepare $PATH to have coreutils.
        let mut path: Vec<String> = vec![
            format!("{}/bin", task.store_dir.display(&tools.cc)),
            format!("{}/bin", task.store_dir.display(&tools.coreutils)),
            format!("{}/bin", task.store_dir.display(&tools.patchelf)),
        ];

        let cmdline_binary = cmdline
            .split_whitespace()
            .next()
            .ok_or_else(|| anyhow!("No command found in cmdline"))?;

        // A command resolving outside the store (e.g. a `../gen.sh` script
        // from the source tree) is a task input handled by
        // `new_opaque_file` — it reaches the sandbox as an input symlink,
        // so only store binaries become inputs and PATH entries here. A
        // shell builtin, such as the `cd <dir> &&` and `: &&` that CMake
        // puts in front of commands, resolves to nothing at all.
        let cmdline_path = match which(cmdline_binary) {
            Ok(_) => which_store_path_opt(&task.store_dir, cmdline_binary)?,
            Err(_) => None,
        };
        if let Some(cmdline_path) = cmdline_path {
            drv.inputs
                .insert(SingleDerivedPath::Opaque(cmdline_path.clone()));
            path.push(format!("{}/bin", task.store_dir.display(&cmdline_path)));
        }
        drv.env
            .insert(b"PATH"[..].into(), path.join(":").into_bytes().into());
    }

    // For debugging purposes:
    // let json = serde_json::to_string_pretty(&drv)?;
    // println!("Derivation:\n{json}");

    Ok(drv)
}

// For dynamic tasks, we generate an intermediary derivation that will then
// generate the final derivation with any discovered dependencies from its
// dependencies.
//
// For example, if a task derivation depends on generated.cc, we also want
// to depend on any headers generated.cc includes but we don't know that
// without the derivation that built generated.cc also scanned for includes
// and wrote that to its $deps output.
fn build_dynamic_task_derivation(
    tools: Tools,
    rpc_client: &Arc<BuilderRpcClient>,
    store_dir: &StoreDir,
    input_drv: Derivation,
    built_inputs: Vec<DerivedFile>,
) -> Result<Derivation> {
    let mut drv = Derivation::new(
        format!("{}.drv", input_drv.name).parse()?,
        input_drv.platform.clone(),
        format!("{}/bin/nix-ninja", store_dir.display(&tools.nix_ninja))
            .into_bytes()
            .into(),
    );
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix_ninja.clone()));
    drv.inputs
        .insert(SingleDerivedPath::Opaque(tools.nix.clone()));

    // Add built inputs as dependencies so the dynamic task has access to them for scanning
    for built_input in &built_inputs {
        drv.inputs.insert(built_input.derived_path.clone());
    }

    // Encode built inputs for NIX_NINJA_INPUTS so dynamic task can process them
    // Ordered by build path, as in a task's derivation.
    let mut inputs: Vec<(&PathBuf, String)> = built_inputs
        .iter()
        .map(|input| (&input.build_path, input.to_encoded(store_dir)))
        .collect();
    inputs.sort();
    let inputs: Vec<String> = inputs.into_iter().map(|(_, encoded)| encoded).collect();
    drv.env.insert(
        b"NIX_NINJA_INPUTS"[..].into(),
        inputs.join(" ").into_bytes().into(),
    );
    drv.env.insert(
        b"passAsFile"[..].into(),
        PASS_LISTS_AS_FILES.as_bytes().into(),
    );

    drv.outputs.insert(
        "out".parse()?,
        DerivationOutput::CAFloating(ContentAddressMethodAlgorithm::Text),
    );
    drv.env.insert(
        b"out"[..].into(),
        Placeholder::standard_output(&OutputName::from_str("out")?)
            .render()
            .into_os_string()
            .into_encoded_bytes()
            .into(),
    );

    // Add the dynamic-task subtool argument
    drv.args.push(b"-t"[..].into());
    drv.args.push(b"dynamic-task"[..].into());

    // builder-rpc-v0 does not auto-export $name, but the outer-output rename needs it.
    let dyn_drv_name = format!("{}.drv", input_drv.name);
    drv.env
        .insert(b"name"[..].into(), dyn_drv_name.into_bytes().into());

    // Propagate sources to dynamic task for it discover inputs.
    let src = env::var("src").map_err(|_| anyhow!("Expected $src to be set"))?;
    drv.env
        .insert(b"src"[..].into(), src.clone().into_bytes().into());
    let src_store_path: StorePath = store_dir.parse(&src)?;
    drv.inputs
        .insert(SingleDerivedPath::Opaque(src_store_path.clone()));

    // Set up PATH to include nix binary
    let path = format!("{}/bin", store_dir.display(&tools.nix));
    drv.env.insert(b"PATH"[..].into(), path.into_bytes().into());

    // Requires extra experimental features to add our derivations.
    drv.env.insert(
        b"NIX_CONFIG"[..].into(),
        b"extra-experimental-features = nix-command ca-derivations dynamic-derivations"[..].into(),
    );

    // Require builder-rpc-v0 so the dynamic-task drv runs in a sandbox
    // where the daemon socket is bind-mounted in restricted mode (see
    // NixOS/nix#15793). nix-ninja's inside-sandbox calls then go through
    // the worker protocol's restricted allowlist instead of recursive-nix.
    drv.env.insert(
        b"requiredSystemFeatures"[..].into(),
        b"builder-rpc-v0"[..].into(),
    );

    // It only writes one derivation to the store, which is cheaper here than
    // on a remote builder, which would need a copy of `$src` too.
    drv.env
        .insert(b"preferLocalBuild"[..].into(), b"1"[..].into());

    // Serialize the derivation and add it to the nix store
    let drv_json = serde_json::to_string(&input_drv)?;
    let drv_json_name = format!("drv-{}.json", input_drv.name);
    let drv_json_path = rpc_client.add_to_store_text(&drv_json_name, drv_json.as_bytes())?;

    // Add derivation.json as input dependency and argument
    drv.inputs
        .insert(SingleDerivedPath::Opaque(drv_json_path.clone()));
    drv.args.push(
        store_dir
            .display(&drv_json_path)
            .to_string()
            .into_bytes()
            .into(),
    );

    Ok(drv)
}

/// Handles the result of build_task_derivation, deciding whether to wrap with
/// a dynamic task derivation or use the derivation directly.
fn handle_derivation_result(
    tools: Tools,
    rpc_client: &Arc<BuilderRpcClient>,
    task: Task,
    mut drv: Derivation,
    config: &RunnerConfig,
) -> Result<SingleDerivedPath> {
    // Collect built inputs when deps == "gcc" for dynamic dependency discovery.
    //
    // By default only a generated source the step compiles is scanned. The
    // generated headers a step gets as implicit or order-only inputs are
    // declared by the build system, and so are the generated headers they
    // include. Scanning them would cost a discovery derivation per compile
    // step that has any. A header they include that nobody declared fails
    // the compilation; `scan_generated_headers` covers that case.
    let built_inputs: Vec<DerivedFile> = if task.deps.as_ref() == Some(&"gcc".to_string()) {
        task.inputs
            .iter()
            .filter(|input| matches!(input.derived_path, SingleDerivedPath::Built { .. }))
            .filter(|input| {
                config.scan_generated_headers || task.explicit_inputs.contains(&input.build_path)
            })
            .cloned()
            .collect()
    } else {
        Vec::new()
    };

    if !built_inputs.is_empty() {
        // If we're in Nix sandbox, create a dynamic derivation to handle
        // dynamic dependencies.
        if config.is_output_derivation {
            let dynamic_drv = build_dynamic_task_derivation(
                tools.clone(),
                rpc_client,
                &config.store_dir,
                drv,
                built_inputs,
            )?;
            let dynamic_drv_path = stats::time("write a derivation", || {
                rpc_client.add_drv_to_store(&config.store_dir, &dynamic_drv)
            })?;
            Ok(SingleDerivedPath::Built {
                drv_path: Arc::new(SingleDerivedPath::Opaque(dynamic_drv_path)),
                output: "out".parse().unwrap(),
            })
        } else {
            // Otherwise, symlink these built_inputs into build_dir and do
            // dependency discovery locally.

            let built_paths =
                local::build_derived_files(rpc_client, &config.store_dir, &built_inputs)?;

            let (discovered_deps, discovered_store_paths) =
                dynamic_task::discover_dynamic_dependencies(
                    rpc_client,
                    &config.store_dir,
                    &config.build_dir,
                    &drv,
                    built_paths,
                )?;

            dynamic_task::update_derivation_with_discoveries(
                &mut drv,
                discovered_deps,
                discovered_store_paths,
                &config.store_dir,
            )?;

            let drv_path = stats::time("write a derivation", || {
                rpc_client.add_drv_to_store(&config.store_dir, &drv)
            })?;
            Ok(SingleDerivedPath::Opaque(drv_path))
        }
    } else {
        let drv_path = stats::time("write a derivation", || {
            rpc_client.add_drv_to_store(&config.store_dir, &drv)
        })?;
        Ok(SingleDerivedPath::Opaque(drv_path))
    }
}

pub fn which_store_path(store_dir: &StoreDir, binary_name: &str) -> Result<StorePath> {
    which_store_path_opt(store_dir, binary_name)?.ok_or_else(|| {
        anyhow!(
            "{} resolved to a path outside the Nix store ({})",
            binary_name,
            store_dir
        )
    })
}

/// Like [`which_store_path`], but returns `None` for a binary that resolves
/// outside the Nix store (e.g. a script in the source tree).
fn which_store_path_opt(store_dir: &StoreDir, binary_name: &str) -> Result<Option<StorePath>> {
    let binary_path =
        which(binary_name).map_err(|err| anyhow!("Failed to find {}: {}", binary_name, err))?;

    // Canonicalize will resolve all symlinks and return an absolute path
    let canonical_path = std::fs::canonicalize(&binary_path).with_context(|| {
        format!(
            "canonicalize {} (from PATH lookup of {})",
            binary_path.display(),
            binary_name
        )
    })?;

    if !canonical_path.starts_with(store_dir) {
        return Ok(None);
    }

    let store_path_dir = canonical_path
        .parent() // Get bin/ directory
        .and_then(|p| p.parent()) // Get the store path ($out)
        .ok_or_else(|| anyhow!("Cannot determine store path from binary: {}", binary_name))?
        .to_str()
        .context("Path was not valid UTF-8")?;

    store_dir
        .parse(store_path_dir)
        .context("Failed to parse store path")
        .map(Some)
}

/// Matches store paths, such as those in a command line.
pub fn store_path_regex(store_dir: &StoreDir) -> Result<Regex> {
    let pattern = format!(
        r"{}\/[a-z0-9]{{32}}-[0-9a-zA-Z\+\-\._\?=]+",
        regex::escape(store_dir.as_ref())
    );
    Ok(Regex::new(&pattern)?)
}

pub fn extract_store_paths(
    store_dir: &StoreDir,
    store_regex: &Regex,
    s: &str,
) -> Result<Vec<StorePath>> {
    let mut store_paths = Vec::new();
    for cap in store_regex.find_iter(s) {
        let store_path: StorePath = store_dir.parse(cap.as_str())?;
        if store_path.is_derivation() {
            continue;
        }
        if !store_path.to_absolute_path(store_dir).exists() {
            continue;
        }
        store_paths.push(store_path);
    }
    Ok(store_paths)
}

fn new_opaque_file(
    rpc_client: &Arc<BuilderRpcClient>,
    build_dir: &std::path::Path,
    path: PathBuf,
) -> Result<DerivedFile> {
    let relative_path = relative_from(&path, build_dir).unwrap_or(path);
    let mut path = relative_path
        .to_str()
        .context("Path was not valid UTF-8")?
        .to_owned();
    canon::canonicalize_path(&mut path);

    let canonical_path = fs::canonicalize(&path).with_context(|| format!("canonicalize {path}"))?;

    // builder-rpc-v0 restricts the allowlist; `nix store add` issues
    // AddTempRoot which the daemon refuses. Upload as a NAR-hashed CA
    // object instead, which (unlike a text-CA object) preserves the file
    // mode, notably the executable bit.
    let store_path = upload_once(rpc_client, &canonical_path)?;

    Ok(DerivedFile {
        derived_path: SingleDerivedPath::Opaque(store_path),
        build_path: relative_path,
        rel_path: None, // None for opaque files - store path points directly to file
    })
}

/// A counting semaphore.
struct Semaphore {
    permits: Mutex<usize>,
    freed: Condvar,
}

/// Returns its permit to the semaphore when dropped.
struct Permit(Arc<Semaphore>);

impl Semaphore {
    fn new(permits: usize) -> Self {
        Semaphore {
            permits: Mutex::new(permits),
            freed: Condvar::new(),
        }
    }

    /// Waits for a permit.
    fn acquire(self: &Arc<Self>) -> Permit {
        let mut permits = self.permits.lock().unwrap();
        while *permits == 0 {
            permits = self.freed.wait(permits).unwrap();
        }
        *permits -= 1;
        Permit(self.clone())
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        *self.0.permits.lock().unwrap() += 1;
        self.0.freed.notify_one();
    }
}

/// Uploads a file to the store, once per process.
///
/// The include scans of different steps find the same headers, and the
/// steps run on different threads, so remember every upload by the file's
/// canonical path.
fn upload_once(rpc_client: &BuilderRpcClient, canonical_path: &Path) -> Result<StorePath> {
    type Slot = Arc<Mutex<Option<StorePath>>>;
    static UPLOADS: LazyLock<Mutex<HashMap<PathBuf, Slot>>> = LazyLock::new(Default::default);
    let slot = UPLOADS
        .lock()
        .unwrap()
        .entry(canonical_path.to_path_buf())
        .or_default()
        .clone();
    // Holding the file's slot while uploading makes other threads that want
    // the same file wait for this upload instead of starting their own.
    let mut slot = slot.lock().unwrap();
    if let Some(store_path) = &*slot {
        return Ok(store_path.clone());
    }
    let name = canonical_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "source".to_string());
    let store_path = stats::time("upload a file", || {
        rpc_client.add_to_store_nar(&name, canonical_path)
    })?;
    *slot = Some(store_path.clone());
    Ok(store_path)
}

fn new_built_file(derived_path: SingleDerivedPath, build_path: PathBuf) -> DerivedFile {
    let location = output_location(&build_path);
    let output_name = normalize_output(&location.to_string_lossy());
    DerivedFile {
        derived_path: SingleDerivedPath::Built {
            drv_path: Arc::new(derived_path),
            output: output_name.parse().expect("invalid output name"),
        },
        build_path,
        rel_path: Some(location),
    }
}

/// Where an output appears inside its derivation output.
///
/// That is its build path, except that an output outside the build
/// directory, such as `../compile_commands.json`, must not escape the
/// derivation output, so `..` becomes `_up`.
pub fn output_location(build_path: &Path) -> PathBuf {
    build_path
        .components()
        .filter_map(|c| match c {
            std::path::Component::ParentDir => Some(std::ffi::OsStr::new("_up")),
            std::path::Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// Whether a build directory entry belongs to the configure step itself rather
/// than being something it generated for the build.
///
/// These entries are either non-deterministic, such as logs and caches, or
/// describe the build graph that nix-ninja already read. Inputs inside them
/// that a build names explicitly are still uploaded on demand.
fn is_configure_internal(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with("meson-")
        || matches!(
            name.as_ref(),
            "build.ninja"
                | ".ninja_deps"
                | ".ninja_log"
                | "compile_commands.json"
                | ".cmake"
                | "CMakeFiles"
                | "CMakeCache.txt"
                | "cmake_install.cmake"
                | "CTestTestfile.cmake"
                | "CPackConfig.cmake"
                | "CPackSourceConfig.cmake"
        )
}

/// Rewrites absolute paths into the build directory and its parent, the source
/// directory, to paths relative to the build directory.
///
/// A path counts only when it ends at a component boundary, so a sibling such
/// as `/src/build-extra` is left alone.
fn relativize_cmdline(cmdline: &str, build_dir: &Path) -> String {
    let mut replacements = Vec::new();
    if let Some(dir) = build_dir.to_str() {
        replacements.push((dir, ".".to_string(), String::new()));
    }
    if let Some(dir) = build_dir.parent().and_then(|p| p.to_str()) {
        replacements.push((dir, "..".to_string(), "../".to_string()));
    }
    replace_dirs(cmdline, &replacements)
}

/// Whether a C or C++ compiler may read `path` through an `#include`: a file
/// with a header extension, a precompiled header, or a file without an
/// extension, as some generated headers have.
fn may_be_header(path: &Path) -> bool {
    const EXTENSIONS: &[&str] = &[
        "h", "hh", "hpp", "hxx", "h++", "H", "inc", "inl", "ipp", "tpp", "tcc", "txx", "def",
        "gch", "pch",
    ];
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_none_or(|extension| EXTENSIONS.contains(&extension))
}

/// Whether a step that takes `path` as an explicit input links: an object
/// file or a static library.
fn is_link_input(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| ["o", "obj", "a", "lib"].contains(&extension))
}

/// Rewrites absolute paths into the build directory and its parent, the source
/// directory, to the same paths below `task_build_dir`.
fn relocate_cmdline(cmdline: &str, build_dir: &Path, task_build_dir: &Path) -> String {
    let mut replacements = Vec::new();
    let pairs = [
        (Some(build_dir), Some(task_build_dir)),
        (build_dir.parent(), task_build_dir.parent()),
    ];
    for (from, to) in pairs {
        let (Some(from), Some(to)) = (from.and_then(Path::to_str), to.and_then(Path::to_str))
        else {
            continue;
        };
        replacements.push((from, to.to_string(), format!("{to}/")));
    }
    replace_dirs(cmdline, &replacements)
}

/// Removes `..` and `.` components from the paths in a command line, so that
/// `/src/test/../include` becomes `/src/include`.
///
/// A task's sandbox has only the directories that contain its inputs, and
/// resolving `test/..` needs `test` to exist. In the sandbox every directory
/// is a real one, so removing a component lexically doesn't change where a
/// path leads.
fn normalize_parent_dirs(cmdline: &str) -> String {
    static PATH: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[A-Za-z0-9._+@~/-]*/[A-Za-z0-9._+@~/-]*").unwrap());
    PATH.replace_all(cmdline, |captures: &regex::Captures| {
        let path = &captures[0];
        if !path.split('/').any(|c| c == "." || c == "..") {
            return path.to_string();
        }
        let absolute = path.starts_with('/');
        let mut components: Vec<&str> = Vec::new();
        for component in path.split('/') {
            match component {
                "" | "." => {}
                ".." if components.last().is_some_and(|c| *c != "..") => {
                    components.pop();
                }
                ".." if absolute => {}
                _ => components.push(component),
            }
        }
        let joined = components.join("/");
        match (absolute, joined.is_empty()) {
            (true, _) => format!("/{joined}"),
            (false, true) => ".".to_string(),
            (false, false) => joined,
        }
    })
    .into_owned()
}

/// Replaces each `dir` with its `whole` where it is a complete path, and
/// `dir/` with its `prefix` where more components follow, in a single pass.
///
/// Where several dirs match at the same position, the longest wins. An
/// occurrence inside a longer path, such as a store path that happens to
/// contain `dir`, is left alone. Option prefixes like `-I` or `--x=` may
/// precede it.
fn replace_dirs(s: &str, replacements: &[(&str, String, String)]) -> String {
    fn is_path_char(c: char) -> bool {
        c.is_alphanumeric() || "._-+@~".contains(c)
    }
    fn is_word_delimiter(c: char) -> bool {
        c.is_whitespace() || "'\"=,:;()&|<>".contains(c)
    }

    let mut candidates: Vec<&(&str, String, String)> =
        replacements.iter().filter(|r| !r.0.is_empty()).collect();
    candidates.sort_by_key(|r| std::cmp::Reverse(r.0.len()));

    let mut out = String::with_capacity(s.len());
    let mut pos = 0;
    while let Some(start) = candidates
        .iter()
        .filter_map(|r| s[pos..].find(r.0).map(|found| pos + found))
        .min()
    {
        out.push_str(&s[pos..start]);

        let word_start = s[..start]
            .char_indices()
            .rev()
            .find(|&(_, c)| is_word_delimiter(c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        let embedded = s[word_start..start].contains('/');

        // The longest dir at this position that ends at a path boundary.
        let replaced = candidates
            .iter()
            .filter(|(dir, _, _)| !embedded && s[start..].starts_with(dir))
            .find_map(|(dir, whole, prefix)| {
                let end = start + dir.len();
                let mut after = s[end..].chars();
                match after.next() {
                    Some(c) if is_path_char(c) => None,
                    Some('/') if after.next().is_some_and(is_path_char) => {
                        Some((prefix.as_str(), end + 1))
                    }
                    _ => Some((whole.as_str(), end)),
                }
            });
        match replaced {
            Some((replacement, end)) => {
                out.push_str(replacement);
                pos = end;
            }
            None => {
                // Dirs start with `/`, so this advances by one character.
                out.push_str(&s[start..start + 1]);
                pos = start + 1;
            }
        }
    }
    out.push_str(&s[pos..]);
    out
}

// Derivation outputs cannot have `/` in them as its suffixed to the derivation
// store path.
fn normalize_output(output: &str) -> String {
    output.replace('/', "-")
}

/// The longest name of a store path that Nix accepts.
const MAX_STORE_PATH_NAME_LEN: usize = 211;

/// Names a task's derivation after the file name of its first output, such as
/// `index.cpp.o`, so that build logs and store paths show what a step builds.
///
/// The name of an output's store path is the derivation name followed by `-`
/// and the output name. A task with discovered dependencies also gets store
/// paths named `<name>.drv.drv` and `drv-<name>.json`. The name is shortened
/// from the front, keeping the extension, so that all of them fit.
fn derivation_name(outputs: &[PathBuf], output_names: &[String]) -> String {
    const FALLBACK: &str = "ninja-build";
    let longest_output_name = output_names.iter().map(String::len).max().unwrap_or(0);
    let budget = MAX_STORE_PATH_NAME_LEN
        .saturating_sub(longest_output_name + 1)
        .min(MAX_STORE_PATH_NAME_LEN - "drv-.json".len());
    let Some(file_name) = outputs.first().and_then(|path| path.file_name()) else {
        return FALLBACK.to_string();
    };
    // Nix allows only these characters in store path names.
    let sanitized: String = file_name
        .to_string_lossy()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || "+-._?=".contains(c) {
                c
            } else {
                '_'
            }
        })
        .collect();
    // Only ASCII is left, so any byte index is a character boundary.
    let shortened = &sanitized[sanitized.len().saturating_sub(budget)..];
    // A name must not start with a period.
    let name = shortened.trim_start_matches('.');
    if name.is_empty() {
        FALLBACK.to_string()
    } else {
        name.to_string()
    }
}

/// Discovers C include dependencies from a command line and input files.
/// Returns (discovered_deps, discovered_store_paths) where:
/// - discovered_deps: DerivedFiles that need to be encoded and added to NIX_NINJA_INPUTS
/// - discovered_store_paths: Store paths that only need to be added as input sources
pub fn discover_c_includes(
    rpc_client: &Arc<BuilderRpcClient>,
    store_dir: &StoreDir,
    build_dir: &Path,
    cmdline: &str,
    files: Vec<PathBuf>,
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
) -> Result<(Vec<DerivedFile>, Vec<StorePath>)> {
    let c_includes = stats::time("scan includes", || {
        c_include_parser::retrieve_c_includes(cmdline, files.clone(), virtual_paths)
    })?;
    let mut discovered_deps = Vec::new();
    let mut discovered_store_paths = Vec::new();

    // Convert input files to a set for filtering
    let input_files: HashSet<PathBuf> = files.into_iter().collect();

    for include in c_includes {
        // Skip input files - we only want to discover new dependencies
        if input_files.contains(&include) {
            continue;
        }

        // Check if include is from Nix store or a regular file
        if let Ok(relative) = include.strip_prefix(AsRef::<Path>::as_ref(store_dir)) {
            if let Some(hash_path) = relative.components().next().map(|c| c.as_os_str()) {
                let full_path = AsRef::<Path>::as_ref(store_dir).join(hash_path);
                let store_path: StorePath =
                    store_dir.parse(full_path.to_str().context("Path was not valid UTF-8")?)?;
                discovered_store_paths.push(store_path);
                continue;
            }
        }

        // Regular file, add to nix store and treat as derived dependency
        let derived_file = new_opaque_file(rpc_client, build_dir, include)?;
        discovered_deps.push(derived_file);
    }

    Ok((discovered_deps, discovered_store_paths))
}

/// Removes -frandom-seed flag from a string of CFLAGS.
fn remove_frandom_seed(flags: &str) -> String {
    flags
        .split_whitespace()
        .filter(|flag| !flag.starts_with("-frandom-seed="))
        .collect::<Vec<&str>>()
        .join(" ")
}

/// Generates -frandom-seed based on the task's cmdline.
fn generate_frandom_seed(cmdline: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(cmdline.as_bytes());
    let result = hasher.finalize();
    format!("{result:x}")[..16].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relativize_cmdline_rewrites_in_tree_paths() {
        let build_dir = Path::new("/build/src/build");
        let cases = [
            (
                "cd /build/src/build && cmake -P /build/src/gen.cmake",
                "cd . && cmake -P ../gen.cmake",
            ),
            (
                "g++ -I/build/src -I/build/src/build -o x.o -c /build/src/x.cpp",
                "g++ -I.. -I. -o x.o -c ../x.cpp",
            ),
            ("cat /build/src/build/sub/a.txt", "cat sub/a.txt"),
            ("gen --out=/build/src/build/a.h", "gen --out=a.h"),
            (
                "ls /build/src-other /build/src/build2",
                "ls /build/src-other ../build2",
            ),
            (
                "ls /nix/store/abc-foo/build/src",
                "ls /nix/store/abc-foo/build/src",
            ),
        ];
        for (cmdline, expected) in cases {
            assert_eq!(relativize_cmdline(cmdline, build_dir), expected);
        }
    }

    #[test]
    fn relocate_cmdline_keeps_paths_absolute() {
        let build_dir = Path::new("/build/src/build");
        let task_build_dir = Path::new("/build/source/build");
        let cases = [
            (
                "cd /build/src/build/sub && flatc -I /build/src/fbs /build/src/fbs/a.fbs",
                "cd /build/source/build/sub && flatc -I /build/source/fbs /build/source/fbs/a.fbs",
            ),
            (
                "g++ -I/build/src -I/build/src/build -c /build/src/x.cpp",
                "g++ -I/build/source -I/build/source/build -c /build/source/x.cpp",
            ),
            ("ls /build/src/build2", "ls /build/source/build2"),
        ];
        for (cmdline, expected) in cases {
            assert_eq!(
                relocate_cmdline(cmdline, build_dir, task_build_dir),
                expected
            );
        }
    }

    #[test]
    fn normalize_parent_dirs_removes_dot_dot() {
        let cases = [
            (
                "g++ -I/build/dep/test/../src -I/build/dep/test/.. -c x.cpp",
                "g++ -I/build/dep/src -I/build/dep -c x.cpp",
            ),
            ("cat ../../dep/a/../b.h", "cat ../../dep/b.h"),
            ("cd . && ls ./a/./b", "cd . && ls a/b"),
            ("g++ -c /build/src/x.cpp", "g++ -c /build/src/x.cpp"),
            ("cat dir/.hidden ../x", "cat dir/.hidden ../x"),
        ];
        for (cmdline, expected) in cases {
            assert_eq!(normalize_parent_dirs(cmdline), expected);
        }
    }

    #[test]
    fn may_be_header_keeps_only_what_an_include_can_read() {
        for path in [
            "fbs/index.hpp",
            "config.h",
            "x.inc",
            "pch.hxx.gch",
            "gen/stamp",
        ] {
            assert!(may_be_header(Path::new(path)), "{path}");
        }
        for path in ["src/config.cpp", "a.whl", "compile_commands.json", "x.o"] {
            assert!(!may_be_header(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn is_link_input_matches_objects_and_static_libraries() {
        for path in ["t.dir/main.cpp.o", "main.obj", "libx.a", "x.lib"] {
            assert!(is_link_input(Path::new(path)), "{path}");
        }
        for path in ["main.cpp", "gen/stamp", "libx.so", "x.hpp"] {
            assert!(!is_link_input(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn derivation_name_is_the_first_output_file_name() {
        let outputs = [PathBuf::from("src/CMakeFiles/t.dir/index.cpp.o")];
        let names = [normalize_output("src/CMakeFiles/t.dir/index.cpp.o")];
        assert_eq!(derivation_name(&outputs, &names), "index.cpp.o");
        let outputs = [PathBuf::from(".hidden file#1")];
        assert_eq!(derivation_name(&outputs, &[]), "hidden_file_1");
        let long = format!("{}.o", "x".repeat(150));
        let outputs = [PathBuf::from(&long)];
        let names = [normalize_output(&long)];
        let name = derivation_name(&outputs, &names);
        assert!(name.ends_with("x.o"));
        assert_eq!(name.len() + 1 + names[0].len(), MAX_STORE_PATH_NAME_LEN);
    }

    #[test]
    fn output_location_stays_inside_the_output() {
        assert_eq!(output_location(Path::new("sub/a.o")), Path::new("sub/a.o"));
        assert_eq!(
            output_location(Path::new("../compile_commands.json")),
            Path::new("_up/compile_commands.json")
        );
    }
}
