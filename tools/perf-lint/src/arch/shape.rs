//! The shape lints: how the code is laid out in files and directories.
//!
//! `ARCH005` (`wide-directory`) and `ARCH006` (`long-file`): ported from
//! deslop-please's layout lint (deterministic-machines/deslop-please, MIT).
//! A reader takes in a directory by listing it and finds their way in a file
//! by scrolling through it, so each has a most it holds. A directory's
//! members are its source files and its directories that hold source files; a
//! file's lines are all of them, blank and comment lines too; test code
//! counts like any other.
//!
//! `ARCH012` (`deep-nesting`): a module nested more than four levels below
//! its crate, added on top of the deslop-please port. A deep hierarchy forces
//! a reader to hold the whole path in mind before any file in it makes
//! sense. Only the deepest module of each too-deep chain is reported; the
//! report names it, so its parents are left out.

use std::collections::{BTreeMap, BTreeSet};

use super::model::{Model, NodeKind};
use super::report::{counted, emit, listed, module_location};
use crate::Diagnostic;

/// The most files and directories one directory holds. Past fifteen names, a
/// listing is searched rather than read, and its files want directories of
/// their own, by what they are about.
const MOST_MEMBERS: usize = 15;

/// The most lines one file has. Past 2,000, a file holds parts that want
/// files of their own.
const MOST_LINES: usize = 2_000;

/// The most module levels below a crate.
const MAX_MODULE_DEPTH: u32 = 4;

pub fn long_files(model: &Model) -> Vec<Diagnostic> {
    model
        .files
        .iter()
        .filter(|file| file.lines > MOST_LINES)
        .map(|file| {
            emit(
                "ARCH006",
                file.path.clone(),
                1,
                format!(
                    "`{}` is long: it has {} lines, more than {MOST_LINES}",
                    file.path, file.lines
                ),
                Vec::new(),
                "split it: past 2,000 lines a file holds parts that want files of their own — extract cohesive sections into modules of their own",
            )
        })
        .collect()
}

pub fn wide_directories(model: &Model) -> Vec<Diagnostic> {
    // By directory, its members: source files, and directories holding them.
    let mut directories: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for file in &model.files {
        for (directory, member) in holders(&file.path) {
            directories.entry(directory).or_default().insert(member);
        }
    }
    directories
        .iter()
        .filter(|(_, members)| members.len() > MOST_MEMBERS)
        .map(|(directory, members)| wide_directory(model, directory, members))
        .collect()
}

/// Each directory that holds `path`, outermost first, `""` for the root, with
/// the member it holds `path` by: `src/lint/cycles.rs` is in the root by
/// `src/`, in `src` by `lint/`, and in `src/lint` by `cycles.rs`.
fn holders(path: &str) -> impl Iterator<Item = (&str, &str)> {
    let ends = path
        .match_indices('/')
        .map(|(at, _)| at + 1)
        .chain([path.len()]);
    let mut start = 0usize;
    ends.map(move |end| {
        let held = (&path[..start.saturating_sub(1)], &path[start..end]);
        start = end;
        held
    })
}

fn wide_directory(model: &Model, directory: &str, members: &BTreeSet<&str>) -> Diagnostic {
    let inside = if directory.is_empty() {
        String::new()
    } else {
        format!("{directory}/")
    };
    let shown = if directory.is_empty() {
        "./"
    } else {
        inside.as_str()
    };
    let (mut directories, mut files): (Vec<String>, Vec<String>) = members
        .iter()
        .map(|&member| member.to_owned())
        .partition(|member| member.ends_with('/'));
    directories.sort();
    files.sort();
    let mut notes = Vec::new();
    if !files.is_empty() {
        notes.push(format!("{}: {}", counted(files.len(), "file"), listed(&files)));
    }
    if !directories.is_empty() {
        notes.push(format!(
            "{}: {}",
            counted(directories.len(), "directory"),
            listed(&directories)
        ));
    }
    // The file that declares its modules: in it, or beside it.
    const DECLARING: [&str; 3] = ["mod.rs", "lib.rs", "main.rs"];
    let beside = format!("{directory}.rs");
    let declaring = DECLARING
        .into_iter()
        .filter(|name| members.contains(name))
        .map(|name| format!("{inside}{name}"))
        .chain(
            (!directory.is_empty() && model.files.iter().any(|file| file.path == beside))
                .then_some(beside),
        )
        .next();
    let (file, line) = declaring
        .map(|file| (file, 1))
        .unwrap_or_else(|| (model.files[0].path.clone(), 1));
    emit(
        "ARCH005",
        file,
        line,
        format!(
            "`{shown}` is wide: it holds {} files and directories, more than {MOST_MEMBERS}",
            members.len()
        ),
        notes,
        "split the directory by what its files are about: past fifteen names a listing is searched rather than read — group the files into named subdirectories",
    )
}

pub fn nesting_check(model: &Model) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for id in model.tree.ids() {
        let node = model.tree.node(id);
        if node.kind != NodeKind::Module || model.tree.is_test(id) {
            continue;
        }
        let Some(package) = model.tree.package_of(id) else {
            continue;
        };
        let depth = node.depth - model.tree.node(package).depth;
        if depth <= MAX_MODULE_DEPTH {
            continue;
        }
        // Report only the deepest module of a chain.
        let has_child_module = model.tree.ids().any(|other| {
            model.tree.parent(other) == Some(id)
                && model.tree.node(other).kind == NodeKind::Module
        });
        if has_child_module {
            continue;
        }
        let (file, line) = module_location(model, id)
            .map(|location| (location.file, location.line))
            .unwrap_or_else(|| (model.files[0].path.clone(), 1));
        diagnostics.push(emit(
            "ARCH012",
            file,
            line,
            format!(
                "`{}` is nested {depth} modules deep, more than {MAX_MODULE_DEPTH}",
                model.tree.display(id)
            ),
            Vec::new(),
            "flatten the hierarchy: merge near-empty levels or lift the leaf modules up — a reader must hold the whole path in mind before any file in it makes sense",
        ));
    }
    diagnostics
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path is held by each directory above it.
    #[test]
    fn a_path_is_held_by_each_directory_above_it() {
        let held: Vec<_> = holders("src/lint/cycles.rs").collect();
        assert_eq!(
            held,
            [("", "src/"), ("src", "lint/"), ("src/lint", "cycles.rs")]
        );
        assert_eq!(holders("build.rs").collect::<Vec<_>>(), [("", "build.rs")]);
    }
}
