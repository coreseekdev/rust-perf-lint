# rust-perf-lint

Shared high-performance Rust lint rules, AST checker, compile-time cache-line/stack layout guards, and zero-leak Arena primitives for `coreseekdev` Rust workspaces (VMs, compilers, parsers, rendering/inference engines).

## What's Inside

| Layer | Component | Purpose |
|---|---|---|
| **L1** | `config/{strict,relaxed}/clippy.toml` + `config/workspace-lints.toml` | Native Clippy enforcement: bans `Rc`/`Arc`/`RefCell`/SipHash `HashMap`/`LinkedList`/`Box::leak`/`BufRead::lines`/`dbg!`/`eprintln!`, enforces `result_large_err` (64B), `assigning_clones`, `trivially_copy_pass_by_ref` (16B), `format_push_string`, `redundant_clone`, `vec_box`, and `#[expect(..., reason = "...")]` anti-bypass. |
| **L2** | `tools/perf-lint` (`syn` AST CLI) | Enforces `PERF001`–`PERF018`: `Rc<str>`, double indirection, `Rc<RefCell>`, scattered `Vec<Box>`/`Map<_,Rc>` (use Arena), `Box<SmallType>` (keep on stack), `Map<String,_>`, hot-loop regex/stdio/format traps, throwaway lookup allocs, `Vec::remove(0)`, allocating `sort_by_key`, UTF-8 `Vec<char>`/`chars().nth()`, case-folding comparisons, large `#[inline(always)]`, and `@hot-layout` cache-line tags. Built-in ratchet baseline engine. |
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

   [clippy]
   strict_packages = ["my-vm", "my-ir", "my-parser"]
   relaxed_packages = ["my-cli"]

   [rules]
   extra_small_types = ["Value", "NodeId"]
   inline_always_max_lines = 25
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

See [docs/PERF-LINT-GUIDE.md](docs/PERF-LINT-GUIDE.md) for the complete rule catalog, migration recipes, and TBD roadmap (Dylint / allocation budget gate).
