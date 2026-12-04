// perf-lint itself is a batch CLI: every `eprintln!` here fires at most a few
// times per process run (diagnostics to stderr), never in a hot path — exactly
// the audited-exception shape the strict config intends.
#![expect(clippy::disallowed_macros, reason = "batch CLI stderr reporting, not hot-path output")]

use perf_lint::{
    is_monotone_decrease, lint_paths, policy_counts_json, scope_check, Baseline, Diagnostic,
    ProjectConfig, SuppressionIndex, Tier,
};
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Report,
    Enforce,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Json,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TierArg {
    Strict,
    Relaxed,
    All,
}

fn usage() -> &'static str {
    "Usage: perf-lint [OPTIONS]
Options:
  --workspace <DIR>                 Host workspace root (default: current directory)
  --config <FILE>                   Path to perf-lint.toml (default: <workspace>/perf-lint.toml if present)
  --tier strict|relaxed|all         Crate tier to scan (default: strict)
  --paths <PATH...>                 Scan explicit file/dir paths (uses --tier strict|relaxed)
  --mode report|enforce             report exits 0; enforce exits 1 on violations (default: enforce)
  --format text|json                Output format (default: text)
  --include-tests                   Also scan #[cfg(test)] modules and tests/ dirs
  --baseline <FILE>                 Ratchet mode: only fail on regressions above baseline counts
  --write-baseline <FILE>           Write current counts to baseline JSON (for future freeze)
  --suppressions <FILE>             Audit suppression index: stale indexed entries (violation gone,
                                    comment lingers) and unindexed new suppressions both fail
  --write-suppressions <FILE>       Write current suppressed findings as a suppression index JSON
  --policy-decrease <OLD> <NEW>     Compare two policy files (baseline or suppression index);
                                    exit 0 iff NEW is a pointwise monotone decrease of OLD
  --print-clippy-packages strict|relaxed  Print configured Clippy package names (one per line)
  --print-clippy-excluded-lints strict|relaxed  Print configured Clippy lint exclusions (one per line)
  -h, --help                        Show this help"
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut workspace = env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut config_path: Option<PathBuf> = None;
    let mut tier_arg = TierArg::Strict;
    let mut explicit_paths: Vec<PathBuf> = Vec::new();
    let mut mode = Mode::Enforce;
    let mut format = Format::Text;
    let mut include_tests = false;
    let mut baseline_path: Option<PathBuf> = None;
    let mut write_baseline_path: Option<PathBuf> = None;
    let mut suppressions_path: Option<PathBuf> = None;
    let mut write_suppressions_path: Option<PathBuf> = None;
    let mut print_clippy_pkgs: Option<Tier> = None;
    let mut print_clippy_excluded: Option<Tier> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!("{}", usage());
                return ExitCode::SUCCESS;
            }
            "--workspace" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --workspace requires a path");
                    return ExitCode::from(2);
                }
                workspace = PathBuf::from(&args[i]);
            }
            "--config" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --config requires a file path");
                    return ExitCode::from(2);
                }
                config_path = Some(PathBuf::from(&args[i]));
            }
            "--tier" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --tier requires strict|relaxed|all");
                    return ExitCode::from(2);
                }
                tier_arg = match args[i].as_str() {
                    "strict" => TierArg::Strict,
                    "relaxed" => TierArg::Relaxed,
                    "all" => TierArg::All,
                    other => {
                        eprintln!("error: unknown --tier '{other}'");
                        return ExitCode::from(2);
                    }
                };
            }
            "--paths" => {
                i += 1;
                while i < args.len() && !args[i].starts_with("--") {
                    explicit_paths.push(PathBuf::from(&args[i]));
                    i += 1;
                }
                continue;
            }
            "--mode" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --mode requires report|enforce");
                    return ExitCode::from(2);
                }
                mode = match args[i].as_str() {
                    "report" => Mode::Report,
                    "enforce" => Mode::Enforce,
                    other => {
                        eprintln!("error: unknown --mode '{other}'");
                        return ExitCode::from(2);
                    }
                };
            }
            "--format" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --format requires text|json");
                    return ExitCode::from(2);
                }
                format = match args[i].as_str() {
                    "text" => Format::Text,
                    "json" => Format::Json,
                    other => {
                        eprintln!("error: unknown --format '{other}'");
                        return ExitCode::from(2);
                    }
                };
            }
            "--include-tests" => include_tests = true,
            "--baseline" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --baseline requires a file path");
                    return ExitCode::from(2);
                }
                baseline_path = Some(PathBuf::from(&args[i]));
            }
            "--write-baseline" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --write-baseline requires a file path");
                    return ExitCode::from(2);
                }
                write_baseline_path = Some(PathBuf::from(&args[i]));
            }
            "--suppressions" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --suppressions requires a file path");
                    return ExitCode::from(2);
                }
                suppressions_path = Some(PathBuf::from(&args[i]));
            }
            "--write-suppressions" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --write-suppressions requires a file path");
                    return ExitCode::from(2);
                }
                write_suppressions_path = Some(PathBuf::from(&args[i]));
            }
            "--policy-decrease" => {
                if i + 2 >= args.len() {
                    eprintln!("error: --policy-decrease requires OLD and NEW file paths");
                    return ExitCode::from(2);
                }
                let old = PathBuf::from(&args[i + 1]);
                let new = PathBuf::from(&args[i + 2]);
                return policy_decrease_main(&old, &new);
            }
            "--print-clippy-packages" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --print-clippy-packages requires strict|relaxed");
                    return ExitCode::from(2);
                }
                print_clippy_pkgs = match args[i].as_str() {
                    "strict" => Some(Tier::Strict),
                    "relaxed" => Some(Tier::Relaxed),
                    other => {
                        eprintln!("error: unknown tier '{other}'");
                        return ExitCode::from(2);
                    }
                };
            }
            "--print-clippy-excluded-lints" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --print-clippy-excluded-lints requires strict|relaxed");
                    return ExitCode::from(2);
                }
                print_clippy_excluded = match args[i].as_str() {
                    "strict" => Some(Tier::Strict),
                    "relaxed" => Some(Tier::Relaxed),
                    other => {
                        eprintln!("error: unknown tier '{other}'");
                        return ExitCode::from(2);
                    }
                };
            }
            other => {
                eprintln!("error: unknown option '{other}'\n{}", usage());
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let resolved_cfg_path = config_path.or_else(|| {
        let candidate = workspace.join("perf-lint.toml");
        candidate.is_file().then_some(candidate)
    });

    let cfg = match resolved_cfg_path {
        Some(ref p) => match ProjectConfig::load(p) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("perf-lint error: {e}");
                return ExitCode::from(2);
            }
        },
        None => ProjectConfig::default(),
    };

    // Scope integrity: refuse to scan when the config itself was re-pointed,
    // double-tiered, or leaves workspace members unclassified. These are
    // configuration-tamper signals, not findings — they fail in both modes.
    if explicit_paths.is_empty() && resolved_cfg_path.is_some() {
        match scope_check(&workspace, &cfg) {
            Ok(()) => {}
            Err(errors) => {
                eprintln!("perf-lint scope integrity check failed:");
                for e in &errors {
                    eprintln!("  - {e}");
                }
                eprintln!(
                    "classify every workspace member in perf-lint.toml [tiers] (strict/relaxed/excluded); re-tiering or re-pointing is a policy change requiring review"
                );
                return ExitCode::from(2);
            }
        }
    }

    if let Some(t) = print_clippy_pkgs {
        let pkgs = match t {
            Tier::Strict => &cfg.clippy.strict_packages,
            Tier::Relaxed => &cfg.clippy.relaxed_packages,
        };
        for p in pkgs {
            println!("{p}");
        }
        return ExitCode::SUCCESS;
    }

    if let Some(t) = print_clippy_excluded {
        let excluded = match t {
            Tier::Strict => &cfg.clippy.strict_excluded_lints,
            Tier::Relaxed => &cfg.clippy.relaxed_excluded_lints,
        };
        for l in excluded {
            println!("{l}");
        }
        return ExitCode::SUCCESS;
    }

    let mut all_diags: Vec<Diagnostic> = Vec::new();
    // Architecture lints see the whole module graph of these roots, so they
    // run once after the per-file passes, over the same set.
    let mut arch_roots: Vec<PathBuf> = Vec::new();
    let scan_result: Result<(), String> = (|| {
        if !explicit_paths.is_empty() {
            let t = match tier_arg {
                TierArg::Relaxed => Tier::Relaxed,
                TierArg::Strict | TierArg::All => Tier::Strict,
            };
            all_diags.extend(lint_paths(
                &workspace,
                &explicit_paths,
                t,
                include_tests,
                &cfg.rules,
            )?);
            arch_roots.extend(explicit_paths.iter().cloned());
        } else {
            if matches!(tier_arg, TierArg::Strict | TierArg::All) {
                let roots: Vec<PathBuf> = if !cfg.tiers.strict.is_empty() {
                    cfg.tiers.strict.iter().map(|p| workspace.join(p)).collect()
                } else {
                    // Fallback for repos without perf-lint.toml: scan src/ and crates/.
                    ["src", "crates"]
                        .iter()
                        .map(|p| workspace.join(p))
                        .filter(|p| p.exists())
                        .collect()
                };
                all_diags.extend(lint_paths(
                    &workspace,
                    &roots,
                    Tier::Strict,
                    include_tests,
                    &cfg.rules,
                )?);
                arch_roots.extend(roots);
            }
            if matches!(tier_arg, TierArg::Relaxed | TierArg::All) && !cfg.tiers.relaxed.is_empty()
            {
                let roots: Vec<PathBuf> = cfg
                    .tiers
                    .relaxed
                    .iter()
                    .map(|p| workspace.join(p))
                    .collect();
                all_diags.extend(lint_paths(
                    &workspace,
                    &roots,
                    Tier::Relaxed,
                    include_tests,
                    &cfg.rules,
                )?);
                arch_roots.extend(roots);
            }
        }
        Ok(())
    })();

    if let Err(err) = scan_result {
        eprintln!("perf-lint error: {err}");
        return ExitCode::from(2);
    }

    // L2b: architecture-level lints (ARCH001..ARCH004, ported from
    // deslop-please) over the whole-workspace module graph. Diagnostics feed
    // the same ratchet baseline and suppression-index machinery as PERF rules.
    if !arch_roots.is_empty() {
        match perf_lint::arch::lint_paths(&workspace, &arch_roots, &cfg.rules.arch, include_tests)
        {
            Ok(mut arch_diags) => all_diags.append(&mut arch_diags),
            Err(err) => {
                eprintln!("perf-lint error: {err}");
                return ExitCode::from(2);
            }
        }
    }

    if write_baseline_path.is_some() || write_suppressions_path.is_some() {
        let mut failed = false;
        if let Some(out_path) = &write_suppressions_path {
            let index = SuppressionIndex::from_diagnostics(&all_diags);
            let json = serde_json::to_string_pretty(&index).expect("serialize suppression index");
            if let Err(e) = fs::write(out_path, json) {
                eprintln!("failed to write suppression index {}: {e}", out_path.display());
                failed = true;
            } else {
                eprintln!(
                    "wrote suppression index ({} entries) to {}",
                    index.suppressions.len(),
                    out_path.display()
                );
            }
        }
        if let Some(out_path) = &write_baseline_path {
            let base = Baseline::from_diagnostics(&all_diags);
            let json = serde_json::to_string_pretty(&base).expect("serialize baseline");
            if let Err(e) = fs::write(out_path, json) {
                eprintln!("failed to write baseline {}: {e}", out_path.display());
                failed = true;
            } else {
                eprintln!(
                    "wrote baseline ({} total findings) to {}",
                    all_diags.len(),
                    out_path.display()
                );
            }
        }
        return if failed { ExitCode::from(2) } else { ExitCode::SUCCESS };
    }

    if let Some(ref idx_path) = suppressions_path {
        let raw = match fs::read_to_string(idx_path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("failed to read suppression index {}: {e}", idx_path.display());
                return ExitCode::from(2);
            }
        };
        let index: SuppressionIndex = match serde_json::from_str(&raw) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("failed to parse suppression index {}: {e}", idx_path.display());
                return ExitCode::from(2);
            }
        };
        let (stale, unindexed) = index.verify(&all_diags);
        if !stale.is_empty() || !unindexed.is_empty() {
            println!(
                "=== suppression index audit: {} stale, {} unindexed ===",
                stale.len(),
                unindexed.len()
            );
            for e in &stale {
                println!(
                    "STALE   {}:{} [{}] — violation gone, remove the perf-lint:expect comment and the index entry",
                    e.file, e.line, e.rule
                );
                println!("  reason was: {}", e.reason);
            }
            for e in &unindexed {
                println!(
                    "UNINDEXED {}:{} [{}] — add to the index (--write-suppressions)",
                    e.file, e.line, e.rule
                );
                println!("  reason: {}", e.reason);
            }
            if mode == Mode::Enforce {
                return ExitCode::FAILURE;
            }
        } else {
            println!(
                "suppression index audit: {} entries all accounted",
                index.suppressions.len()
            );
        }
    }

    let has_baseline = baseline_path.is_some();
    let (real_diags, suppressed_diags): (Vec<Diagnostic>, Vec<Diagnostic>) = {
        let effective = if let Some(base_path) = baseline_path {
            let raw = match fs::read_to_string(&base_path) {
                Ok(s) => s,
                Err(e) => {
                    eprintln!("failed to read baseline {}: {e}", base_path.display());
                    return ExitCode::from(2);
                }
            };
            let base: Baseline = match serde_json::from_str(&raw) {
                Ok(b) => b,
                Err(e) => {
                    eprintln!("failed to parse baseline {}: {e}", base_path.display());
                    return ExitCode::from(2);
                }
            };
            base.filter_regressions(&all_diags)
        } else {
            all_diags
        };
        // Suppressed findings (`<RULE>-SUPPRESSED`) are accounted separately:
        // visible in every report, ratcheted by the baseline, but never a
        // surprise failure for code that already suppressed them before a
        // baseline existed.
        let is_supp = |d: &Diagnostic| d.rule.ends_with("-SUPPRESSED");
        effective.into_iter().partition(|d| !is_supp(d))
    };

    let out = io::stdout();
    let mut handle = out.lock();
    let write_res = match format {
        Format::Json => {
            let mut all_out = real_diags.clone();
            all_out.extend(suppressed_diags.iter().cloned());
            writeln!(
                handle,
                "{}",
                serde_json::to_string_pretty(&all_out).expect("serialize diagnostics")
            )
        }
        Format::Text => print_text_report(&mut handle, &real_diags, &suppressed_diags),
    };
    if let Err(e) = write_res {
        if e.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("perf-lint write error: {e}");
            return ExitCode::from(2);
        }
    }

    if mode == Mode::Enforce
        && (!real_diags.is_empty() || (has_baseline && !suppressed_diags.is_empty()))
    {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// `--policy-decrease OLD NEW`: verdict for the gate's policy-drift auto-pass.
/// Both files are policy artifacts (ratchet baseline or suppression index);
/// the gate allows a change silently only when NEW is a pointwise decrease.
fn policy_decrease_main(old_path: &PathBuf, new_path: &PathBuf) -> ExitCode {
    let load = |p: &PathBuf| -> Result<BTreeMap<String, BTreeMap<String, usize>>, String> {
        let text = fs::read_to_string(p).map_err(|e| format!("failed to read {}: {e}", p.display()))?;
        policy_counts_json(&text).map_err(|e| format!("{}: {e}", p.display()))
    };
    let (old_counts, new_counts) = match (load(old_path), load(new_path)) {
        (Ok(o), Ok(n)) => (o, n),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("perf-lint error: {e}");
            return ExitCode::from(2);
        }
    };
    let total = |m: &BTreeMap<String, BTreeMap<String, usize>>| -> usize {
        m.values().map(|r| r.values().sum::<usize>()).sum()
    };
    let decreased = is_monotone_decrease(&old_counts, &new_counts);
    let (o, n) = (total(&old_counts), total(&new_counts));
    println!(
        "POLICY-DECREASE: {} ({} -> {} entries, delta {:+})",
        if decreased { "yes" } else { "no" },
        o,
        n,
        n as i64 - o as i64
    );
    ExitCode::from(if decreased { 0 } else { 1 })
}

fn print_text_report(
    w: &mut impl Write,
    diags: &[Diagnostic],
    suppressed: &[Diagnostic],
) -> io::Result<()> {
    if diags.is_empty() {
        writeln!(w, "perf-lint: 0 violations")?;
    } else {
        let mut by_rule: BTreeMap<&str, usize> = BTreeMap::new();
        let mut by_crate: BTreeMap<&str, usize> = BTreeMap::new();
        for d in diags {
            *by_rule.entry(&d.rule).or_insert(0) += 1;
            let mut parts = d.file.split('/');
            let first = parts.next().unwrap_or("");
            let second = parts.next().unwrap_or("");
            let key = if first == "crates" && !second.is_empty() {
                second
            } else {
                first
            };
            *by_crate.entry(key).or_insert(0) += 1;
        }

        writeln!(w, "=== perf-lint summary: {} violations ===", diags.len())?;
        writeln!(w, "By rule:")?;
        for (rule, cnt) in &by_rule {
            writeln!(w, "  {rule:<10} {cnt:>5}")?;
        }
        writeln!(w, "By crate:")?;
        for (krate, cnt) in &by_crate {
            writeln!(w, "  {krate:<24} {cnt:>5}")?;
        }
        writeln!(w)?;
        for d in diags {
            writeln!(w, "{}:{}: [{}] {}", d.file, d.line, d.rule, d.message)?;
            writeln!(w, "  help: {}", d.help)?;
        }
    }

    if !suppressed.is_empty() {
        writeln!(
            w,
            "=== perf-lint: {} suppressed findings (accounted, ratcheted via baseline) ===",
            suppressed.len()
        )?;
        let mut by_rule: BTreeMap<&str, usize> = BTreeMap::new();
        for d in suppressed {
            *by_rule.entry(d.rule.strip_suffix("-SUPPRESSED").unwrap_or(&d.rule)).or_insert(0) += 1;
        }
        for (rule, cnt) in &by_rule {
            writeln!(w, "  {rule:<10} {cnt:>5} (suppressed)")?;
        }
        for d in suppressed {
            writeln!(w, "{}:{}: [{}] {}", d.file, d.line, d.rule, d.message)?;
            writeln!(w, "  help: {}", d.help)?;
        }
    }
    Ok(())
}
