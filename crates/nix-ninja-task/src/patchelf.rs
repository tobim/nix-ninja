//! Rewrites the RPATH of ELF files so that they find their libraries in the
//! store wherever the store is mounted.
//!
//! Every entry that points into the store is written relative to `$ORIGIN`,
//! for example `$ORIGIN/../../<hash>-foo/lib` for a file at `bin/tool` inside
//! its store path. Other `$ORIGIN` entries, such as an installation's
//! `$ORIGIN/../lib`, stay as they are and come first.
//!
//! The outputs of build steps also keep the store entries as absolute paths,
//! after the relative ones. A linker that links against such an output opens
//! it through a symlink in the build directory, and expands `$ORIGIN` from
//! there when it resolves the output's own dependencies.

use crate::derived_file::DerivedFile;
use anyhow::{anyhow, Context as _, Result};
use elf::endian::AnyEndian;
use elf::ElfBytes;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

/// Rewrites the RPATH of the ELF files a build step produced.
///
/// Libraries the step linked against from the build directory are symlinks
/// into the store, so the files get entries for the store paths that
/// contain those libraries.
pub fn fix_rpaths(store_dir: &Path, outputs: &[DerivedFile]) -> Result<()> {
    for output in outputs {
        let path = &output.build_path;
        if !is_elf_dynamic(path)? {
            continue;
        }
        // An output may be a symlink to an input, such as a library's
        // versioned name. Its copy gets entries for its own location.
        make_writable_copy(path)?;
        // Where the file ends up inside the step's output.
        let location = output.rel_path.as_deref().unwrap_or(path);
        let elf = Elf::read(store_dir, path)?;
        let mut entries = elf.classify(store_dir);
        for dir in elf.resolve_needed(store_dir, path, &entries)? {
            push_unique(&mut entries, Entry::Store(dir));
        }
        elf.apply(path, location, &entries, true)?;
    }
    Ok(())
}

/// Rewrites the RPATH of the ELF files below `root`, an installation that
/// a command copied the outputs of build steps into.
///
/// Only files that are, or are below, one of `copied` change: the copies of
/// the outputs of build steps. Other files, such as executables the
/// installation copied from elsewhere in the store, stay as they are.
///
/// A library the installation contains is found next to the file that needs
/// it. Entries for the outputs of build steps, `step_outputs`, are dropped
/// unless a library is found nowhere else. All other store entries are
/// rewritten for the file's location in the installation.
pub fn fix_installed_rpaths(
    store_dir: &Path,
    root: &Path,
    copied: &[PathBuf],
    step_outputs: &HashSet<OsString>,
) -> Result<()> {
    let mut elf_files = Vec::new();
    let mut libraries: HashMap<OsString, PathBuf> = HashMap::new();
    for entry in walk(root)? {
        let relative = entry.strip_prefix(root)?.to_path_buf();
        if let Some(name) = relative.file_name() {
            libraries
                .entry(name.to_os_string())
                .or_insert_with(|| relative.clone());
        }
        let metadata = fs::symlink_metadata(&entry)?;
        let is_copied = copied.iter().any(|path| entry.starts_with(path));
        if is_copied && metadata.is_file() && is_elf_dynamic(&entry)? {
            elf_files.push(relative);
        }
    }

    for location in elf_files {
        let path = root.join(&location);
        let elf = Elf::read(store_dir, &path)?;
        let dir = location.parent().unwrap_or(Path::new(""));

        let mut entries = Vec::new();
        let mut unresolved = Vec::new();
        for needed in &elf.needed {
            match libraries.get(OsString::from(needed).as_os_str()) {
                Some(library) => {
                    let library_dir = library.parent().unwrap_or(Path::new(""));
                    push_unique(
                        &mut entries,
                        Entry::Origin(origin_relative(dir, library_dir)),
                    );
                }
                None => unresolved.push(needed.as_str()),
            }
        }
        for entry in elf.classify(store_dir) {
            if let Entry::Store(target) = &entry {
                let is_step_output = target
                    .components()
                    .next()
                    .is_some_and(|c| step_outputs.contains(c.as_os_str()));
                let still_needed = unresolved
                    .iter()
                    .any(|needed| store_dir.join(target).join(needed).exists());
                if is_step_output && !still_needed {
                    continue;
                }
            }
            push_unique(&mut entries, entry);
        }

        make_writable(&path)?;
        elf.apply(&path, &location, &entries, false)?;
    }
    Ok(())
}

/// An RPATH entry.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Entry {
    /// A directory in the store, relative to the store directory, such as
    /// `<hash>-foo/lib`.
    Store(PathBuf),
    /// Any other entry relative to `$ORIGIN`.
    Origin(String),
    /// Any other entry.
    Other(String),
}

struct Elf {
    store_dir: PathBuf,
    rpath: Vec<String>,
    needed: Vec<String>,
}

impl Elf {
    fn read(store_dir: &Path, path: &Path) -> Result<Self> {
        Ok(Elf {
            store_dir: store_dir.to_path_buf(),
            rpath: get_rpath(path)?,
            needed: get_needed_libs(path)?,
        })
    }

    fn classify(&self, store_dir: &Path) -> Vec<Entry> {
        let mut entries = Vec::new();
        for entry in &self.rpath {
            push_unique(&mut entries, classify(store_dir, entry));
        }
        entries
    }

    /// Finds the needed libraries in the directories of `entries`, from the
    /// file's place in the build directory, and returns the store
    /// directories that contain them.
    fn resolve_needed(
        &self,
        store_dir: &Path,
        path: &Path,
        entries: &[Entry],
    ) -> Result<Vec<PathBuf>> {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let origin = fs::canonicalize(parent)?;
        let dirs: Vec<PathBuf> = entries
            .iter()
            .map(|entry| match entry {
                Entry::Store(target) => store_dir.join(target),
                Entry::Origin(entry) => {
                    PathBuf::from(entry.replace("$ORIGIN", &origin.to_string_lossy()))
                }
                Entry::Other(entry) => PathBuf::from(entry),
            })
            .collect();

        let mut found = Vec::new();
        for needed in &self.needed {
            let Some(library) = dirs.iter().map(|d| d.join(needed)).find(|p| p.exists()) else {
                continue;
            };
            let library = fs::canonicalize(&library)
                .with_context(|| format!("canonicalize {}", library.display()))?;
            if let Some(Ok(target)) = library.parent().map(|d| d.strip_prefix(store_dir)) {
                found.push(target.to_path_buf());
            }
        }
        Ok(found)
    }

    /// Sets the RPATH of the file at `path` to `entries`, for the file's
    /// `location` inside its store path or installation, and returns
    /// whether that changed it. With `absolute_fallback`, the store entries
    /// follow again as absolute paths.
    fn apply(
        &self,
        path: &Path,
        location: &Path,
        entries: &[Entry],
        absolute_fallback: bool,
    ) -> Result<bool> {
        let up = "../".repeat(location.parent().map_or(0, |p| p.components().count()) + 1);
        let mut rendered: Vec<String> = Vec::new();
        for entry in entries {
            let entry = match entry {
                Entry::Store(target) => format!("$ORIGIN/{up}{}", target.display()),
                Entry::Origin(entry) | Entry::Other(entry) => entry.clone(),
            };
            if !rendered.contains(&entry) {
                rendered.push(entry);
            }
        }
        if absolute_fallback {
            for entry in entries {
                if let Entry::Store(target) = entry {
                    let entry = self.store_dir.join(target).to_string_lossy().into_owned();
                    if !rendered.contains(&entry) {
                        rendered.push(entry);
                    }
                }
            }
        }
        if rendered == self.rpath {
            return Ok(false);
        }
        set_rpath_of(path, &rendered)?;
        Ok(true)
    }
}

/// Classifies an RPATH entry, recognizing store directories whether they
/// are absolute or relative to `$ORIGIN` at any depth.
fn classify(store_dir: &Path, entry: &str) -> Entry {
    if let Ok(target) = Path::new(entry).strip_prefix(store_dir) {
        return Entry::Store(target.to_path_buf());
    }
    if let Some(rest) = entry.strip_prefix("$ORIGIN/") {
        let rest = Path::new(rest);
        let mut components = rest.components().skip_while(|c| *c == Component::ParentDir);
        if let Some(Component::Normal(first)) = components.next() {
            if is_store_path_name(&first.to_string_lossy()) {
                let target: PathBuf = std::iter::once(Component::Normal(first))
                    .chain(components)
                    .collect();
                return Entry::Store(target);
            }
        }
    }
    if entry.contains("$ORIGIN") {
        Entry::Origin(entry.to_string())
    } else {
        Entry::Other(entry.to_string())
    }
}

/// Whether `name` looks like the name of a store path, `<hash>-<name>`.
fn is_store_path_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() > 33
        && bytes[32] == b'-'
        && bytes[..32]
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

/// The `$ORIGIN` entry that leads from directory `from` to directory `to`,
/// both relative to the same root.
fn origin_relative(from: &Path, to: &Path) -> String {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["$ORIGIN".to_string()];
    parts.extend(std::iter::repeat_n("..".to_string(), from.len() - common));
    parts.extend(
        to[common..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

fn push_unique(entries: &mut Vec<Entry>, entry: Entry) {
    if !entries.contains(&entry) {
        entries.push(entry);
    }
}

/// Replaces a symlink into the store with a writable copy of its target.
fn make_writable_copy(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path)?.is_symlink() {
        let target = fs::canonicalize(path)?;
        fs::remove_file(path)?;
        fs::copy(&target, path)?;
    }
    make_writable(path)
}

fn make_writable(path: &Path) -> Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(permissions.mode() | 0o200);
    fs::set_permissions(path, permissions)?;
    Ok(())
}

fn walk(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if fs::symlink_metadata(&path)?.is_dir() {
            paths.extend(walk(&path)?);
        } else {
            paths.push(path);
        }
    }
    Ok(paths)
}

/// Whether `path` is a dynamically linked executable or shared library, the
/// only kind of file that has an RPATH. Object files, statically linked
/// executables and files that aren't ELF have none.
fn is_elf_dynamic(path: &Path) -> Result<bool> {
    let data = fs::read(path)?;
    let Ok(elf) = ElfBytes::<AnyEndian>::minimal_parse(&data) else {
        return Ok(false);
    };
    if !matches!(elf.ehdr.e_type, elf::abi::ET_EXEC | elf::abi::ET_DYN) {
        return Ok(false);
    }
    Ok(elf.segments().is_some_and(|segments| {
        segments
            .iter()
            .any(|segment| segment.p_type == elf::abi::PT_DYNAMIC)
    }))
}

fn get_rpath(elf_path: &Path) -> Result<Vec<String>> {
    let output = Command::new("patchelf")
        .arg("--print-rpath")
        .arg(elf_path)
        .output()
        .map_err(|e| anyhow!("Failed to execute patchelf --print-rpath: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("patchelf --print-rpath failed: {stderr}"));
    }

    let rpath_str = String::from_utf8_lossy(&output.stdout).trim().to_string();

    if rpath_str.is_empty() {
        Ok(Vec::new())
    } else {
        Ok(rpath_str
            .split(':')
            .filter(|p| !p.is_empty())
            .map(|p| p.to_string())
            .collect())
    }
}

fn get_needed_libs(elf_path: &Path) -> Result<Vec<String>> {
    let output = Command::new("patchelf")
        .arg("--print-needed")
        .arg(elf_path)
        .output()
        .map_err(|e| anyhow!("Failed to execute patchelf --print-needed: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("patchelf --print-needed failed: {stderr}"));
    }

    let needed_str = String::from_utf8_lossy(&output.stdout);
    Ok(needed_str
        .lines()
        .map(|line| line.trim().to_string())
        .filter(|line| !line.is_empty())
        .collect())
}

fn set_rpath_of(elf_path: &Path, new_paths: &[String]) -> Result<()> {
    let rpath_str = new_paths.join(":");
    let mut cmd = Command::new("patchelf");
    cmd.arg("--set-rpath").arg(&rpath_str).arg(elf_path);

    let output = cmd
        .output()
        .map_err(|e| anyhow!("Failed to execute patchelf: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("patchelf failed: {stderr}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_recognizes_store_entries_at_any_depth() {
        let store = Path::new("/nix/store");
        let target = PathBuf::from("0123456789abcdfghijklmnpqrsvwxyz-foo-1.0/lib");
        assert_eq!(
            classify(
                store,
                "/nix/store/0123456789abcdfghijklmnpqrsvwxyz-foo-1.0/lib"
            ),
            Entry::Store(target.clone())
        );
        assert_eq!(
            classify(
                store,
                "$ORIGIN/../../0123456789abcdfghijklmnpqrsvwxyz-foo-1.0/lib"
            ),
            Entry::Store(target)
        );
        assert_eq!(
            classify(store, "$ORIGIN/../lib"),
            Entry::Origin("$ORIGIN/../lib".to_string())
        );
    }

    #[test]
    fn origin_relative_walks_between_directories() {
        assert_eq!(
            origin_relative(Path::new("bin"), Path::new("lib")),
            "$ORIGIN/../lib"
        );
        assert_eq!(
            origin_relative(Path::new("lib"), Path::new("lib")),
            "$ORIGIN"
        );
        assert_eq!(
            origin_relative(Path::new("lib/tenzir/plugins"), Path::new("lib")),
            "$ORIGIN/../.."
        );
    }
}
