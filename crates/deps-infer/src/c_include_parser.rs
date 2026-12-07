use crate::gcc_include_parser;
use anyhow::{anyhow, Result};
use regex::Regex;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::{HashSet, VecDeque};
use std::fmt::Debug;
use std::fs::canonicalize;
use std::fs::File;
use std::hash::Hash;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, RwLock};

pub fn retrieve_c_includes(
    cmdline: &str,
    files: Vec<PathBuf>,
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
) -> Result<Vec<PathBuf>> {
    let includes = gcc_include_parser::parse_include_dirs(cmdline)?;
    bfs_parse_includes(files, &includes, virtual_paths)
}

/// Recursively collect all dependencies using BFS
fn bfs_parse_includes(
    files: Vec<PathBuf>,
    include_dirs: &[PathBuf],
    virtual_paths: Option<HashMap<PathBuf, PathBuf>>,
) -> Result<Vec<PathBuf>> {
    let mut visited = HashSet::new();
    let mut result = Vec::new();
    let mut queue = VecDeque::new();

    // Initialize queue with starting files
    for file in files {
        if visited.insert(file.clone()) {
            queue.push_back(file.clone());
            result.push(file);
        }
    }

    // Process queue in batches until empty
    while !queue.is_empty() {
        // Get all files currently in the queue
        let current_batch: Vec<PathBuf> = queue.drain(..).collect();

        // Process all files in the current batch in parallel
        let sources_with_includes = all_sources_and_includes(
            current_batch.into_iter().map(Ok::<_, std::io::Error>),
            include_dirs,
            virtual_paths.as_ref(),
        )?;

        // Process each source's includes
        for source in sources_with_includes {
            for include in source.includes {
                if visited.insert(include.clone()) {
                    queue.push_back(include.clone());
                    result.push(include);
                }
            }
        }
    }

    Ok(result)
}

#[derive(Debug, PartialEq, PartialOrd)]
pub struct SourceWithIncludes {
    pub path: PathBuf,
    pub includes: Vec<PathBuf>,
}

/// Given a list of paths, figure out their dependencies
pub fn all_sources_and_includes<I, E>(
    paths: I,
    includes: &[PathBuf],
    virtual_paths: Option<&HashMap<PathBuf, PathBuf>>,
) -> Result<Vec<SourceWithIncludes>>
where
    I: Iterator<Item = Result<PathBuf, E>>,
    E: Debug,
{
    let mut results = Vec::new();
    for entry in paths {
        let path = match entry {
            Ok(value) => canonicalize_cached(value.clone(), virtual_paths)
                .map_err(|e| anyhow!("{:?}", e))?
                .ok_or(anyhow!(
                    "Required file not found {}",
                    value.to_string_lossy()
                ))?,
            Err(e) => return Err(anyhow!("{:?}", e)),
        };
        let includes = extract_includes(&path, includes, virtual_paths)?;
        results.push(SourceWithIncludes { path, includes });
    }
    Ok(results)
}

static INCLUDE_REGEX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r##"^\s*#\s*include\s*(["<])([^">]*)[">]"##).unwrap());

/// An `#include` directive: whether it uses quotes, and the name it includes.
type Directive = (bool, PathBuf);

type DirectiveCache = Arc<RwLock<HashMap<PathBuf, Arc<Vec<Directive>>>>>;
static DIRECTIVE_CACHE: LazyLock<DirectiveCache> = LazyLock::new(Default::default);

/// Reads the `#include` directives of a file.
///
/// Many build steps include the same headers, so each file is read only once
/// per process. Where its includes resolve to depends on the include
/// directories of a step and isn't cached here.
fn include_directives(path: &Path) -> Result<Arc<Vec<Directive>>> {
    if let Some(directives) = DIRECTIVE_CACHE.read().unwrap().get(path) {
        return Ok(directives.clone());
    }
    let f =
        File::open(path).map_err(|e| anyhow!("Failed to open file {}: {}", path.display(), e))?;
    let mut directives = Vec::new();
    for line in BufReader::new(f).lines() {
        // Usually this means the file isn't UTF-8 and we can skip the rest.
        let Ok(line) = line else {
            break;
        };
        if let Some(captures) = INCLUDE_REGEX.captures(&line) {
            let quoted = captures.get(1).unwrap().as_str() == "\"";
            directives.push((quoted, PathBuf::from(captures.get(2).unwrap().as_str())));
        }
    }
    let directives = Arc::new(directives);
    DIRECTIVE_CACHE
        .write()
        .unwrap()
        .insert(path.to_path_buf(), directives.clone());
    Ok(directives)
}

/// Given a C-like source, try to resolve includes.
///
/// Includes are generally of the form `#include <name>` or `#include "name"`
pub fn extract_includes(
    path: &Path,
    include_dirs: &[PathBuf],
    virtual_paths: Option<&HashMap<PathBuf, PathBuf>>,
) -> Result<Vec<PathBuf>> {
    let mut result = Vec::new();
    let parent_dir = PathBuf::from(path.parent().unwrap());

    for (quoted, relative_path) in include_directives(path)?.iter() {
        if *quoted {
            if let Some(p) = try_resolve(&parent_dir, relative_path, virtual_paths) {
                result.push(p);
                continue;
            }
        }

        if let Some(p) = include_dirs
            .iter()
            .find_map(|i| try_resolve(i, relative_path, virtual_paths))
        {
            result.push(p);
        }
    }

    Ok(result)
}

fn try_resolve(
    head: &Path,
    tail: &Path,
    virtual_paths: Option<&HashMap<PathBuf, PathBuf>>,
) -> Option<PathBuf> {
    canonicalize_cached(head.join(tail), virtual_paths).ok()?
}

type PathCache = Arc<RwLock<HashMap<PathBuf, Option<PathBuf>>>>;
static PATH_CACHE: LazyLock<PathCache> = LazyLock::new(Default::default);

pub fn canonicalize_cached<P>(
    path: P,
    virtual_paths: Option<&HashMap<PathBuf, PathBuf>>,
) -> Result<Option<PathBuf>, std::io::Error>
where
    P: AsRef<Path>,
    PathBuf: Borrow<P>,
    P: Hash + Eq,
{
    // Check virtual paths first if provided
    if let Some(virtual_paths) = virtual_paths {
        for (build_path, actual_path) in virtual_paths {
            if build_path.as_path() == path.as_ref() {
                return Ok(Some(actual_path.clone()));
            }
        }
    }

    {
        // Then try the cache.
        let cache = PATH_CACHE.read().unwrap();
        if let Some(cached) = cache.get(&path) {
            return Ok(cached.clone());
        }
    }

    // If cache-miss, then look it up ourselves.
    let result = if path.as_ref().exists() {
        Some(canonicalize(&path)?)
    } else {
        None
    };

    let mut cache = PATH_CACHE.write().unwrap();
    cache.insert(path.as_ref().to_path_buf(), result.clone());

    Ok(result)
}
