//! AST rule visitors implementing `PERF001`..=`PERF020`.
//!
//! Bypass resistance is built into the matcher design:
//! - The whole heap-string class (`{Rc,Arc,Box} x {str,String}`) shares ONE
//!   rule id (`PERF001`), so swapping between class members (`Rc<str>` ->
//!   `Box<str>`) cannot reduce violation counts.
//! - File-local `type` aliases and import renames of pointer types are
//!   expanded back to their canonical form at every use site (`PERF019`
//!   additionally flags the alias definition itself).
//! - Suppressions via `perf-lint:expect(..., reason)` are not hidden: they are
//!   reported as `<RULE>-SUPPRESSED` pseudo-findings that the ratchet baseline
//!   holds, so adding new suppressions is itself a regression.

use crate::{Diagnostic, RulesConfig, Tier};
use std::collections::BTreeMap;
use syn::spanned::Spanned;
use syn::visit::{self, Visit};
use syn::{
    Attribute, BinOp, Expr, ExprBinary, ExprCall, ExprClosure, ExprForLoop, ExprLit, ExprLoop,
    ExprMacro, ExprPath, ExprWhile, GenericArgument, ItemEnum, ItemFn, ItemMod, ItemStruct, Lit,
    Meta, Path, PathArguments, Type, TypePath, TypeReference, TypeTuple, UseTree,
};

const MAP_TYPES: &[&str] = &[
    "HashMap",
    "FxHashMap",
    "FxMap",
    "FxMapK",
    "FxHashedMap",
    "BTreeMap",
    "IndexMap",
];

const SET_TYPES: &[&str] = &["HashSet", "FxHashSet", "BTreeSet", "IndexSet"];

const SMALL_SCALAR_TYPES: &[&str] = &[
    "bool",
    "char",
    "u8",
    "u16",
    "u32",
    "u64",
    "u128",
    "usize",
    "i8",
    "i16",
    "i32",
    "i64",
    "i128",
    "isize",
    "f32",
    "f64",
    "NonZeroU8",
    "NonZeroU16",
    "NonZeroU32",
    "NonZeroU64",
    "NonZeroUsize",
    "NonZeroI32",
    "NonZeroI64",
    "SymId",
    "NameId",
    "ObjId",
    "Handle",
    "Value",
    "SrcSpan",
];

const GUARDED_CLIPPY_LINTS: &[&str] = &[
    "clippy::all",
    "clippy::perf",
    "clippy::disallowed_types",
    "clippy::disallowed_methods",
    "clippy::disallowed_macros",
    "clippy::rc_buffer",
    "clippy::rc_mutex",
    "clippy::box_collection",
    "clippy::vec_box",
    "clippy::redundant_allocation",
    "clippy::large_enum_variant",
    "clippy::large_types_passed_by_value",
    "clippy::boxed_local",
    "clippy::linkedlist",
    "clippy::ptr_arg",
    "clippy::format_push_string",
    "clippy::redundant_clone",
    "clippy::trivially_copy_pass_by_ref",
    "clippy::needless_pass_by_value",
    "clippy::unnecessary_box_returns",
    "clippy::inefficient_to_string",
    "clippy::zero_sized_map_values",
    "clippy::mutex_atomic",
    "clippy::mutex_integer",
    "clippy::result_large_err",
    "clippy::assigning_clones",
    "clippy::string_add",
    "clippy::string_add_assign",
    "clippy::cloned_ref_to_slice_refs",
    "clippy::significant_drop_tightening",
    "clippy::large_include_file",
];

pub fn check_file(
    file: &str,
    source: &str,
    ast: &syn::File,
    tier: Tier,
    include_tests: bool,
    rules_cfg: &RulesConfig,
) -> Vec<Diagnostic> {
    let lines: Vec<&str> = source.lines().collect();
    let has_layout_assert = source.contains("assert_cache_line_aligned!")
        || source.contains("assert_cache_line_packed!")
        || source.contains("assert_cache_line_packed_relaxed!")
        || source.contains("size_of::<");

    let (type_aliases, import_renames) = collect_aliases(ast);

    let mut visitor = PerfVisitor {
        file,
        lines: &lines,
        tier,
        include_tests,
        rules_cfg,
        has_layout_assert,
        type_aliases: &type_aliases,
        import_renames: &import_renames,
        in_fn_sig: false,
        loop_depth: 0,
        in_cold_err: false,
        cold_sink_depth: 0,
        diagnostics: Vec::new(),
    };
    visitor.visit_file(ast);
    visitor.diagnostics
}

struct PerfVisitor<'a> {
    file: &'a str,
    lines: &'a [&'a str],
    tier: Tier,
    include_tests: bool,
    rules_cfg: &'a RulesConfig,
    has_layout_assert: bool,
    type_aliases: &'a BTreeMap<String, Type>,
    import_renames: &'a BTreeMap<String, String>,
    in_fn_sig: bool,
    loop_depth: usize,
    in_cold_err: bool,
    /// Greater than zero while visiting arguments of a configured cold sink
    /// callee (`rules_cfg.extra_cold_callees`) — format!/println! inside
    /// these arguments is a once-per-exit construction, not a hot-loop one.
    cold_sink_depth: usize,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> PerfVisitor<'a> {
    /// Suppress check that also extracts the documented `reason = "..."` so
    /// the `<RULE>-SUPPRESSED` pseudo-finding (and the suppression index)
    /// carries the audit rationale.
    fn suppression_reason(&self, line: usize, rule: &str) -> Option<String> {
        let check_line = |idx: usize| -> Option<String> {
            let text = self.lines.get(idx)?;
            let marker = text
                .find("perf-lint:expect(")
                .map(|pos| &text[pos + "perf-lint:expect(".len()..])
                .or_else(|| {
                    text.find("rtcl-lint:expect(")
                        .map(|pos| &text[pos + "rtcl-lint:expect(".len()..])
                })?;
            // Rule names never contain commas and always lead the marker;
            // the reason is the quoted string after `reason = "` — located
            // independently of any `)` inside the reason text.
            let has_rule = marker.split(',').next().is_some_and(|r| r.trim() == rule);
            if !has_rule {
                return None;
            }
            let pos = marker.find("reason = \"")?;
            let tail = &marker[pos + "reason = \"".len()..];
            let reason = tail.split('"').next().unwrap_or("");
            if reason.is_empty() {
                return None;
            }
            Some(reason.to_string())
        };

        if line == 0 {
            return None;
        }
        // The marker lives on the flagged line itself (trailing comment) or
        // in the contiguous comment block immediately above it (the site's
        // own leading comment lines): walk up over comment-only lines and
        // stop at the first code line. This supports stacked
        // `perf-lint:expect` comments of different rules on one site while
        // preventing a marker for site X from suppressing the unrelated site
        // Y a couple of lines below it (a bare "within N lines above" window
        // bleeds across dense struct fields — each marker would also
        // suppress the neighbours, silently deflating the ratchet baseline).
        // `lines` is 0-based: the flagged line's own index is `line - 1`.
        if let Some(reason) = check_line(line - 1) {
            return Some(reason);
        }
        if line >= 2 {
            let mut idx = line - 2; // 0-based index of the line directly above
            loop {
                let Some(text) = self.lines.get(idx) else {
                    break;
                };
                if !text.trim_start().starts_with("//") {
                    break;
                }
                if let Some(reason) = check_line(idx) {
                    return Some(reason);
                }
                if idx == 0 {
                    break;
                }
                idx -= 1;
            }
        }
        None
    }

    fn emit(&mut self, line: usize, rule: &str, message: impl Into<String>, help: impl Into<String>) {
        let message = message.into();
        if let Some(reason) = self.suppression_reason(line, rule) {
            // Suppressions are accounted, not hidden: they surface as a
            // `<RULE>-SUPPRESSED` pseudo-finding that the ratchet baseline
            // holds and the suppression index audits, so spraying suppressions
            // with plausible-sounding reasons is itself a countable regression.
            self.diagnostics.push(Diagnostic {
                file: self.file.to_string(),
                line,
                rule: format!("{rule}-SUPPRESSED"),
                message,
                help: reason,
            });
            return;
        }
        self.diagnostics.push(Diagnostic {
            file: self.file.to_string(),
            line,
            rule: rule.to_string(),
            message,
            help: help.into(),
        });
    }

    fn check_attrs(&mut self, attrs: &[Attribute]) {
        for attr in attrs {
            if !attr.path().is_ident("allow") {
                continue;
            }
            let tokens = match &attr.meta {
                Meta::List(list) => list.tokens.to_string(),
                _ => continue,
            };
            let normalized: String = tokens.chars().filter(|c| !c.is_whitespace()).collect();
            for guarded in GUARDED_CLIPPY_LINTS {
                if normalized.contains(guarded) {
                    self.emit(
                        attr.span().start().line,
                        "PERF011",
                        format!("bare `#[allow({guarded})]` bypasses performance lint"),
                        "replace with `#[expect(..., reason = \"...\")]` so the exception is audited and fails if stale",
                    );
                }
            }
        }
    }

    fn check_inline_always_size(
        &mut self,
        fn_name: &str,
        attrs: &[Attribute],
        body_span: proc_macro2::Span,
    ) {
        let Some(attr) = attrs.iter().find(|a| {
            a.path().is_ident("inline")
                && matches!(&a.meta, Meta::List(l) if l.tokens.to_string().trim() == "always")
        }) else {
            return;
        };
        let start = body_span.start().line;
        let end = body_span.end().line;
        let span_lines = end.saturating_sub(start) + 1;
        let max_lines = self.rules_cfg.inline_always_max_lines;
        if span_lines > max_lines {
            self.emit(
                attr.span().start().line,
                "PERF018",
                format!(
                    "`#[inline(always)]` on large function `{fn_name}` ({span_lines} lines > {max_lines}) risks i-cache bloat and stack-frame expansion"
                ),
                "use plain `#[inline]` or split the hot fast-path from a `#[cold] #[inline(never)]` slow-path",
            );
        }
    }

    fn check_hot_layout_attrs(&mut self, name: &str, line: usize, attrs: &[Attribute]) {
        let mut is_hot_tagged = false;
        let mut is_exempt = false;
        let mut repr_align: Option<usize> = None;

        for attr in attrs {
            if attr.path().is_ident("doc") {
                if let Meta::NameValue(nv) = &attr.meta {
                    if let Expr::Lit(ExprLit {
                        lit: Lit::Str(s), ..
                    }) = &nv.value
                    {
                        let v = s.value();
                        if v.contains("@hot-layout") || v.contains("@cache-line") {
                            is_hot_tagged = true;
                        }
                        if v.contains("@cache-line-exempt(") {
                            is_exempt = true;
                        }
                    }
                }
            } else if attr.path().is_ident("repr") {
                if let Meta::List(list) = &attr.meta {
                    let s = list.tokens.to_string();
                    if let Some(pos) = s.find("align") {
                        let tail = &s[pos + "align".len()..];
                        let digits: String = tail
                            .chars()
                            .skip_while(|c| !c.is_ascii_digit())
                            .take_while(|c| c.is_ascii_digit())
                            .collect();
                        if let Ok(n) = digits.parse::<usize>() {
                            repr_align = Some(n);
                        }
                    }
                }
            }
        }

        if !is_hot_tagged || is_exempt {
            return;
        }

        match repr_align {
            Some(a) if a >= 64 && a % 64 == 0 => {
                // Full cache-line aligned: valid.
            }
            Some(a) if (a == 8 || a == 16 || a == 32) && self.has_layout_assert => {
                // Sub-cache-line packed (divides 64B) with explicit compile-time layout assert: valid.
            }
            Some(a) => {
                self.emit(
                    line,
                    "PERF010",
                    format!(
                        "hot type `{name}` has `#[repr(align({a}))]` which is not 64B cache-line aligned (or lacks compile-time packed assertion)"
                    ),
                    "use `#[repr(C, align(64))]` + `assert_cache_line_aligned!`, or `align(8/16/32)` + `assert_cache_line_packed!`, or document `@cache-line-exempt(reason)`",
                );
            }
            None => {
                self.emit(
                    line,
                    "PERF010",
                    format!("hot type `{name}` tagged `@hot-layout`/`@cache-line` is missing cache-line alignment `#[repr(align(64))]`"),
                    "add `#[repr(C, align(64))]` (or `#[repr(C, align(32))]` + `assert_cache_line_packed!` for half-line types like ValueInner), or `@cache-line-exempt(reason)`",
                );
            }
        }
    }

    fn inspect_type(&mut self, ty: &Type) {
        match ty {
            Type::Path(tp) => self.inspect_type_path(tp),
            Type::Reference(tr) => self.inspect_type_ref(tr),
            _ => {}
        }
    }

    fn inspect_type_ref(&mut self, tr: &TypeReference) {
        if !self.in_fn_sig {
            return;
        }
        let Type::Path(inner) = tr.elem.as_ref() else {
            return;
        };
        let Some(ident) = last_ident(&inner.path) else {
            return;
        };
        // Passing `&mut Vec<T>` / `&mut String` as a reusable output buffer is a
        // recommended Rust performance practice (avoids allocating a fresh return buffer).
        if tr.mutability.is_some() && matches!(ident.as_str(), "Vec" | "String") {
            return;
        }
        if matches!(ident.as_str(), "Rc" | "Arc" | "Box" | "String" | "Vec") {
            let line = tr.span().start().line;
            self.emit(
                line,
                "PERF009",
                format!("function signature passes reference to heap container `&{ident}`"),
                match ident.as_str() {
                    "String" => "take `&str` (or 4-byte `perf_guard::SymId` backed by `perf_guard::StringArena`) instead of `&String`",
                    "Vec" => "take `&[T]` instead of `&Vec<T>`",
                    _ => "take `&T` / `&str` / `&[T]` (or `perf_guard::SymId` from `perf_guard::StringArena` for strings) instead of `&Rc<T>` / `&Arc<T>` / `&Box<T>`",
                },
            );
        }
    }

    fn inspect_type_path(&mut self, tp: &TypePath) {
        // Expand file-local type aliases (`type N = Box<str>`) and import
        // renames (`use std::rc::Rc as Shared`) back to their canonical form
        // so aliasing cannot hide banned types from the matchers below. The
        // diagnostic line stays on the use site, not the alias definition.
        let mut resolved = tp;
        // Chain depth is capped: real-world alias chains are short, and the
        // cap keeps pathological alias cycles bounded.
        for _ in 0..4 {
            let Some(ident) = last_ident(&resolved.path) else {
                break;
            };
            let Some(target) = self.type_aliases.get(&ident) else {
                break;
            };
            match target {
                Type::Path(next) => {
                    resolved = next;
                }
                _ => break,
            }
        }
        let Some(seg) = resolved.path.segments.last() else {
            return;
        };
        let mut outer = seg.ident.to_string();
        if let Some(canonical) = self.import_renames.get(&outer) {
            outer = canonical.clone();
        }
        let line = tp.span().start().line;

        // PERF007: explicit std::collections::{HashMap, HashSet, LinkedList}.
        // Allow zero-dep custom-hasher aliases such as
        // `std::collections::HashMap<K, V, BuildHasherDefault<FxHasher>>` and
        // `std::collections::HashSet<K, BuildHasherDefault<FxHasher>>` — those
        // explicitly replace SipHash 1-3 (only reject when the hasher arg is
        // omitted or explicitly `RandomState`).
        if is_std_collections_path(&tp.path) {
            if matches!(outer.as_str(), "HashMap" | "HashSet") && self.tier == Tier::Strict {
                let has_custom_hasher = match &seg.arguments {
                    PathArguments::AngleBracketed(args) => {
                        let targs: Vec<&Type> = args
                            .args
                            .iter()
                            .filter_map(|a| match a {
                                GenericArgument::Type(t) => Some(t),
                                _ => None,
                            })
                            .collect();
                        let hasher_idx = if outer == "HashMap" { 2 } else { 1 };
                        targs
                            .get(hasher_idx)
                            .is_some_and(|h| !is_random_state_type(h))
                    }
                    _ => false,
                };
                if !has_custom_hasher {
                    self.emit(
                        line,
                        "PERF007",
                        format!("`std::collections::{outer}` uses slow SipHash 1-3"),
                        "use `FxHashMap`/`FxHashSet` or `hashbrown` with a fast hasher",
                    );
                }
            } else if outer == "LinkedList" {
                self.emit(
                    line,
                    "PERF007",
                    "`std::collections::LinkedList` causes pointer-chasing cache misses",
                    "use `Vec`, `VecDeque`, `SmallVec`, or `PoolArena`",
                );
            }
        }

        let PathArguments::AngleBracketed(args) = &seg.arguments else {
            return;
        };
        let type_args: Vec<&Type> = args
            .args
            .iter()
            .filter_map(|a| match a {
                GenericArgument::Type(t) => Some(t),
                _ => None,
            })
            .collect();

        if type_args.is_empty() {
            return;
        }

        // PERF001 / PERF002 / PERF003: Rc<...> / Arc<...>
        if outer == "Rc" || outer == "Arc" {
            if let Some(inner_name) = first_type_ident(type_args[0]) {
                match inner_name.as_str() {
                    "str" | "String" => {
                        self.emit(
                            line,
                            "PERF001",
                            format!("`{outer}<{inner_name}>` is never recommended: wastes 16B fat-ptr + per-string heap alloc + refcount traffic"),
                            "recommended: use `perf_guard::StringArena` + 4-byte `perf_guard::SymId` (single contiguous buffer, O(1) u32 eq, freed on Drop), or borrow `&str`",
                        );
                    }
                    "Vec" | "Box" => {
                        self.emit(
                            line,
                            "PERF002",
                            format!("`{outer}<{inner_name}<...>>` creates double heap indirection"),
                            "use `Rc<[T]>` / `Box<[T]>` or a contiguous Arena slice `(off: u32, len: u32)`",
                        );
                    }
                    "RefCell" | "Mutex" | "RwLock" if self.tier == Tier::Strict => {
                        self.emit(
                            line,
                            "PERF003",
                            format!("`{outer}<{inner_name}<...>>` adds runtime borrow/lock overhead and heap indirection in strict VM/host code"),
                            "keep ownership in the parent struct or use `perf_guard::PoolArena<T>` + 4-byte `Handle<T>`",
                        );
                    }
                    _ => {}
                }
            }
        }

        // PERF001 (heap-string class) / PERF002 / PERF005: Box<...>
        //
        // `Box<str>` / `Box<String>` share the PERF001 rule id with
        // `Rc<str>` / `Arc<str>` / `Rc<String>` / `Arc<String>` on purpose:
        // a swap between members of the heap-string class (e.g. the classic
        // `Rc<str>` -> `Box<str>` rewrite that only silences the lint without
        // removing the heap allocation or the indirection) keeps the count
        // flat and can never look like progress. The only real fix is
        // interning (`perf_guard::StringArena` + 4-byte `SymId`).
        if outer == "Box" {
            if let Some(inner_name) = first_type_ident(type_args[0]) {
                if matches!(inner_name.as_str(), "str" | "String") {
                    self.emit(
                        line,
                        "PERF001",
                        format!("`Box<{inner_name}>` is in the same heap-string class as `Rc<str>`/`Arc<str>`: still pays 16B fat-ptr + per-string heap alloc + full copy on clone"),
                        "recommended: store identifiers in `perf_guard::StringArena` and pass 4-byte `perf_guard::SymId` (single contiguous buffer, O(1) u32 eq, freed on Drop), or borrow `&str`",
                    );
                } else if inner_name == "Vec" {
                    self.emit(
                        line,
                        "PERF002",
                        "`Box<Vec<T>>` creates needless double heap indirection",
                        "use `Vec<T>` / `Box<[T]>` directly",
                    );
                }
            }
            if self.tier == Tier::Strict
                && is_small_stack_type(type_args[0], &self.rules_cfg.extra_small_types)
            {
                self.emit(
                    line,
                    "PERF005",
                    "`Box<SmallType>` heap-allocates a small scalar/handle object",
                    "store small data objects directly on the stack or inline in structs (<= 64B)",
                );
            }
        }

        // PERF004: Vec<Box<T>> / Vec<Rc<T>> / Vec<Arc<T>>
        if outer == "Vec" && self.tier == Tier::Strict {
            if let Some(inner_name) = first_type_ident(type_args[0]) {
                if matches!(inner_name.as_str(), "Box" | "Rc" | "Arc") && !is_dyn_trait_wrapper(type_args[0]) {
                    self.emit(
                        line,
                        "PERF004",
                        format!("`Vec<{inner_name}<T>>` scatters bulk objects across individual heap allocations"),
                        "store bulk small objects contiguously in `Vec<T>`, `DenseArena<T>`, or `PoolArena<T>` + 4-byte `Handle<T>`",
                    );
                }
            }
        }

        // PERF004: SmallVec<[Box<T>; N]> / SmallVec<[Rc<T>; N]>
        if outer == "SmallVec" && self.tier == Tier::Strict {
            if let Type::Array(arr) = type_args[0] {
                if let Some(inner_name) = first_type_ident(&arr.elem) {
                    if matches!(inner_name.as_str(), "Box" | "Rc" | "Arc")
                        && !is_dyn_trait_wrapper(&arr.elem)
                    {
                        self.emit(
                            line,
                            "PERF004",
                            format!("`SmallVec<[{inner_name}<T>; N]>` still heap-allocates every element"),
                            "store elements inline `SmallVec<[T; N]>` or in an `Arena<T>` using 4-byte `Handle<T>`",
                        );
                    }
                }
            }
        }

        // PERF006 & PERF004 on Map types
        if MAP_TYPES.contains(&outer.as_str()) && self.tier == Tier::Strict {
            if let Some(key_ident) = first_type_ident(type_args[0]) {
                if key_ident == "String" {
                    self.emit(
                        line,
                        "PERF006",
                        format!("`{outer}<String, _>` allocates a heap String per key and hashes bytes on lookup"),
                        "recommended: intern keys in `perf_guard::StringArena` and key the map by 4-byte `perf_guard::SymId`",
                    );
                }
            }
            if type_args.len() >= 2 {
                if let Some(val_ident) = first_type_ident(type_args[1]) {
                    if matches!(val_ident.as_str(), "Box" | "Rc" | "Arc")
                        && !is_dyn_trait_wrapper(type_args[1])
                    {
                        self.emit(
                            line,
                            "PERF004",
                            format!("`{outer}<_, {val_ident}<V>>` scatters map values across per-entry heap allocations"),
                            "store values in `perf_guard::PoolArena<V>` and map keys to 4-byte `Handle<V>` (or inline `V`)",
                        );
                    }
                }
            }
        }

        // PERF006 on Set types
        if SET_TYPES.contains(&outer.as_str()) && self.tier == Tier::Strict {
            if let Some(key_ident) = first_type_ident(type_args[0]) {
                if key_ident == "String" {
                    self.emit(
                        line,
                        "PERF006",
                        format!("`{outer}<String>` allocates a heap String per entry"),
                        "recommended: intern names in `perf_guard::StringArena` and store 4-byte `perf_guard::SymId` (`FxHashSet<SymId>`)",
                    );
                }
            }
        }
    }

    fn inspect_use_tree(&mut self, prefix: &[String], tree: &UseTree) {
        match tree {
            UseTree::Path(p) => {
                let mut next = prefix.to_vec();
                next.push(p.ident.to_string());
                self.inspect_use_tree(&next, &p.tree);
            }
            UseTree::Name(n) => {
                let name = n.ident.to_string();
                self.check_import(prefix, &name, n.span().start().line);
            }
            UseTree::Rename(r) => {
                let name = r.ident.to_string();
                self.check_import(prefix, &name, r.span().start().line);
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.inspect_use_tree(prefix, item);
                }
            }
            UseTree::Glob(_) => {}
        }
    }

    fn check_import(&mut self, prefix: &[String], name: &str, line: usize) {
        let is_std_collections = prefix.len() >= 2
            && prefix[prefix.len() - 2] == "std"
            && prefix[prefix.len() - 1] == "collections";
        if !is_std_collections {
            return;
        }
        if matches!(name, "HashMap" | "HashSet") && self.tier == Tier::Strict {
            self.emit(
                line,
                "PERF007",
                format!("importing `std::collections::{name}` brings in slow SipHash 1-3"),
                "use `FxHashMap`/`FxHashSet` or `hashbrown` with a fast hasher",
            );
        } else if name == "LinkedList" {
            self.emit(
                line,
                "PERF007",
                "importing `std::collections::LinkedList` encourages cache-hostile linked lists",
                "use `Vec`, `VecDeque`, `SmallVec`, or `PoolArena`",
            );
        }
    }

    /// PERF019: a `type` alias that resolves (possibly through a chain) to a
    /// banned heap-string type. The definition itself is flagged in addition
    /// to every use site (which is flagged as `PERF001` after alias
    /// expansion), so introducing an alias is a violation, not a clean bypass.
    fn check_heap_str_alias(&mut self, node: &syn::ItemType) {
        let name = node.ident.to_string();
        let mut cur: &Type = &node.ty;
        let mut depth = 0usize;
        let mut found: Option<(String, String)> = None;
        loop {
            if let Some(class) = heap_string_class(cur) {
                found = Some(class);
                break;
            }
            if depth >= 4 {
                break;
            }
            let Some(next_ident) = first_type_ident(cur) else {
                break;
            };
            let Some(next) = self.type_aliases.get(&next_ident) else {
                break;
            };
            cur = next;
            depth += 1;
        }
        if let Some((outer, inner)) = found {
            self.emit(
                node.ident.span().start().line,
                "PERF019",
                format!("type alias `{name}` resolves to banned heap-string type `{outer}<{inner}>` — an alias does not bypass PERF001"),
                "recommended: store identifiers in `perf_guard::StringArena` and pass 4-byte `perf_guard::SymId`, or borrow `&str`",
            );
        }
    }
}

impl<'ast, 'a> Visit<'ast> for PerfVisitor<'a> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if !self.include_tests && is_cfg_test(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        visit::visit_item_mod(self, node);
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if !self.include_tests && (is_cfg_test(&node.attrs) || is_test_fn(&node.attrs)) {
            return;
        }
        self.check_attrs(&node.attrs);
        self.check_inline_always_size(&node.sig.ident.to_string(), &node.attrs, node.block.span());
        let prev_cold = self.in_cold_err;
        if is_cold_attr(&node.attrs) {
            self.in_cold_err = true;
        }
        self.in_fn_sig = true;
        visit::visit_signature(self, &node.sig);
        self.in_fn_sig = false;
        visit::visit_block(self, &node.block);
        self.in_cold_err = prev_cold;
    }

    fn visit_impl_item_fn(&mut self, node: &'ast syn::ImplItemFn) {
        if !self.include_tests && (is_cfg_test(&node.attrs) || is_test_fn(&node.attrs)) {
            return;
        }
        self.check_attrs(&node.attrs);
        self.check_inline_always_size(&node.sig.ident.to_string(), &node.attrs, node.block.span());
        let prev_cold = self.in_cold_err;
        if is_cold_attr(&node.attrs) {
            self.in_cold_err = true;
        }
        self.in_fn_sig = true;
        visit::visit_signature(self, &node.sig);
        self.in_fn_sig = false;
        visit::visit_block(self, &node.block);
        self.in_cold_err = prev_cold;
    }

    fn visit_item_struct(&mut self, node: &'ast ItemStruct) {
        if !self.include_tests && is_cfg_test(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        self.check_hot_layout_attrs(&node.ident.to_string(), node.ident.span().start().line, &node.attrs);
        visit::visit_item_struct(self, node);
    }

    fn visit_item_type(&mut self, node: &'ast syn::ItemType) {
        if !self.include_tests && is_cfg_test(&node.attrs) {
            return;
        }
        self.check_heap_str_alias(node);
        visit::visit_item_type(self, node);
    }

    fn visit_item_enum(&mut self, node: &'ast ItemEnum) {
        if !self.include_tests && is_cfg_test(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        self.check_hot_layout_attrs(&node.ident.to_string(), node.ident.span().start().line, &node.attrs);
        visit::visit_item_enum(self, node);
    }

    fn visit_item_use(&mut self, node: &'ast syn::ItemUse) {
        if !self.include_tests && is_cfg_test(&node.attrs) {
            return;
        }
        self.check_attrs(&node.attrs);
        self.inspect_use_tree(&[], &node.tree);
        visit::visit_item_use(self, node);
    }

    fn visit_type(&mut self, node: &'ast Type) {
        self.inspect_type(node);
        visit::visit_type(self, node);
    }

    fn visit_expr_for_loop(&mut self, node: &'ast ExprForLoop) {
        visit::visit_expr(self, &node.expr);
        self.loop_depth += 1;
        visit::visit_block(self, &node.body);
        self.loop_depth -= 1;
    }

    fn visit_expr_while(&mut self, node: &'ast ExprWhile) {
        self.loop_depth += 1;
        visit::visit_expr(self, &node.cond);
        visit::visit_block(self, &node.body);
        self.loop_depth -= 1;
    }

    fn visit_expr_loop(&mut self, node: &'ast ExprLoop) {
        self.loop_depth += 1;
        visit::visit_block(self, &node.body);
        self.loop_depth -= 1;
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if self.loop_depth > 0 {
            if let Some(mac_name) = last_ident(&mac.path) {
                let line = mac.path.span().start().line;
                match mac_name.as_str() {
                    "println" | "print" | "eprintln" | "eprint" => {
                        self.emit(
                            line,
                            "PERF012",
                            format!("`{mac_name}!` inside a loop acquires the global stdio lock on every iteration"),
                            "lock stdout/stderr once before the loop (`let mut out = BufWriter::new(io::stdout().lock());`) and use `writeln!(out, ...)`",
                        );
                    }
                    "format"
                        if self.tier == Tier::Strict
                            && !self.in_cold_err
                            && self.cold_sink_depth == 0 =>
                    {
                        self.emit(
                            line,
                            "PERF012",
                            "`format!` inside a hot loop allocates a fresh heap `String` on every iteration",
                            "hoist a reusable `String` buffer outside the loop (`buf.clear(); write!(buf, ...)`) or mark the cold error path `#[cold]`",
                        );
                    }
                    _ => {}
                }
            }
        }
        visit::visit_macro(self, mac);
    }

    fn visit_expr_call(&mut self, node: &'ast ExprCall) {
        let mut enters_cold_err = false;
        let mut enters_cold_sink = false;
        if let Expr::Path(ExprPath { path, .. }) = node.func.as_ref() {
            let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
            let line = path.span().start().line;
            if let Some(last) = segs.last() {
                if last == "Err" || (segs.len() >= 2 && segs[segs.len() - 2] == "Error") {
                    enters_cold_err = true;
                }
                if self
                    .rules_cfg
                    .extra_cold_callees
                    .iter()
                    .any(|c| c == last.as_str())
                {
                    enters_cold_sink = true;
                }
            }
            let tail2 = if segs.len() >= 2 {
                Some((segs[segs.len() - 2].as_str(), segs[segs.len() - 1].as_str()))
            } else {
                None
            };

            if let Some((ty_name, fn_name)) = tail2 {
                // PERF008: Box::leak / Vec::leak / String::leak / mem::forget
                if (matches!(ty_name, "Box" | "Vec" | "String") && fn_name == "leak")
                    || (ty_name == "mem" && fn_name == "forget" && self.tier == Tier::Strict)
                {
                    self.emit(
                        line,
                        "PERF008",
                        format!("`{ty_name}::{fn_name}` permanently leaks memory across Interp/WASM lifetimes"),
                        "recommended: store strings in `perf_guard::StringArena` (4-byte `SymId`) or objects in `perf_guard::PoolArena` — freed on `Drop`",
                    );
                }

                // PERF005: Box::new(<literal>)
                if ty_name == "Box"
                    && fn_name == "new"
                    && self.tier == Tier::Strict
                    && node.args.len() == 1
                    && matches!(node.args.first(), Some(Expr::Lit(_)))
                {
                    self.emit(
                        line,
                        "PERF005",
                        "`Box::new(<literal>)` heap-allocates a tiny scalar value",
                        "keep small values directly on the stack instead of boxing",
                    );
                }

                // PERF012: Regex compilation inside loops
                if self.loop_depth > 0
                    && matches!(ty_name, "Regex" | "RegexBuilder" | "RegexSet")
                    && fn_name == "new"
                {
                    self.emit(
                        line,
                        "PERF012",
                        format!("`{ty_name}::new` inside a loop recompiles the regex on every iteration"),
                        "compile the regex once outside the loop (or cache with `OnceLock` / compiled cache)",
                    );
                }
            }
        }
        let prev_cold = self.in_cold_err;
        if enters_cold_err {
            self.in_cold_err = true;
        }
        let prev_sink = self.cold_sink_depth;
        if enters_cold_sink {
            self.cold_sink_depth += 1;
        }
        visit::visit_expr_call(self, node);
        self.cold_sink_depth = prev_sink;
        self.in_cold_err = prev_cold;
    }

    fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
        let method = node.method.to_string();
        let line = node.method.span().start().line;

        // PERF008: `.leak()` on String/Vec/Box
        if method == "leak" && node.args.is_empty() {
            self.emit(
                line,
                "PERF008",
                "`.leak()` permanently leaks heap memory across Interp/WASM lifetimes",
                "recommended: store strings in `perf_guard::StringArena` (4-byte `SymId`) or objects in `perf_guard::{DenseArena, PoolArena}` — freed on `Drop`",
            );
        }

        // PERF013: Throwaway String allocation solely for map/set lookup
        if matches!(
            method.as_str(),
            "get" | "get_mut" | "contains_key" | "remove" | "remove_entry" | "get_key_value" | "contains"
        ) && node.args.len() == 1
        {
            if let Some(arg) = node.args.first() {
                if is_throwaway_string_alloc(arg) {
                    self.emit(
                        line,
                        "PERF013",
                        format!("`.{method}(...)` allocates a temporary heap `String` solely for lookup"),
                        "pass `&str` directly via `Borrow<str>`, or look up via `perf_guard::StringArena::lookup(&str) -> Option<SymId>`",
                    );
                }
            }
        }

        // PERF014: O(N) front shift via Vec::remove(0) (bare 0, never map.remove(&0))
        if method == "remove" && node.args.len() == 1 {
            if let Some(arg) = node.args.first() {
                if is_bare_zero_lit(arg) {
                    self.emit(
                        line,
                        "PERF014",
                        "`.remove(0)` shifts all remaining elements (O(N) memmove; O(N^2) in loops)",
                        "use `VecDeque::pop_front()`, `swap_remove(0)` when order does not matter, or reverse + `pop()`",
                    );
                }
            }
        }

        // PERF015: Allocating key extractor inside sort_by_key / sort_unstable_by_key
        if matches!(method.as_str(), "sort_by_key" | "sort_unstable_by_key") && node.args.len() == 1 {
            if let Some(Expr::Closure(closure)) = node.args.first() {
                if closure_allocates_key(closure) {
                    self.emit(
                        line,
                        "PERF015",
                        format!("`.{method}(|...| ...)` allocates a key on every comparison (O(N log N) allocations)"),
                        "use `.sort_by_cached_key(...)` (O(N)) or zero-allocation `.sort_unstable_by(|a, b| ...)`",
                    );
                }
            }
        }

        // PERF016: UTF-8 char traps — `.chars().collect::<Vec<char>>()` & loop `.chars().nth(...)`
        if method == "collect" && is_chars_call(&node.receiver) && turbofish_is_vec_char(node) {
            self.emit(
                line,
                "PERF016",
                "`.chars().collect::<Vec<char>>()` allocates 4 bytes per char on the heap (4x UTF-8 bloat)",
                "iterate `&str` directly via `.bytes()`, `.chars()`, or `.char_indices()` without materializing `Vec<char>`",
            );
        }
        if self.loop_depth > 0 && method == "nth" && is_chars_call(&node.receiver) {
            self.emit(
                line,
                "PERF016",
                "`.chars().nth(...)` inside a loop rescans UTF-8 from byte 0 every iteration (O(N^2))",
                "advance a single `.chars()` / `.char_indices()` iterator outside the loop, or index ASCII bytes directly",
            );
        }

        // PERF020 (turbofish form): `.sum::<f32|f64>()` — the empty-iterator
        // result is `-0.0` (std's float `Sum` identity), not `0.0`.
        if method == "sum" && node.args.is_empty() {
            if let Some(float_ty) = turbofish_float_type(node) {
                self.emit(
                    line,
                    "PERF020",
                    format!(
                        "`.sum::<{float_ty}>()` of an empty iterator yields `-0.0` (std's float `Sum` identity), not `0.0` — it prints as `-0` and fails sign-sensitive comparisons"
                    ),
                    "use `.fold(0.0, |a, x| a + x)` when empty must mean `+0.0` (e.g. porting Python/JavaScript `sum` semantics — docs/PORTING-TO-RUST.md §2.3)",
                );
            }
        }

        let enters_cold_sink = self
            .rules_cfg
            .extra_cold_callees
            .iter()
            .any(|c| c == method.as_str());
        if enters_cold_sink {
            // Only the sink's arguments are cold — visit receiver outside cold_sink_depth.
            visit::visit_expr(self, &node.receiver);
            let prev_sink = self.cold_sink_depth;
            self.cold_sink_depth += 1;
            for arg in &node.args {
                visit::visit_expr(self, arg);
            }
            self.cold_sink_depth = prev_sink;
        } else {
            visit::visit_expr_method_call(self, node);
        }
    }

    fn visit_local(&mut self, node: &'ast syn::Local) {
        // PERF020 (ascribed form): `let x: f32|f64 = ....sum();` — the
        // ascription pins `Iterator::sum`'s output type, so the items are
        // floats and the empty-iterator `-0.0` trap applies. Sites with a
        // turbofish are left to the method-call form (no double report).
        if let syn::Pat::Type(pat_ty) = &node.pat {
            let ty = pat_ty.ty.as_ref();
            if is_float_type(ty) {
                if let Some(init) = &node.init {
                    let mut expr = init.expr.as_ref();
                    loop {
                        match expr {
                            Expr::Paren(p) => expr = p.expr.as_ref(),
                            Expr::Group(g) => expr = g.expr.as_ref(),
                            _ => break,
                        }
                    }
                    if let Expr::MethodCall(mc) = expr {
                        if mc.method == "sum" && mc.args.is_empty() && mc.turbofish.is_none() {
                            let ty_name = first_type_ident(ty).unwrap_or_else(|| "f64".to_string());
                            self.emit(
                                mc.method.span().start().line,
                                "PERF020",
                                format!(
                                    "`let ...: {ty_name} = ....sum()` — `.sum()` of an empty iterator yields `-0.0` (std's float `Sum` identity), not `0.0`"
                                ),
                                "use `.fold(0.0, |a, x| a + x)` when empty must mean `+0.0` (e.g. porting Python/JavaScript `sum` semantics — docs/PORTING-TO-RUST.md §2.3)",
                            );
                        }
                    }
                }
            }
        }
        visit::visit_local(self, node);
    }

    fn visit_expr_binary(&mut self, node: &'ast ExprBinary) {
        // PERF017: Allocating case conversion solely for equality comparison
        if matches!(node.op, BinOp::Eq(_) | BinOp::Ne(_)) {
            if let Some(m) = case_alloc_method(&node.left).or_else(|| case_alloc_method(&node.right))
            {
                self.emit(
                    node.op.span().start().line,
                    "PERF017",
                    format!("`.{m}()` allocates a heap `String` solely for an equality comparison"),
                    "use zero-allocation `.eq_ignore_ascii_case(...)` for ASCII comparisons, or normalize once before comparing",
                );
            }
        }
        visit::visit_expr_binary(self, node);
    }
}

fn last_ident(path: &Path) -> Option<String> {
    path.segments.last().map(|s| s.ident.to_string())
}

fn first_type_ident(ty: &Type) -> Option<String> {
    match ty {
        Type::Path(tp) => last_ident(&tp.path),
        _ => None,
    }
}

/// The heap-string equivalence class: every member is a per-string heap
/// allocation behind a pointer, differing only in refcount vs exclusive
/// ownership. They all share rule id `PERF001` so intra-class swaps
/// (`Rc<str>` -> `Box<str>` etc.) cannot reduce violation counts.
fn heap_string_class(ty: &Type) -> Option<(String, String)> {
    let Type::Path(tp) = ty else {
        return None;
    };
    let seg = tp.path.segments.last()?;
    let outer = seg.ident.to_string();
    if !matches!(outer.as_str(), "Rc" | "Arc" | "Box") {
        return None;
    }
    let PathArguments::AngleBracketed(args) = &seg.arguments else {
        return None;
    };
    let inner = args.args.iter().find_map(|a| match a {
        GenericArgument::Type(t) => Some(t),
        _ => None,
    })?;
    let inner_name = first_type_ident(inner)?;
    if matches!(inner_name.as_str(), "str" | "String") {
        Some((outer, inner_name))
    } else {
        None
    }
}

/// Pre-pass collecting file-local, non-generic `type X = ...` aliases and
/// import renames of the pointer/container types the rules classify
/// (e.g. `use std::rc::Rc as Shared`). Aliasing is the cheapest way to hide a
/// banned type from a name-based AST matcher, so the visitor expands both
/// back to their canonical form at every use site (`PERF019` additionally
/// flags the alias definition itself).
fn collect_aliases(file: &syn::File) -> (BTreeMap<String, Type>, BTreeMap<String, String>) {
    let mut type_aliases = BTreeMap::new();
    let mut import_renames = BTreeMap::new();
    walk_alias_items(&file.items, &mut type_aliases, &mut import_renames);
    (type_aliases, import_renames)
}

fn walk_alias_items(
    items: &[syn::Item],
    type_aliases: &mut BTreeMap<String, Type>,
    import_renames: &mut BTreeMap<String, String>,
) {
    for item in items {
        match item {
            syn::Item::Type(it) => {
                // Generic aliases would need parameter substitution; concrete
                // aliases are the realistic evasion shape.
                if it.generics.params.is_empty() {
                    type_aliases.insert(it.ident.to_string(), *it.ty.clone());
                }
            }
            syn::Item::Use(u) => {
                let mut prefix = Vec::new();
                collect_use_renames(&u.tree, &mut prefix, import_renames);
            }
            syn::Item::Mod(m) => {
                if let Some((_, content)) = &m.content {
                    // Descend into every inline module, including
                    // `#[cfg(test)]` ones: an alias hidden there must not
                    // become a blind spot.
                    walk_alias_items(content, type_aliases, import_renames);
                }
            }
            _ => {}
        }
    }
}

fn collect_use_renames(
    tree: &UseTree,
    prefix: &mut Vec<String>,
    import_renames: &mut BTreeMap<String, String>,
) {
    match tree {
        UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            collect_use_renames(&p.tree, prefix, import_renames);
        }
        UseTree::Name(n) => {
            // Plain binding `use std::rc::Rc;` — bound name == original name.
            let _ = prefix;
            record_import_rename(&n.ident.to_string(), &n.ident.to_string(), import_renames);
        }
        UseTree::Rename(r) => {
            // `use std::rc::Rc as Shared` — original in `ident`, bound name in
            // `rename`. Renaming must not launder the classified type name.
            let _ = prefix;
            record_import_rename(&r.ident.to_string(), &r.rename.to_string(), import_renames);
        }
        UseTree::Group(g) => {
            for item in &g.items {
                let mut sub = prefix.clone();
                collect_use_renames(item, &mut sub, import_renames);
            }
        }
        UseTree::Glob(_) => {}
    }
}

fn record_import_rename(
    original_name: &str,
    bound_name: &str,
    import_renames: &mut BTreeMap<String, String>,
) {
    if matches!(
        original_name,
        "Rc" | "Arc" | "Box" | "Vec" | "HashMap" | "HashSet" | "BTreeMap" | "BTreeSet" | "LinkedList"
    ) {
        import_renames.insert(bound_name.to_string(), original_name.to_string());
    }
}

fn is_std_collections_path(path: &Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    segs.len() >= 3 && segs[segs.len() - 3] == "std" && segs[segs.len() - 2] == "collections"
}

fn is_random_state_type(ty: &Type) -> bool {
    let Type::Path(tp) = ty else {
        return false;
    };
    tp.path
        .segments
        .last()
        .is_some_and(|s| s.ident == "RandomState")
}

fn is_dyn_trait_wrapper(ty: &Type) -> bool {
    let Type::Path(tp) = ty else {
        return false;
    };
    let Some(seg) = tp.path.segments.last() else {
        return false;
    };
    let PathArguments::AngleBracketed(args) = &seg.arguments else {
        return false;
    };
    args.args.iter().any(|arg| {
        matches!(
            arg,
            GenericArgument::Type(Type::TraitObject(_))
        )
    })
}

fn is_small_stack_type(ty: &Type, extra: &[String]) -> bool {
    match ty {
        Type::Path(tp) => {
            let Some(seg) = tp.path.segments.last() else {
                return false;
            };
            let name = seg.ident.to_string();
            if SMALL_SCALAR_TYPES.contains(&name.as_str()) || extra.iter().any(|e| e == &name) {
                return true;
            }
            if name == "Option" {
                if let PathArguments::AngleBracketed(args) = &seg.arguments {
                    if let Some(GenericArgument::Type(inner)) = args.args.first() {
                        return is_small_stack_type(inner, extra);
                    }
                }
            }
            false
        }
        Type::Tuple(TypeTuple { elems, .. }) => {
            elems.len() <= 4 && elems.iter().all(|e| is_small_stack_type(e, extra))
        }
        _ => false,
    }
}

fn is_cfg_test(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        match &attr.meta {
            Meta::List(list) => list.tokens.to_string().trim() == "test",
            _ => false,
        }
    })
}

fn is_test_fn(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "test")
    })
}

fn is_cold_attr(attrs: &[Attribute]) -> bool {
    attrs.iter().any(|attr| attr.path().is_ident("cold"))
}

fn unwrap_ref_and_paren(mut expr: &Expr) -> &Expr {
    loop {
        match expr {
            Expr::Reference(r) => expr = &r.expr,
            Expr::Paren(p) => expr = &p.expr,
            Expr::Group(g) => expr = &g.expr,
            _ => return expr,
        }
    }
}

fn is_throwaway_string_alloc(arg: &Expr) -> bool {
    match unwrap_ref_and_paren(arg) {
        Expr::MethodCall(mc) => {
            let m = mc.method.to_string();
            matches!(m.as_str(), "to_string" | "to_owned") && mc.args.is_empty()
        }
        Expr::Macro(m) => last_ident(&m.mac.path).is_some_and(|n| n == "format"),
        Expr::Call(call) => {
            if let Expr::Path(ExprPath { path, .. }) = call.func.as_ref() {
                let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
                segs.len() >= 2
                    && segs[segs.len() - 2] == "String"
                    && segs[segs.len() - 1] == "from"
            } else {
                false
            }
        }
        _ => false,
    }
}

fn is_bare_zero_lit(arg: &Expr) -> bool {
    matches!(
        arg,
        Expr::Lit(ExprLit {
            lit: Lit::Int(i),
            ..
        }) if i.base10_digits() == "0"
    )
}

fn closure_allocates_key(closure: &ExprClosure) -> bool {
    struct KeyAllocFinder {
        found: bool,
    }
    impl<'ast> Visit<'ast> for KeyAllocFinder {
        fn visit_expr_method_call(&mut self, node: &'ast syn::ExprMethodCall) {
            if matches!(
                node.method.to_string().as_str(),
                "to_string" | "to_owned" | "clone"
            ) {
                self.found = true;
                return;
            }
            visit::visit_expr_method_call(self, node);
        }
        fn visit_expr_macro(&mut self, node: &'ast ExprMacro) {
            if last_ident(&node.mac.path).is_some_and(|n| n == "format") {
                self.found = true;
                return;
            }
            visit::visit_expr_macro(self, node);
        }
    }
    let mut finder = KeyAllocFinder { found: false };
    finder.visit_expr(&closure.body);
    finder.found
}

fn is_chars_call(expr: &Expr) -> bool {
    matches!(
        expr,
        Expr::MethodCall(mc) if mc.method == "chars" && mc.args.is_empty()
    )
}

fn turbofish_is_vec_char(mc: &syn::ExprMethodCall) -> bool {
    let Some(tf) = &mc.turbofish else {
        return false;
    };
    tf.args.iter().any(|arg| {
        if let GenericArgument::Type(Type::Path(tp)) = arg {
            let Some(seg) = tp.path.segments.last() else {
                return false;
            };
            if seg.ident != "Vec" {
                return false;
            }
            if let PathArguments::AngleBracketed(inner) = &seg.arguments {
                return inner.args.iter().any(|ia| {
                    matches!(
                        ia,
                        GenericArgument::Type(t)
                            if first_type_ident(t).is_some_and(|n| n == "char")
                    )
                });
            }
        }
        false
    })
}

/// A bare `f32` / `f64` type path (PERF020).
fn is_float_type(ty: &Type) -> bool {
    matches!(first_type_ident(ty).as_deref(), Some("f32" | "f64"))
}

/// PERF020 turbofish form: `sum::<f32|f64>()` pins `Iterator::sum`'s output
/// type `S`, and `S: Sum<Item>` then forces the items to be floats too — so
/// the empty-iterator `-0.0` trap applies without needing type inference.
fn turbofish_float_type(mc: &syn::ExprMethodCall) -> Option<String> {
    let tf = mc.turbofish.as_ref()?;
    tf.args.iter().find_map(|arg| match arg {
        GenericArgument::Type(t) if is_float_type(t) => first_type_ident(t),
        _ => None,
    })
}

fn case_alloc_method(expr: &Expr) -> Option<&'static str> {
    let Expr::MethodCall(mc) = unwrap_ref_and_paren(expr) else {
        return None;
    };
    if !mc.args.is_empty() {
        return None;
    }
    match mc.method.to_string().as_str() {
        "to_lowercase" => Some("to_lowercase"),
        "to_ascii_lowercase" => Some("to_ascii_lowercase"),
        "to_uppercase" => Some("to_uppercase"),
        "to_ascii_uppercase" => Some("to_ascii_uppercase"),
        _ => None,
    }
}
