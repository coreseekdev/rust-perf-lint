use perf_lint::{
    is_monotone_decrease, lint_paths, lint_source, lint_source_with_rules, parse_workspace_members,
    policy_counts_json, scope_check, Baseline, ProjectConfig, RulesConfig, SuppressionIndex, Tier,
};
use std::path::{Path, PathBuf};

fn rules_of(src: &str, tier: Tier) -> Vec<String> {
    lint_source("fixture.rs", src, tier, false)
        .expect("fixture should parse")
        .into_iter()
        .map(|d| d.rule)
        .collect()
}

#[test]
fn catches_perf001_rc_str_and_arc_string() {
    let src = r#"
        struct Bad {
            a: Rc<str>,
            b: Arc<str>,
            c: Rc<String>,
            d: Arc<String>,
            e: Box<str>,
        }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("fixture should parse");
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF001").count(), 5);
    assert!(
        diags
            .iter()
            .filter(|d| d.rule == "PERF001")
            .all(|d| d.help.contains("perf_guard::StringArena")),
        "PERF001 help must explicitly recommend perf_guard::StringArena"
    );
}

#[test]
fn catches_perf002_double_indirection() {
    let src = r#"
        struct Bad {
            a: Rc<Vec<u32>>,
            b: Box<Vec<u32>>,
            d: Arc<Box<u32>>,
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF002").count(), 3);
}

#[test]
fn heap_string_swap_invariance_same_rule_for_whole_class() {
    // Swapping inside the heap-string class must keep the SAME rule id so
    // type-swap "fixes" (e.g. Rc<str> -> Box<str>, which only removes the
    // refcount, not the per-string heap allocation) cannot reduce counts.
    let src = r#"
        struct S {
            a: Rc<str>,
            b: Arc<str>,
            c: Rc<String>,
            d: Arc<String>,
            e: Box<str>,
            f: Box<String>,
        }
    "#;
    // The class rule is tier-independent: the relaxed tier cannot become a
    // dumping ground for Box<str> while Rc<str> stays banned.
    assert_eq!(rules_of(src, Tier::Strict).iter().filter(|r| r.as_str() == "PERF001").count(), 6);
    assert_eq!(rules_of(src, Tier::Relaxed).iter().filter(|r| r.as_str() == "PERF001").count(), 6);
}

#[test]
fn type_alias_evading_perf001_is_flagged_at_def_and_use() {
    let src = r#"
        type NameStr = Box<str>;
        struct S { name: NameStr }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("fixture should parse");
    assert_eq!(
        diags.iter().filter(|d| d.rule == "PERF019").count(),
        1,
        "alias definition must be flagged PERF019, got {diags:?}"
    );
    assert_eq!(
        diags.iter().filter(|d| d.rule == "PERF001").count(),
        2,
        "alias use site expands to PERF001 and the alias body Box<str> is flagged directly, got {diags:?}"
    );
}

#[test]
fn alias_chain_resolution_flags_every_link() {
    let src = r#"
        type A = B;
        type B = Rc<str>;
        struct S { x: A }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("fixture should parse");
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF019").count(), 2, "{diags:?}");
    // PERF001 fires at every link: the `type B = Rc<str>` body, the `type A = B`
    // body (expanded through the chain), and the use site of `A` — depth of
    // flagging matches the depth of the indirection.
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF001").count(), 3, "{diags:?}");
}

#[test]
fn import_rename_of_rc_cannot_hide_perf001() {
    let src = r#"
        use std::rc::Rc as Shared;
        struct S { x: Shared<str> }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert!(
        rules.contains(&"PERF001".to_string()),
        "renamed import must not hide `Rc<str>`, got {rules:?}"
    );
}

#[test]
fn nested_and_newtype_wrapped_heap_strings_still_flagged() {
    // Newtype wrappers and nested generics do not launder the inner type:
    // the AST visit descends through struct fields and generic arguments.
    let src = r#"
        struct W(Rc<str>);
        struct S {
            a: Option<Rc<str>>,
            b: Vec<Box<String>>,
        }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("fixture should parse");
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF001").count(), 3, "{diags:?}");
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF004").count(), 1, "{diags:?}");
}

#[test]
fn catches_perf003_rc_refcell_and_arc_mutex() {
    let src = r#"
        struct Bad {
            a: Rc<RefCell<u32>>,
            b: Arc<Mutex<u32>>,
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF003").count(), 2);
}

#[test]
fn catches_perf004_scattered_bulk_heap_objects() {
    let src = r#"
        struct Bad {
            nodes: Vec<Box<Node>>,
            shared: Vec<Rc<Node>>,
            table: FxHashMap<u32, Box<Node>>,
            table2: FxMap<u32, Rc<Node>>,
            small: SmallVec<[Box<Node>; 4]>,
            hooks: Vec<Box<dyn Fn()>>,
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF004").count(), 5);
}

#[test]
fn catches_perf005_small_stack_object_boxing_and_custom_extra_types() {
    let src = r#"
        struct Bad {
            a: Box<u64>,
            b: Box<Option<SymId>>,
            c: Box<(u32, u32)>,
            d: Box<CustomToken>,
        }
        fn f() -> Box<i32> {
            Box::new(42)
        }
    "#;
    let cfg = RulesConfig {
        extra_small_types: vec!["CustomToken".to_string()],
        ..RulesConfig::default()
    };
    let diags = lint_source_with_rules("fixture.rs", src, Tier::Strict, false, &cfg).unwrap();
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF005").count(), 6);
}

#[test]
fn catches_perf006_string_keyed_maps_and_sets() {
    let src = r#"
        struct Bad {
            a: FxHashMap<String, u32>,
            b: BTreeMap<String, u32>,
            c: FxHashSet<String>,
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF006").count(), 3);
}

#[test]
fn catches_perf007_siphash_and_linked_list() {
    let src = r#"
        use std::collections::{HashMap, HashSet, LinkedList};
        fn f(x: std::collections::HashMap<u32, u32>) {
            let _ = x;
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF007").count(), 4);
}

#[test]
fn perf007_allows_custom_non_random_state_hasher() {
    let src = r#"
        use core::hash::BuildHasherDefault;
        struct FxHasher;
        pub type FxMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<FxHasher>>;
        pub type FxSet<K> = std::collections::HashSet<K, BuildHasherDefault<FxHasher>>;
        pub type BadMap<K, V> = std::collections::HashMap<K, V, std::collections::hash_map::RandomState>;
        pub type BadSet<K> = std::collections::HashSet<K, std::hash::RandomState>;
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(
        rules.iter().filter(|r| r.as_str() == "PERF007").count(),
        2,
        "custom FxHasher aliases must pass; explicit RandomState must still fail: {rules:?}"
    );
}

#[test]
fn catches_perf008_leaks_and_forget() {
    let src = r#"
        fn bad(s: String, v: Vec<u8>) {
            let _ = Box::leak(Box::new(v));
            let _ = s.leak();
            std::mem::forget(123u32);
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF008").count(), 3);
}

#[test]
fn catches_perf009_ref_to_smart_pointer_in_sig() {
    let src = r#"
        fn bad(a: &Rc<u32>, b: &String, c: &Vec<u8>) -> &Box<u32> {
            todo!()
        }
        // Reusable mutable output buffers `&mut Vec<T>` / `&mut String` are good practice.
        fn ok_out_bufs(out: &mut Vec<u8>, buf: &mut String) {
            let _ = (out, buf);
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF009").count(), 4);
}

#[test]
fn catches_perf010_cache_line_alignment() {
    let bad_src = r#"
        /// @hot-layout
        struct MissingAlign {
            pc: u32,
            sp: u32,
        }

        /// @cache-line
        #[repr(C, align(16))]
        struct SubAlignedWithoutAssert {
            a: u64,
            b: u64,
        }
    "#;
    let bad_rules = rules_of(bad_src, Tier::Strict);
    assert_eq!(bad_rules.iter().filter(|r| r.as_str() == "PERF010").count(), 2);

    let good_src = r#"
        /// @hot-layout
        #[repr(C, align(64))]
        struct AlignedVmState {
            pc: u32,
            sp: u32,
        }

        /// @hot-layout
        /// @cache-line-exempt(8B tagged register handle, 8 per 64B line)
        #[repr(transparent)]
        struct Value(u64);

        /// @cache-line
        #[repr(C, align(32))]
        struct HalfLineBox([u64; 4]);
        assert_cache_line_packed!(HalfLineBox, exact_size = 32);
    "#;
    let good_rules = rules_of(good_src, Tier::Strict);
    assert!(good_rules.is_empty(), "expected 0 violations, got {good_rules:?}");
}

#[test]
fn catches_perf011_bare_allow_bypass() {
    let src = r#"
        #[allow(clippy::disallowed_types)]
        fn bypass() {}

        #[expect(clippy::disallowed_types, reason = "read-only shared bytecode")]
        fn audited() {}
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules, vec!["PERF011"]);
}

#[test]
fn catches_perf012_loop_traps_and_allows_cold_err() {
    let src = r#"
        fn bad(items: &[&str]) -> Result<(), String> {
            for s in items {
                let _re = Regex::new(r"^\d+$").unwrap();
                println!("{s}");
                let _tmp = format!("k:{s}");
                if s.is_empty() {
                    return Err(format!("cold err: {s}"));
                }
            }
            Ok(())
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF012").count(), 3);
}

#[test]
fn catches_perf013_throwaway_lookup_alloc() {
    let src = r#"
        fn bad(m: &FxHashMap<String, u32>, k: &str) {
            let _ = m.get(&k.to_string());
            let _ = m.contains_key(&k.to_owned());
            let _ = m.remove(&format!("::{k}"));
            let _ = m.get(k);
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF013").count(), 3);
}

#[test]
fn catches_perf014_vec_remove_zero_not_map_remove_ref_zero() {
    let src = r#"
        fn bad(v: &mut Vec<u32>, m: &mut FxHashMap<u32, u32>) {
            let _ = v.remove(0);
            let _ = m.remove(&0);
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF014").count(), 1);
}

#[test]
fn catches_perf015_allocating_sort_by_key() {
    let src = r#"
        fn bad(v: &mut [u32]) {
            v.sort_by_key(|x| x.to_string());
            v.sort_unstable_by_key(|x| format!("{x}"));
            v.sort_unstable_by_key(|&x| x);
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF015").count(), 2);
}

#[test]
fn catches_perf016_utf8_char_traps() {
    let src = r#"
        fn bad(s: &str) {
            let _v = s.chars().collect::<Vec<char>>();
            for i in 0..10 {
                let _c = s.chars().nth(i);
            }
            let _ok = s.chars().nth(0);
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF016").count(), 2);
}

#[test]
fn catches_perf017_allocating_case_comparison() {
    let src = r#"
        fn bad(a: &str, b: &str) -> bool {
            let c1 = a.to_lowercase() == "hello";
            let c2 = "WORLD" != b.to_ascii_uppercase();
            let c3 = a.eq_ignore_ascii_case(b);
            c1 && c2 && c3
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF017").count(), 2);
}

#[test]
fn catches_perf020_float_sum_empty_iterator_trap() {
    // std's float `Sum` uses -0.0 as the identity, so an empty iterator sums
    // to -0.0 — a port-fidelity trap (docs/PORTING-TO-RUST.md §2.3). Two
    // syntactically grounded forms are covered without type inference.
    let src = r#"
        fn turbofish(xs: &[f64], ys: &[f32]) -> f64 {
            let a = xs.iter().sum::<f64>();
            let b = ys.iter().sum::<f32>();
            a + b as f64
        }
        fn ascribed(xs: &[f64], ys: &[f32]) -> f64 {
            let a: f64 = xs.iter().sum();
            let b: f32 = (ys.iter().sum());
            a + b as f64
        }
        fn ok_untyped(xs: &[f64]) -> f64 {
            let a = xs.iter().sum(); // no ascription, no turbofish: not decidable from syntax
            a
        }
        fn ok_ints(xs: &[i64]) -> i64 {
            let a = xs.iter().sum::<i64>();
            let b: i64 = xs.iter().sum();
            a + b
        }
        struct Wrap(Vec<f64>);
        impl Wrap {
            fn sum(&self, _scale: f64) -> f64 { 0.0 }
        }
        fn ok_custom(w: &Wrap) -> f64 {
            w.sum(2.0) // inherent method with args: not Iterator::sum
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(
        rules.iter().filter(|r| r.as_str() == "PERF020").count(),
        4,
        "two turbofish + two ascribed forms, nothing else: {rules:?}"
    );
}

#[test]
fn perf020_turbofish_and_ascription_do_not_double_report() {
    let src = r#"
        fn both(xs: &[f64]) -> f64 {
            let a: f64 = xs.iter().sum::<f64>();
            a
        }
    "#;
    let rules = rules_of(src, Tier::Relaxed);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF020").count(), 1);
}

#[test]
fn catches_perf018_large_inline_always_allows_small() {
    let src = r#"
        #[inline(always)]
        fn small_ok(x: u32) -> u32 {
            x.wrapping_add(1)
        }

        #[inline(always)]
        fn too_big(mut x: u32) -> u32 {
            x += 1; x += 2; x += 3; x += 4; x += 5;
            x += 6;
            x += 7;
            x += 8;
            x += 9;
            x += 10;
            x += 11;
            x += 12;
            x += 13;
            x += 14;
            x += 15;
            x += 16;
            x += 17;
            x += 18;
            x += 19;
            x += 20;
            x += 21;
            x += 22;
            x += 23;
            x += 24;
            x += 25;
            x += 26;
            x += 27;
            x += 28;
            x += 29;
            x += 30;
            x
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules, vec!["PERF018"]);
}

#[test]
fn structured_expect_comment_suppresses_only_when_reason_present() {
    let src = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "temporary bridge during migration")
            ok: Rc<str>,
            // perf-lint:expect(PERF001, reason = "")
            empty_reason: Rc<str>,
            // perf-lint:expect(PERF001)
            no_reason: Rc<str>,
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF001").count(), 2);
    // Suppressions are accounted, not hidden: they surface as a pseudo-finding.
    assert_eq!(rules.iter().filter(|r| r.as_str() == "PERF001-SUPPRESSED").count(), 1);
}

#[test]
fn suppression_ratchet_flags_new_suppressions_via_baseline() {
    let before = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "migration bridge")
            a: Rc<str>,
            b: Rc<str>,
        }
    "#;
    let diags = lint_source("fixture.rs", before, Tier::Strict, false).expect("fixture should parse");
    let baseline = Baseline::from_diagnostics(&diags);

    // Later: the real violation was "fixed" by adding a second suppression
    // instead of interning — the ratchet must reject the new suppression even
    // though real violation counts did not grow.
    let after = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "migration bridge")
            a: Rc<str>,
            // perf-lint:expect(PERF001, reason = "second bridge")
            b: Rc<str>,
            // perf-lint:expect(PERF001, reason = "third bridge")
            c: Rc<str>,
        }
    "#;
    let later = lint_source("fixture.rs", after, Tier::Strict, false).expect("fixture should parse");
    let regressions = baseline.filter_regressions(&later);
    assert_eq!(regressions.iter().filter(|d| d.rule == "PERF001").count(), 0);
    assert_eq!(
        regressions.iter().filter(|d| d.rule == "PERF001-SUPPRESSED").count(),
        2,
        "newly added suppressions beyond baseline must be regressions, got {regressions:?}"
    );
}

#[test]
fn suppressed_pseudo_finding_carries_documented_reason() {
    let src = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "identity-keyed memo by Rc::ptr_eq")
            a: Rc<str>,
        }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("fixture should parse");
    let supp: Vec<_> = diags.iter().filter(|d| d.rule == "PERF001-SUPPRESSED").collect();
    assert_eq!(supp.len(), 1);
    assert_eq!(supp[0].help, "identity-keyed memo by Rc::ptr_eq");
}

#[test]
fn suppression_index_detects_stale_and_unindexed_entries() {
    let src = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "documented bridge")
            a: Rc<str>,
            // perf-lint:expect(PERF001, reason = "documented bridge two")
            b: Rc<str>,
        }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("fixture should parse");
    let index = SuppressionIndex::from_diagnostics(&diags);
    assert_eq!(index.suppressions.len(), 2);

    // Current state matches the index: clean audit.
    let (stale, unindexed) = index.verify(&diags);
    assert!(stale.is_empty() && unindexed.is_empty());

    // A site loses its underlying violation (comment lingers) → STALE.
    let mut still_has_comment = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "documented bridge")
            a: String,
            // perf-lint:expect(PERF001, reason = "documented bridge two")
            b: Rc<str>,
        }
    "#;
    let now = lint_source("fixture.rs", still_has_comment, Tier::Strict, false).expect("parse");
    let (stale, unindexed) = index.verify(&now);
    assert_eq!(stale.len(), 1, "{stale:?}");
    assert!(unindexed.is_empty());

    // A new suppression appears without an index entry → UNINDEXED.
    still_has_comment = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "documented bridge")
            a: Rc<str>,
            // perf-lint:expect(PERF001, reason = "documented bridge two")
            b: Rc<str>,
            // perf-lint:expect(PERF001, reason = "sneaky third")
            c: Rc<str>,
        }
    "#;
    let now = lint_source("fixture.rs", still_has_comment, Tier::Strict, false).expect("parse");
    let (stale, unindexed) = index.verify(&now);
    assert!(stale.is_empty());
    assert_eq!(unindexed.len(), 1, "{unindexed:?}");
    assert_eq!(unindexed[0].reason, "sneaky third");
}

#[test]
fn monotone_decrease_predicate_and_policy_counts() {
    // Baseline shape.
    let old_base = policy_counts_json(r#"{"counts": {"a.rs": {"PERF001": 5, "PERF006": 2}}}"#).unwrap();
    let ok_new = policy_counts_json(r#"{"counts": {"a.rs": {"PERF001": 3, "PERF006": 2}}}"#).unwrap();
    let bad_new = policy_counts_json(r#"{"counts": {"a.rs": {"PERF001": 5, "PERF006": 3}}}"#).unwrap();
    let new_file = policy_counts_json(
        r#"{"counts": {"a.rs": {"PERF001": 3}, "b.rs": {"PERF002": 1}}}"#,
    )
    .unwrap();
    assert!(is_monotone_decrease(&old_base, &ok_new));
    assert!(!is_monotone_decrease(&old_base, &bad_new));
    assert!(!is_monotone_decrease(&old_base, &new_file), "new debt under a new key is not a decrease");

    // Suppression-index shape tallies into the same comparator.
    let old_idx = policy_counts_json(
        r#"{"suppressions": [
            {"file": "a.rs", "rule": "PERF001", "message": "m1", "reason": "r1", "line": 1},
            {"file": "a.rs", "rule": "PERF001", "message": "m2", "reason": "r2", "line": 2}
        ]}"#,
    )
    .unwrap();
    let new_idx = policy_counts_json(
        r#"{"suppressions": [
            {"file": "a.rs", "rule": "PERF001", "message": "m1", "reason": "r1", "line": 7}
        ]}"#,
    )
    .unwrap();
    assert!(is_monotone_decrease(&old_idx, &new_idx), "one suppression removed = decrease");
    let grown_idx = policy_counts_json(
        r#"{"suppressions": [
            {"file": "a.rs", "rule": "PERF001", "message": "m1", "reason": "r1", "line": 7},
            {"file": "a.rs", "rule": "PERF001", "message": "m2", "reason": "r2", "line": 8},
            {"file": "a.rs", "rule": "PERF001", "message": "m3", "reason": "r3", "line": 9}
        ]}"#,
    )
    .unwrap();
    assert!(!is_monotone_decrease(&old_idx, &grown_idx));
}

#[test]
fn clean_arena_and_stack_code_has_zero_violations() {
    let src = r#"
        /// @hot-layout
        #[repr(C, align(64))]
        pub struct EngineHot {
            names: StringArena,
            nodes: PoolArena<Node>,
            by_name: FxHashMap<SymId, Handle<Node>>,
        }

        #[repr(C)]
        pub struct Node {
            id: SymId,
            parent: Option<Handle<Node>>,
            flags: u32,
        }

        pub fn lookup<'a>(hot: &'a EngineHot, name: &str) -> Option<&'a Node> {
            let sym = hot.names.lookup(name)?;
            let h = *hot.by_name.get(&sym)?;
            hot.nodes.get(h)
        }
    "#;
    let rules = rules_of(src, Tier::Strict);
    assert!(rules.is_empty(), "expected clean code to pass, got {rules:?}");
}

#[test]
fn baseline_ratchet_allows_existing_and_flags_regressions() {
    let initial = lint_source("a.rs", "struct A { x: Rc<str> }", Tier::Strict, false).unwrap();
    let baseline = Baseline::from_diagnostics(&initial);
    assert!(baseline.filter_regressions(&initial).is_empty());

    let regressed = lint_source(
        "a.rs",
        "struct A { x: Rc<str>, y: Rc<str> }",
        Tier::Strict,
        false,
    )
    .unwrap();
    let new_issues = baseline.filter_regressions(&regressed);
    assert_eq!(new_issues.len(), 1);
    assert_eq!(new_issues[0].rule, "PERF001");
}

#[test]
fn parses_project_config_toml() {
    let cfg: ProjectConfig = toml::from_str(
        r#"
        [tiers]
        strict = ["crates/vm", "crates/ir"]
        relaxed = ["crates/cli"]

        [clippy]
        strict_packages = ["vm", "ir"]
        relaxed_packages = ["cli"]
        strict_excluded_lints = ["clippy::suboptimal_flops"]

        [rules]
        extra_small_types = ["Value", "NodeId"]
        inline_always_max_lines = 20
        "#,
    )
    .expect("valid perf-lint.toml");
    assert_eq!(cfg.tiers.strict, vec!["crates/vm", "crates/ir"]);
    assert_eq!(cfg.clippy.relaxed_packages, vec!["cli"]);
    assert_eq!(cfg.clippy.strict_excluded_lints, vec!["clippy::suboptimal_flops"]);
    // The exclusion lists are optional: a config without them defaults to
    // empty (no exclusions = the full strict flag list).
    let minimal: ProjectConfig = toml::from_str(
        r#"
        [clippy]
        strict_packages = ["vm"]
        "#,
    )
    .expect("minimal perf-lint.toml");
    assert!(minimal.clippy.strict_excluded_lints.is_empty());
    assert!(minimal.clippy.relaxed_excluded_lints.is_empty());
    assert_eq!(cfg.rules.inline_always_max_lines, 20);
}

#[test]
fn perf_guard_crate_itself_is_completely_clean() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root = manifest_dir
        .parent()
        .and_then(Path::parent)
        .expect("repo root");
    let target = PathBuf::from(repo_root).join("crates/perf-guard/src");
    let diags = lint_paths(repo_root, &[target], Tier::Strict, false, &RulesConfig::default()).unwrap();
    assert!(
        diags.is_empty(),
        "perf-guard must satisfy all strict lints with 0 violations, got: {diags:#?}"
    );
}

#[test]
fn parses_workspace_members_inline_and_multiline_with_inline_table() {
    let manifest = r#"
[package]
name = "host"

[workspace]
resolver = "2"
members = [
    "crates/a",
    "crates/b", "crates/c",
    { path = "apps/demo" },
]

[workspace.package]
version = "0.1.0"
"#;
    let members = parse_workspace_members(manifest);
    assert_eq!(
        members,
        vec!["crates/a", "crates/b", "crates/c", "apps/demo"]
    );
}

#[test]
fn scope_check_requires_every_member_classified() {
    let dir = std::env::temp_dir().join(format!("perf-lint-scope-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("crates/alpha/src")).unwrap();
    std::fs::create_dir_all(dir.join("crates/beta/src")).unwrap();
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = [\"crates/*\"]\n").unwrap();
    // Glob members only count as crates when they carry a manifest, like cargo.
    std::fs::write(dir.join("crates/alpha/Cargo.toml"), "[package]\nname = \"alpha\"\n").unwrap();
    std::fs::write(dir.join("crates/beta/Cargo.toml"), "[package]\nname = \"beta\"\n").unwrap();

    // Everything classified (excluded counts as classified).
    let cfg_ok: ProjectConfig = toml::from_str(
        r#"
        [tiers]
        strict = ["crates/alpha"]
        relaxed = []
        excluded = ["crates/beta"]
        "#,
    )
    .unwrap();
    assert!(scope_check(&dir, &cfg_ok).is_ok());

    // `crates/beta` left unclassified — the escape hatch must be rejected.
    let cfg_bad: ProjectConfig = toml::from_str(
        r#"
        [tiers]
        strict = ["crates/alpha"]
        relaxed = []
        "#,
    )
    .unwrap();
    let errs = scope_check(&dir, &cfg_bad).unwrap_err();
    assert!(
        errs.iter().any(|e| e.contains("crates/beta")),
        "unclassified member must be reported, got {errs:?}"
    );

    // Re-pointing a tier at a dead path must fail.
    let cfg_dead: ProjectConfig = toml::from_str(
        r#"
        [tiers]
        strict = ["crates/alpha", "crates/ghost"]
        relaxed = []
        excluded = ["crates/beta"]
        "#,
    )
    .unwrap();
    let errs = scope_check(&dir, &cfg_dead).unwrap_err();
    assert!(errs.iter().any(|e| e.contains("crates/ghost")), "{errs:?}");

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn perf012_extra_cold_callees_exempt_sink_arguments() {
    let src = r#"
        struct Diag;
        impl Diag {
            fn record(&self, _: &str) {}
        }
        fn bad(m: &FxHashMap<String, u32>, d: &Diag) {
            for i in 0..3 {
                let _ = format!("hot {}", i);
                report_sink(m, &format!("sink {}", i));
                d.record(&format!("method sink {}", i));
            }
        }
        fn report_sink(_: &FxHashMap<String, u32>, _: &str) {}
    "#;
    let no_cfg = lint_source("fixture.rs", src, Tier::Strict, false).unwrap();
    assert_eq!(no_cfg.iter().filter(|d| d.rule == "PERF012").count(), 3);

    let cfg = RulesConfig {
        extra_cold_callees: vec!["report_sink".to_string(), "record".to_string()],
        ..RulesConfig::default()
    };
    let with_cfg = lint_source_with_rules("fixture.rs", src, Tier::Strict, false, &cfg).unwrap();
    assert_eq!(
        with_cfg.iter().filter(|d| d.rule == "PERF012").count(),
        1,
        "only the non-sink format! remains, got {with_cfg:?}"
    );
}

#[test]
fn suppression_marker_covers_contiguous_comment_block_above() {
    // Markers apply to the contiguous comment block directly above the
    // flagged line: stacked markers of different rules each suppress their
    // own rule, a marker two lines up still applies when the intermediate
    // line is a comment — but a marker never reaches PAST a code line to
    // suppress the unmarked neighbour below it.
    let src = r#"
        struct S {
            a: Rc<str>,
            // perf-lint:expect(PERF001, reason = "stacked first")
            // perf-lint:expect(PERF002, reason = "stacked second")
            b: Rc<str>,
            // unrelated comment between marker and site
            // perf-lint:expect(PERF002, reason = "two lines of padding above")
            c: Rc<Vec<u32>>,
        }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("parse");
    // `a` has no marker in its comment block — a real finding, not suppressed.
    let real_perf001 = diags.iter().filter(|d| d.rule == "PERF001").count();
    assert_eq!(real_perf001, 1, "unmarked site must stay real, got {diags:?}");
    // `b`'s stacked block names PERF001 → suppressed under PERF001-SUPPRESSED.
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF001-SUPPRESSED").count(), 1);
    // `c`'s marker sits two lines above with only a comment in between.
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF002-SUPPRESSED").count(), 1);
}

#[test]
fn suppression_marker_does_not_bleed_past_code_line() {
    // The marker above `a` must NOT suppress `b`, which has no marker of its
    // own — a bare N-lines-above window bled here and silently deflated the
    // ratchet baseline (the 224fa5c regression this replaces).
    let src = r#"
        struct S {
            // perf-lint:expect(PERF001, reason = "only for a")
            a: Rc<str>,
            b: Rc<str>,
        }
    "#;
    let diags = lint_source("fixture.rs", src, Tier::Strict, false).expect("parse");
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF001-SUPPRESSED").count(), 1);
    assert_eq!(diags.iter().filter(|d| d.rule == "PERF001").count(), 1, "b has no marker — must stay real, got {diags:?}");
}
