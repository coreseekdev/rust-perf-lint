//! Project-agnostic AST-based high-performance Rust linter (`PERF001`..=`PERF020`).
//!
//! Complements Clippy's `disallowed-types` (which cannot match generic arguments such as
//! `Rc<str>`, `Rc<Vec<T>>`, `Vec<Box<T>>`, or `HashMap<String, V>`) with exact `syn` AST
//! checks, cache-line layout tag enforcement, loop/lookup/sort/UTF-8 traps, anti-bypass
//! `#[allow]` detection, alias-expansion bypass resistance, accounted suppressions, scope
//! integrity checking, and optional ratchet-baseline support.

pub mod arch;
pub mod config;
pub mod rules;
mod suppress;

pub use config::{ProjectConfig, RulesConfig};

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    Strict,
    Relaxed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Diagnostic {
    pub file: String,
    pub line: usize,
    pub rule: String,
    pub message: String,
    pub help: String,
}

/// Optional ratchet baseline: maps `file -> rule -> allowed_count`.
/// Ready to enable once a repository stabilizes and wants to freeze legacy debt.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Baseline {
    pub counts: BTreeMap<String, BTreeMap<String, usize>>,
}

/// One audited suppression site, as recorded in the host's
/// `perf-lint-suppressions.json` index. Identity for staleness matching is
/// `(file, rule, message)` — stable under line shifts, unlike line numbers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SupEntry {
    pub file: String,
    pub rule: String,
    pub message: String,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub line: usize,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct SuppressionIndex {
    pub suppressions: Vec<SupEntry>,
}

impl SuppressionIndex {
    /// One index entry per suppressed finding — no dedup: several sites can
    /// carry identical (file, rule, message) diagnostics and each is its own
    /// audited exception. Verify() matches by (file, rule, message) counts,
    /// which stays stable when lines shift.
    pub fn from_diagnostics(diags: &[Diagnostic]) -> Self {
        let mut suppressions: Vec<SupEntry> = diags
            .iter()
            .filter(|d| d.rule.ends_with("-SUPPRESSED"))
            .map(|d| SupEntry {
                file: d.file.clone(),
                rule: d.rule.trim_end_matches("-SUPPRESSED").to_string(),
                message: d.message.clone(),
                reason: d.help.clone(),
                line: d.line,
            })
            .collect();
        suppressions.sort_by(|a, b| {
            (&a.file, &a.rule, &a.message, &a.reason, a.line).cmp(&(&b.file, &b.rule, &b.message, &b.reason, b.line))
        });
        Self { suppressions }
    }

    /// Audit the current suppressed findings against the index.
    /// Returns `(stale, unindexed)`:
    /// - stale: an indexed suppression no longer matches any current finding —
    ///   the underlying violation disappeared while the `perf-lint:expect(...)`
    ///   comment lingers (the comment-based analogue of an unfulfilled
    ///   `#[expect]`). Fix: delete the comment and the index entry.
    /// - unindexed: a suppression present in the code but missing from the
    ///   index — not audited. Fix: `--write-suppressions` to re-record.
    pub fn verify(&self, current: &[Diagnostic]) -> (Vec<SupEntry>, Vec<SupEntry>) {
        let key = |f: &str, r: &str, m: &str| (f.to_string(), r.to_string(), m.to_string());
        let current_keys: BTreeMap<(String, String, String), usize> = {
            let mut m = BTreeMap::new();
            for d in current {
                if d.rule.ends_with("-SUPPRESSED") {
                    let rule = d.rule.trim_end_matches("-SUPPRESSED").to_string();
                    *m.entry(key(&d.file, &rule, &d.message)).or_insert(0) += 1;
                }
            }
            m
        };
        let mut indexed_keys: BTreeMap<(String, String, String), usize> = BTreeMap::new();
        let mut stale: Vec<SupEntry> = Vec::new();
        let mut unindexed: Vec<SupEntry> = Vec::new();
        for e in &self.suppressions {
            *indexed_keys
                .entry(key(&e.file, &e.rule, &e.message))
                .or_insert(0) += 1;
        }
        for (k, want) in &indexed_keys {
            let have = current_keys.get(k).copied().unwrap_or(0);
            if have < *want {
                let e = self
                    .suppressions
                    .iter()
                    .find(|e| key(&e.file, &e.rule, &e.message) == *k)
                    .cloned()
                    .unwrap();
                stale.push(e);
            }
        }
        // Surplus current findings beyond the indexed count per key are
        // unindexed suppressions.
        for (k, &cur) in &current_keys {
            let indexed = indexed_keys.get(k).copied().unwrap_or(0);
            if cur > indexed {
                for d in current
                    .iter()
                    .filter(|d| {
                        d.rule.ends_with("-SUPPRESSED")
                            && key(
                                &d.file,
                                d.rule.trim_end_matches("-SUPPRESSED"),
                                &d.message,
                            ) == *k
                    })
                    .skip(indexed)
                    .take(cur - indexed)
                {
                    unindexed.push(SupEntry {
                        file: d.file.clone(),
                        rule: d.rule.trim_end_matches("-SUPPRESSED").to_string(),
                        message: d.message.clone(),
                        reason: d.help.clone(),
                        line: d.line,
                    });
                }
            }
        }
        (stale, unindexed)
    }
}

/// Tally a policy artifact (baseline `{counts}` or suppression index
/// `{suppressions}`) into `file -> rule -> count` so both share the
/// monotone-decrease comparator.
pub fn policy_counts_json(text: &str) -> Result<BTreeMap<String, BTreeMap<String, usize>>, String> {
    if let Ok(base) = serde_json::from_str::<Baseline>(text) {
        return Ok(base.counts);
    }
    let idx: SuppressionIndex = serde_json::from_str(text)
        .map_err(|e| format!("not a baseline or suppression index: {e}"))?;
    let mut counts: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
    for e in idx.suppressions {
        *counts.entry(e.file).or_default().entry(e.rule).or_insert(0) += 1;
    }
    Ok(counts)
}

/// Strict monotone decrease: `new` may drop entries or lower counts pointwise,
/// never raise them or introduce positive counts under new keys. This is the
/// auto-pass predicate the gate uses to distinguish "debt was paid down"
/// (allowed silently) from "policy was relaxed" (requires explicit ack).
pub fn is_monotone_decrease(
    old: &BTreeMap<String, BTreeMap<String, usize>>,
    new: &BTreeMap<String, BTreeMap<String, usize>>,
) -> bool {
    for (file, new_rules) in new {
        let Some(old_rules) = old.get(file) else {
            if new_rules.values().any(|&c| c > 0) {
                return false;
            }
            continue;
        };
        for (rule, &c) in new_rules {
            let old_c = old_rules.get(rule).copied().unwrap_or(0);
            if c > old_c {
                return false;
            }
        }
    }
    true
}

impl Baseline {
    pub fn from_diagnostics(diags: &[Diagnostic]) -> Self {
        let mut counts: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for d in diags {
            *counts
                .entry(d.file.clone())
                .or_default()
                .entry(d.rule.clone())
                .or_insert(0) += 1;
        }
        Self { counts }
    }

    /// Filter diagnostics to only those representing regressions beyond the baseline.
    pub fn filter_regressions(&self, diags: &[Diagnostic]) -> Vec<Diagnostic> {
        let mut seen: BTreeMap<(&str, &str), usize> = BTreeMap::new();
        let mut regressions = Vec::new();
        for d in diags {
            let allowed = self
                .counts
                .get(&d.file)
                .and_then(|m| m.get(&d.rule))
                .copied()
                .unwrap_or(0);
            let entry = seen.entry((&d.file, &d.rule)).or_insert(0);
            *entry += 1;
            if *entry > allowed {
                regressions.push(d.clone());
            }
        }
        regressions
    }
}

pub fn lint_source(
    file_label: &str,
    source: &str,
    tier: Tier,
    include_tests: bool,
) -> Result<Vec<Diagnostic>, String> {
    lint_source_with_rules(file_label, source, tier, include_tests, &RulesConfig::default())
}

pub fn lint_source_with_rules(
    file_label: &str,
    source: &str,
    tier: Tier,
    include_tests: bool,
    rules_cfg: &RulesConfig,
) -> Result<Vec<Diagnostic>, String> {
    let syntax =
        syn::parse_file(source).map_err(|e| format!("failed to parse {file_label}: {e}"))?;
    Ok(rules::check_file(
        file_label,
        source,
        &syntax,
        tier,
        include_tests,
        rules_cfg,
    ))
}

pub fn collect_rs_files(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for root in roots {
        if root.is_file() {
            if root.extension().is_some_and(|e| e == "rs") {
                files.push(root.clone());
            }
            continue;
        }
        if !root.exists() {
            continue;
        }
        for entry in WalkDir::new(root)
            .into_iter()
            .filter_entry(|e| {
                let name = e.file_name().to_string_lossy();
                name != "target" && name != ".git"
            })
            .flatten()
        {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "rs") {
                files.push(p.to_path_buf());
            }
        }
    }
    files.sort();
    files
}

pub fn lint_paths(
    workspace_root: &Path,
    roots: &[PathBuf],
    tier: Tier,
    include_tests: bool,
    rules_cfg: &RulesConfig,
) -> Result<Vec<Diagnostic>, String> {
    let files = collect_rs_files(roots);
    let mut all = Vec::new();
    for path in files {
        // Non-shipping code stays out of the gate, same convention as the L1
        // clippy pass scanning `--lib`: unit/integration test trees, benches,
        // illustrative examples, and build scripts never run in production.
        let is_nonshipping = path
            .components()
            .any(|c| {
                c.as_os_str() == "tests"
                    || c.as_os_str() == "benches"
                    || c.as_os_str() == "examples"
            })
            || path.file_name().is_some_and(|f| f == "build.rs");
        if !include_tests && is_nonshipping {
            continue;
        }
        let source = fs::read_to_string(&path)
            .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
        let label = path
            .strip_prefix(workspace_root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        let mut diags = lint_source_with_rules(&label, &source, tier, include_tests, rules_cfg)?;
        all.append(&mut diags);
    }
    Ok(all)
}

/// Scope integrity check: a lint gate that only scans what the config lists
/// can be defeated by re-pointing the config or by leaving a new crate
/// unclassified. Every declared workspace member must be classified in
/// `[tiers]` (strict / relaxed / excluded), tier entries must exist on disk,
/// and a crate may not sit in two tiers at once.
///
/// Returns `Ok(())` or the list of violations found.
pub fn scope_check(workspace_root: &Path, cfg: &ProjectConfig) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();

    for p in cfg.tiers.strict.iter().chain(cfg.tiers.relaxed.iter()) {
        if !workspace_root.join(p).exists() {
            errors.push(format!(
                "tier path '{p}' does not exist under the workspace (re-pointing tiers to shrink scope is a policy change)"
            ));
        }
    }
    for s in &cfg.tiers.strict {
        if cfg.tiers.relaxed.contains(s) {
            errors.push(format!("'{s}' is listed in both the strict and relaxed tiers"));
        }
    }

    let manifest = workspace_root.join("Cargo.toml");
    if manifest.is_file() {
        let text = match fs::read_to_string(&manifest) {
            Ok(t) => t,
            Err(e) => {
                errors.push(format!("failed to read {}: {e}", manifest.display()));
                return Err(errors);
            }
        };
        let entries = parse_workspace_members(&text);
        let members = expand_member_entries(workspace_root, &entries);
        for m in members {
            if !cfg.tiers.strict.contains(&m)
                && !cfg.tiers.relaxed.contains(&m)
                && !cfg.tiers.excluded.contains(&m)
            {
                errors.push(format!(
                    "workspace member '{m}' is not classified in perf-lint.toml [tiers] (strict/relaxed/excluded) — unclassified crates escape the gate"
                ));
            }
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Extract the raw string entries of `[workspace] members = [...]` from a
/// `Cargo.toml` (textual scan; supports single-line and multi-line arrays and
/// inline `{ path = "..." }` tables, which reduce to the quoted strings).
pub fn parse_workspace_members(manifest_text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_workspace = false;
    let mut in_members = false;
    for line in manifest_text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_workspace = t == "[workspace]";
            in_members = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        if let Some(rest) = t.strip_prefix("members") {
            let rest = rest.trim_start();
            if let Some(rest) = rest.strip_prefix('=') {
                let rest = rest.trim_start();
                if rest.starts_with('[') {
                    extract_quoted(rest, &mut out);
                    in_members = !rest.contains(']');
                    continue;
                }
            }
        }
        if in_members {
            if t.starts_with(']') {
                in_members = false;
            }
            extract_quoted(t, &mut out);
        }
    }
    out
}

fn extract_quoted(s: &str, out: &mut Vec<String>) {
    for (idx, piece) in s.split('"').enumerate() {
        if idx % 2 == 1 && !piece.is_empty() {
            out.push(piece.to_string());
        }
    }
}

/// Expand raw member entries (which may contain `*` glob segments such as
/// `crates/*`) into sorted, workspace-relative directory paths that contain a
/// `Cargo.toml`.
pub fn expand_member_entries(workspace_root: &Path, entries: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for e in entries {
        let e = e.trim();
        if e.contains('*') {
            out.extend(expand_member_glob(workspace_root, e));
        } else {
            let p = workspace_root.join(e);
            if p.join("Cargo.toml").is_file() || p.is_dir() {
                out.push(normalize_rel(workspace_root, &p));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

fn expand_member_glob(workspace_root: &Path, pattern: &str) -> Vec<String> {
    let segs: Vec<&str> = pattern.split('/').collect();
    let mut results: Vec<PathBuf> = vec![workspace_root.to_path_buf()];
    for seg in segs {
        let mut next = Vec::new();
        for base in &results {
            if seg.contains('*') {
                if let Ok(rd) = fs::read_dir(base) {
                    for entry in rd.flatten() {
                        let name = entry.file_name().to_string_lossy().to_string();
                        if glob_seg_match(seg, &name) && entry.path().is_dir() {
                            next.push(entry.path());
                        }
                    }
                }
            } else {
                let p = base.join(seg);
                if p.is_dir() {
                    next.push(p);
                }
            }
        }
        results = next;
    }
    results
        .iter()
        .filter(|p| p.join("Cargo.toml").is_file())
        .filter_map(|p| p.strip_prefix(workspace_root).ok())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect()
}

fn glob_seg_match(seg: &str, name: &str) -> bool {
    // Single `*` wildcard per segment is all cargo members need in practice.
    if let Some((pre, post)) = seg.split_once('*') {
        name.len() >= pre.len() + post.len() && name.starts_with(pre) && name.ends_with(post)
    } else {
        seg == name
    }
}

fn normalize_rel(workspace_root: &Path, p: &Path) -> String {
    p.strip_prefix(workspace_root)
        .unwrap_or(p)
        .to_string_lossy()
        .replace('\\', "/")
}
