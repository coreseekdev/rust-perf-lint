//! Architecture-level lints (`ARCH001`..=`ARCH012`) ported from
//! deslop-please (deterministic-machines/deslop-please, MIT) to this crate's
//! `syn` stack: where `PERF001..PERF020` check per-file shapes, these check
//! the whole-workspace module graph for sloppy structure — cyclic sibling
//! modules, tangled things, leaking fields, shallow modules, wide directories
//! and long files, tests on the real clock, over-wide `pub` items, hub
//! modules, scattered impl blocks, layer violations, and deep nesting.

pub mod graph;
pub mod lint;
pub mod model;
mod report;
mod resolve;
mod extract;
mod shape;
mod summary;
mod usage;

pub use lint::ArchConfig;

use crate::{suppress::suppression_reason, Diagnostic};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// One discovered source file with its place in the module tree.
struct LoadedFile {
    label: String,
    package: String,
    module_path: Vec<String>,
    is_test: bool,
    source: String,
}

/// Lint an in-memory crate: `(path, source)` pairs in cargo file conventions
/// (`src/lib.rs`, `src/foo.rs`, `src/foo/mod.rs`, ...). The test suite uses
/// this; `path` labels become the diagnostic `file`.
pub fn lint_sources(
    package: &str,
    files: &[(&str, &str)],
    cfg: &ArchConfig,
) -> Result<Vec<Diagnostic>, String> {
    let mut loaded = Vec::new();
    for (path, source) in files {
        let Some((module_path, is_test)) = classify(path) else {
            continue;
        };
        loaded.push(LoadedFile {
            label: (*path).to_owned(),
            package: package.to_owned(),
            module_path,
            is_test,
            source: (*source).to_owned(),
        });
    }
    lint_loaded(loaded, cfg)
}

/// Discover crates under `roots` and lint their module graphs. A root is a
/// crate when it carries a `Cargo.toml`, a `src/` tree, or `.rs` files
/// directly; a root holding none of those is searched one level down for
/// crates (the `crates/*` workspace shape).
pub fn lint_paths(
    workspace_root: &Path,
    roots: &[PathBuf],
    cfg: &ArchConfig,
    include_tests: bool,
) -> Result<Vec<Diagnostic>, String> {
    let mut loaded = Vec::new();
    for root in roots {
        discover(root, workspace_root, include_tests, &mut loaded);
    }
    // Overlapping roots (a bare `src/` widened to its crate root, plus a
    // sibling `crates/` root) can load one file twice; the label is the
    // workspace-relative path, so it dedups exactly.
    loaded.sort_by(|a, b| a.label.cmp(&b.label));
    loaded.dedup_by(|a, b| a.label == b.label);
    lint_loaded(loaded, cfg)
}

/// Find crates under `root` and load their sources.
fn discover(
    root: &Path,
    workspace_root: &Path,
    include_tests: bool,
    out: &mut Vec<LoadedFile>,
) {
    if root.is_file() {
        if root.extension().is_some_and(|e| e == "rs") {
            load_crate(root, None, workspace_root, include_tests, out);
        }
        return;
    }
    if !root.exists() {
        return;
    }
    let is_crate = root.join("Cargo.toml").is_file()
        || root.join("src").is_dir()
        || has_direct_rs(root);
    if !is_crate {
        // A workspace-shaped root: look for crates one level down.
        if let Ok(rd) = fs::read_dir(root) {
            let mut dirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir() && p.file_name().is_some_and(|n| n != "target" && n != ".git"))
                .collect();
            dirs.sort();
            for dir in dirs {
                discover(&dir, workspace_root, include_tests, out);
            }
        }
        return;
    }
    // A bare `src/` root of a manifest-carrying crate: the crate is its
    // parent, so the package name and the whole source tree come out right.
    let (crate_root, package) = match root.parent() {
        Some(parent)
            if root.file_name().is_some_and(|n| n == "src")
                && parent.join("Cargo.toml").is_file() =>
        {
            (parent.to_path_buf(), Some(package_name_of(parent)))
        }
        _ => (root.to_path_buf(), Some(package_name_of(root))),
    };
    load_crate(&crate_root, package, workspace_root, include_tests, out);
}

fn has_direct_rs(dir: &Path) -> bool {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten().any(|e| {
                let p = e.path();
                p.is_file() && p.extension().is_some_and(|x| x == "rs")
            })
        })
        .unwrap_or(false)
}

/// The crate's package name as code writes it: `[package] name` from
/// `Cargo.toml` when readable, else the directory name, with `-` -> `_`.
fn package_name_of(root: &Path) -> String {
    let manifest = root.join("Cargo.toml");
    let dir_fallback = || {
        root.file_name()
            .map(|n| n.to_string_lossy().replace('-', "_"))
            .unwrap_or_else(|| "crate".to_owned())
    };
    let Ok(text) = fs::read_to_string(&manifest) else {
        return dir_fallback();
    };
    let mut in_package = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = t.strip_prefix("name") {
                let rest = rest.trim_start();
                if let Some(rest) = rest.strip_prefix('=') {
                    let rest = rest.trim().trim_matches('"');
                    if !rest.is_empty() {
                        return rest.replace('-', "_");
                    }
                }
            }
        }
    }
    dir_fallback()
}

/// Load every source file of one crate rooted at `crate_root`. Test trees
/// (`tests/`) stay out unless `include_tests`; benches and examples count as
/// ordinary modules, the same convention deslop-please uses.
fn load_crate(
    crate_root: &Path,
    package: Option<String>,
    workspace_root: &Path,
    include_tests: bool,
    out: &mut Vec<LoadedFile>,
) {
    let package = package.unwrap_or_else(|| {
        crate_root
            .file_stem()
            .map(|n| n.to_string_lossy().replace('-', "_"))
            .unwrap_or_else(|| "crate".to_owned())
    });
    let mut paths: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(crate_root)
        .into_iter()
        .filter_entry(|e| {
            let name = e.file_name().to_string_lossy();
            name != "target" && name != ".git" && (include_tests || name != "tests")
        })
        .flatten()
    {
        let p = entry.path();
        if p.is_file() && p.extension().is_some_and(|e| e == "rs") {
            paths.push(p.to_path_buf());
        }
    }
    paths.sort();
    for path in paths {
        let label = path
            .strip_prefix(workspace_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let rel = path
            .strip_prefix(crate_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let Ok(source) = fs::read_to_string(&path) else {
            continue;
        };
        let Some((module_path, is_test)) = classify(&rel) else {
            continue;
        };
        out.push(LoadedFile {
            label,
            package: package.clone(),
            module_path,
            is_test,
            source,
        });
    }
}

/// The module path and test flag of a crate-relative file path, following
/// cargo conventions. `rel` is relative to the crate root, so `src/` and
/// `tests/` trees are both recognized.
fn classify(rel: &str) -> Option<(Vec<String>, bool)> {
    let mut is_test = false;
    let body = if let Some(rest) = rel.strip_prefix("src/") {
        rest
    } else if let Some(rest) = rel.strip_prefix("tests/") {
        is_test = true;
        rest
    } else if let Some(rest) = rel.strip_prefix("benches/") {
        rest
    } else if let Some(rest) = rel.strip_prefix("examples/") {
        rest
    } else if rel == "build.rs" {
        return None;
    } else {
        rel
    };
    let stem = body.strip_suffix(".rs")?;
    let segments: Vec<String> = stem
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_owned())
        .collect();
    let last = segments.last()?;
    let modules: Vec<String> = match last.as_str() {
        // Crate root: only `lib.rs` / `main.rs` directly under src/. A
        // `src/foo/lib.rs` is not a cargo convention; treat it as a file of
        // module `foo::lib`.
        "lib" | "main" if segments.len() == 1 => Vec::new(),
        // `src/foo/mod.rs` -> module `foo`.
        "mod" => segments[..segments.len() - 1].to_vec(),
        _ => segments,
    };
    Some((modules, is_test))
}

/// Build the model and run the enabled architecture lints, then account
/// suppressions (`perf-lint:expect(ARCH…, reason = "…")` markers) the same
/// way the per-file rules do.
fn lint_loaded(files: Vec<LoadedFile>, cfg: &ArchConfig) -> Result<Vec<Diagnostic>, String> {
    let mut summaries = Vec::with_capacity(files.len());
    let mut sources: Vec<(String, Vec<String>)> = Vec::with_capacity(files.len());
    for file in &files {
        let syntax = syn::parse_file(&file.source)
            .map_err(|e| format!("failed to parse {}: {e}", file.label))?;
        let summary = extract::extract(
            &file.label,
            &file.package,
            &file.module_path,
            &file.source,
            &syntax,
            file.is_test,
        );
        summaries.push(summary);
        sources.push((
            file.label.clone(),
            file.source.lines().map(|l| l.to_owned()).collect(),
        ));
    }
    let model = resolve::build_model(&summaries);
    let mut diagnostics = lint::check(&model, &summaries, cfg);
    // Accounted suppressions, identical to the per-file rules: a marked
    // finding becomes a `<RULE>-SUPPRESSED` pseudo-finding carrying its reason.
    for diag in &mut diagnostics {
        if let Some((_, lines)) = sources.iter().find(|(label, _)| label == &diag.file) {
            let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
            if let Some(reason) = suppression_reason(&refs, diag.line, &diag.rule) {
                let reason_trim = reason.clone();
                diag.help = reason_trim;
                diag.rule = format!("{}-SUPPRESSED", diag.rule);
            }
        }
    }
    Ok(diagnostics)
}
