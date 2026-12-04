//! Project configuration (`perf-lint.toml`) for host Rust workspaces.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

pub const DEFAULT_INLINE_ALWAYS_MAX_LINES: usize = 25;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectConfig {
    #[serde(default)]
    pub tiers: TiersConfig,
    #[serde(default)]
    pub clippy: ClippyConfig,
    #[serde(default)]
    pub rules: RulesConfig,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TiersConfig {
    /// Workspace-relative directories subject to strict AST rules.
    #[serde(default)]
    pub strict: Vec<String>,
    /// Workspace-relative directories subject to relaxed AST rules.
    #[serde(default)]
    pub relaxed: Vec<String>,
    /// Workspace-relative directories deliberately outside the gate (test
    /// scaffolding, thin host bindings, vendored code). Declaring them here
    /// is required by the scope integrity check so a new crate cannot
    /// silently escape the gate by simply not being classified.
    #[serde(default)]
    pub excluded: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClippyConfig {
    /// Cargo package names (`-p <name>`) linted with `config/strict/clippy.toml`.
    #[serde(default)]
    pub strict_packages: Vec<String>,
    /// Cargo package names (`-p <name>`) linted with `config/relaxed/clippy.toml`.
    #[serde(default)]
    pub relaxed_packages: Vec<String>,
    /// Host-level false-positive rulings: lints REMOVED from the tier's
    /// clippy flag list before the gate runs them (e.g. `clippy::suboptimal_flops`
    /// on a byte-fidelity port, where the suggested FMA rewrite changes float
    /// results). Exclusions are POLICY: they live in perf-lint.toml, so the
    /// gate's policy-drift guard sees every change (first introduction is a
    /// feature; edits vs the merge-base require --allow-policy-edit). Keep the
    /// per-lint ruling as an inline comment next to the entry, and prefer
    /// excluding the lint outright ONLY when its premise conflicts with a
    /// documented host design — genuine hygiene asks stay in the census.
    #[serde(default)]
    pub strict_excluded_lints: Vec<String>,
    /// Same contract as `strict_excluded_lints`, for the relaxed tier.
    #[serde(default)]
    pub relaxed_excluded_lints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesConfig {
    /// Additional project-specific small scalar/handle type names flagged inside `Box<T>` (PERF005).
    #[serde(default)]
    pub extra_small_types: Vec<String>,
    /// Maximum function body line count allowed with `#[inline(always)]` (PERF018).
    #[serde(default = "default_inline_always_max_lines")]
    pub inline_always_max_lines: usize,
    /// Callee names whose arguments are cold sinks for PERF012 (loop-hot
    /// format!/println! exemption). The built-in exemptions cover `Err(...)`
    /// and `#[cold]` functions; this extends the same semantics to named
    /// error-reporting sinks (e.g. `set_error_code(interp, &format!(...))`
    /// followed by `Err(...)` — the allocation fires once before the loop
    /// exits).
    #[serde(default)]
    pub extra_cold_callees: Vec<String>,
    /// Architecture-level lints (`ARCH001..ARCH012`) over the whole-workspace
    /// module graph, ported from deslop-please. Each lint is on by default
    /// and can be disabled individually under `[rules.arch]`; `layers`
    /// additionally configures `ARCH011`'s ordered layer names.
    #[serde(default)]
    pub arch: crate::arch::ArchConfig,
}

fn default_inline_always_max_lines() -> usize {
    DEFAULT_INLINE_ALWAYS_MAX_LINES
}

impl Default for RulesConfig {
    fn default() -> Self {
        Self {
            extra_small_types: Vec::new(),
            inline_always_max_lines: DEFAULT_INLINE_ALWAYS_MAX_LINES,
            extra_cold_callees: Vec::new(),
            arch: crate::arch::ArchConfig::default(),
        }
    }
}

impl ProjectConfig {
    pub fn load(path: &Path) -> Result<Self, String> {
        let raw = fs::read_to_string(path)
            .map_err(|e| format!("failed to read config {}: {e}", path.display()))?;
        toml::from_str(&raw)
            .map_err(|e| format!("failed to parse config {}: {e}", path.display()))
    }
}
