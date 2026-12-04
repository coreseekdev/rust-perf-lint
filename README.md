# rust-perf-lint

**公用 Rust 程序优化工具仓库**（shared Rust performance toolbox for `coreseekdev`
workspaces — VMs, compilers, parsers, rendering/inference engines, and any Rust
binary that wants its allocation and hot-path story told）:

| Layer | Component | Purpose |
|---|---|---|
| **L1** | `config/{strict,relaxed}/clippy.toml` + `config/workspace-lints.toml` | Native Clippy enforcement: bans `Rc`/`Arc`/`RefCell`/SipHash `HashMap`/`LinkedList`/`Box::leak`/`BufRead::lines`/`dbg!`/`eprintln!`, enforces `result_large_err` (64B), `assigning_clones`, `trivially_copy_pass_by_ref` (16B), `format_push_string`, `redundant_clone`, `vec_box`, and `#[expect(..., reason = "...")]` anti-bypass. |
| **L2** | `tools/perf-lint` (`syn` AST CLI) | Enforces `PERF001`–`PERF020` (per-file shapes) plus `ARCH001`–`ARCH012` (whole-workspace module-graph lints ported from deslop-please — sibling module cycles, tangled things, leaking fields, shallow modules, wide directories, long files, tests on the real clock — plus additions: over-wide `pub` items, hub modules, scattered impl blocks, layer violations, deep nesting), with bypass resistance: the whole heap-string class `{Rc,Arc,Box} x {str,String}` shares one rule id (type swaps cannot reduce counts), `type` aliases and import renames are expanded before matching, suppressions are accounted and ratcheted (plus an auditable suppression index), and the gate checks config scope/tamper. Built-in ratchet baseline engine. |
| **L3** | `crates/perf-guard` (`#![no_std]` + `alloc`, 0 deps) | Compile-time `assert_cache_line_aligned!`, `assert_cache_line_packed!`, `assert_stack_object!`, `CacheLineAligned<T>`, and drop-freed `DenseArena<T>`, `PoolArena<T>`, `StringArena` (4-byte `SymId` / `Handle<T>`). |
| **L4** | `scripts/type-size-audit.sh` | Nightly `-Zprint-type-sizes` Top-N size, cache-line count, and padding audit. |
| **L5** | `scripts/flamegraph.sh` + `scripts/perf-compare.sh` + `crates/alloc-probe` + `docs/PROFILING.md` | Profiling: CPU flamegraph harness (perf → gdb SIGABRT adaptive channels, generic command, `PERF_CALL_GRAPH`/`PERF_FREQ` knobs), interleaved A/B wall-time comparison harness (min-of-N, taskset pinning, append-only baseline — the audited graphviz-rs T9 gate protocol), drop-in counting global allocator (alloc/dealloc/realloc counts+bytes, live/peak, size-bucket histogram, section deltas), jemalloc heap-profiling recipe. |

## What's Inside

| Layer | Component | Purpose |
|---|---|---|
| **L1** | `config/{strict,relaxed}/clippy.toml` + `config/workspace-lints.toml` | Native Clippy enforcement: bans `Rc`/`Arc`/`RefCell`/SipHash `HashMap`/`LinkedList`/`Box::leak`/`BufRead::lines`/`dbg!`/`eprintln!`, enforces `result_large_err` (64B), `assigning_clones`, `trivially_copy_pass_by_ref` (16B), `format_push_string`, `redundant_clone`, `vec_box`, and `#[expect(..., reason = "...")]` anti-bypass. |
| **L2** | `tools/perf-lint` (`syn` AST CLI) | Enforces `PERF001`–`PERF020` (per-file shapes) plus `ARCH001`–`ARCH012` (whole-workspace module-graph lints ported from deslop-please — sibling module cycles, tangled things, leaking fields, shallow modules, wide directories, long files, tests on the real clock — plus additions: over-wide `pub` items, hub modules, scattered impl blocks, layer violations, deep nesting) with bypass resistance: the whole heap-string class `{Rc,Arc,Box} x {str,String}` shares one rule id (type swaps cannot reduce counts), `type` aliases and import renames are expanded before matching, suppressions are accounted and ratcheted, and the gate checks config scope/tamper. Covers: `Rc<str>`, double indirection, `Rc<RefCell>`, scattered `Vec<Box>`/`Map<_,Rc>` (use Arena), `Box<SmallType>` (keep on stack), `Map<String,_>`, hot-loop regex/stdio/format traps, throwaway lookup allocs, `Vec::remove(0)`, allocating `sort_by_key`, UTF-8 `Vec<char>`/`chars().nth()`, case-folding comparisons, large `#[inline(always)]`, float `.sum()` empty-iterator `-0.0` trap, and `@hot-layout` cache-line tags. Built-in ratchet baseline engine. |
| **L3** | `crates/perf-guard` (`#![no_std]` + `alloc`, 0 deps) | Compile-time `assert_cache_line_aligned!`, `assert_cache_line_packed!`, `assert_stack_object!`, `CacheLineAligned<T>`, and drop-freed `DenseArena<T>`, `PoolArena<T>`, `StringArena` (4-byte `SymId` / `Handle<T>`). |
| **L4** | `scripts/type-size-audit.sh` | Nightly `-Zprint-type-sizes` Top-N size, cache-line count, and padding audit. |

## Quick Integration as a Git Submodule

1. Add the submodule to your Rust repository:
   ```bash
   git submodule add https://github.com/coreseekdev/rust-perf-lint.git tools/rust-perf-lint
   ```

2. Create `perf-lint.toml` at your repository root:
   ```toml
   [tiers]
   strict = ["crates/my-vm", "crates/my-ir", "crates/my-parser"]
   relaxed = ["crates/my-cli"]
   # Deliberately outside the gate (must list everything not strict/relaxed):
   excluded = ["crates/my-scaffolding"]

   [clippy]
   strict_packages = ["my-vm", "my-ir", "my-parser"]
   relaxed_packages = ["my-cli"]
   # Host-level false-positive rulings: lints removed from the tier's clippy
   # flag list (policy — audited by the gate's policy-drift guard; keep the
   # per-lint ruling as an inline comment). Only exclude when a lint's premise
   # conflicts with a documented host design (e.g. suboptimal_flops on a
   # byte-fidelity port, where FMA rewrites change float results); genuine
   # hygiene asks stay in the census.
   strict_excluded_lints = ["clippy::suboptimal_flops"]

   [rules]
   extra_small_types = ["Value", "NodeId"]
   inline_always_max_lines = 25

   # Optional hard pin of the tool checkout (anti-tamper):
   # [tool]
   # pin = "ab6bd18b064d80a846ac6ac623d6e08bc3ac953e"
   ```

3. (Optional) Depend on `perf-guard` (zero dependencies, `no_std` + `wasm32`-safe):
   ```toml
   [workspace.dependencies]
   perf-guard = { path = "tools/rust-perf-lint/crates/perf-guard" }
   ```
   And copy `config/workspace-lints.toml` into your root `Cargo.toml` if you want bare `cargo clippy` to enforce the same rules.

4. Run the gate:
   ```bash
   # Verify the lint toolkit itself
   bash tools/rust-perf-lint/scripts/perf-lint.sh --self-test

   # Audit your workspace (report mode)
   bash tools/rust-perf-lint/scripts/perf-lint.sh --workspace . --mode report --tier strict

   # Enforce in CI (or ratchet against a baseline JSON)
   bash tools/rust-perf-lint/scripts/perf-lint.sh --workspace . --mode enforce --tier strict
   ```

5. Anti-gaming defaults (bypass resistance):
   - **Class-unified rules**: all six `{Rc,Arc,Box} × {str,String}` shapes share
     `PERF001` — swapping `Rc<str>` → `Box<str>` cannot reduce counts; the only
     accepted fix is interning (`perf_guard::StringArena` + `SymId`).
   - **Alias expansion**: file-local `type` aliases and `use ... as` renames of
     classified pointer types are expanded before matching (`PERF019` flags the
     alias definition itself).
   - **Accounted suppressions**: `perf-lint:expect(RULE, reason = "...")` shows
     up as `<RULE>-SUPPRESSED` in every report and is held by the ratchet
     baseline — new suppressions beyond baseline fail the gate. An optional
     suppression index (`perf-lint-suppressions.json`, `--suppressions`) audits
     every entry: stale entries (violation fixed while the comment lingers —
     the `#[expect]` semantics for comment suppressions) and unindexed new
     suppressions both fail enforce mode.
   - **Scope integrity**: every workspace member must be classified in
     `perf-lint.toml` `[tiers]` (strict / relaxed / excluded); re-pointing a
     tier at a missing path or double-tiering fails with exit 2.
   - **Policy + tool tamper guard**: the gate refuses to run from a dirty or
     locally-committed lint-tool checkout. Policy-file changes vs the
     merge-base require `--allow-policy-edit` — EXCEPT strict monotone
     decreases (`--policy-decrease` verdict): paying debt down auto-passes
     with a note, raising counts never does. Tool overrides are explicit and
     loud: `--allow-dirty-tool`, `--allow-tool-bump`.
     For CI, run the gate from a separate controlled clone of this repo rather
     than from the host's own submodule (see docs/PERF-LINT-GUIDE.md §L2.5).

6. Profile the host workspace with the L5 toolbox (see docs/PROFILING.md):
   ```bash
   # CPU flamegraph of any command (perf → gdb SIGABRT adaptive channels)
   bash tools/rust-perf-lint/scripts/flamegraph.sh -o profile-out/cpu -- ./target/release/myapp --workload
   # Interleaved A/B wall-time comparison (min-of-N, taskset, append-only baseline)
   bash tools/rust-perf-lint/scripts/perf-compare.sh \
     -a 'target/release/myapp --workload {file}' \
     -b 'reference/myapp --workload {file}' \
     --files corpus/*.case -r 5 -c 2,3
   ```

See [docs/PERF-LINT-GUIDE.md](docs/PERF-LINT-GUIDE.md) for the complete rule catalog, migration recipes, and TBD roadmap (Dylint / allocation budget gate).

## Playbooks (inlined knowledge, with upstream drift checks)

- [docs/PERF-PLAYBOOK.md](docs/PERF-PLAYBOOK.md) — 热路径写法与测量方法学（构建配置、分配纪律、min-of-N / A/A 噪声带），提炼自 [fast-anything](https://github.com/EL4CTEO/fast-anything)（MIT OR Apache-2.0，credit 与 pin 见文档头部）。
- [docs/PORTING-TO-RUST.md](docs/PORTING-TO-RUST.md) — 把其他语言的热点纯函数移植到 Rust：候选筛选、逐语言语义陷阱对照表、真实调用回放验证协议、可逆换入。
- `bash scripts/check-upstream.sh` — 检查 fast-anything 上游是否漂移（pin: `docs/upstream/fast-anything.toml`）。
