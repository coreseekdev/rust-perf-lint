//! Tests of the architecture lints `ARCH001`..=`ARCH012`, each over an
//! in-memory crate: `(path, source)` pairs in cargo file conventions, the
//! same shape `arch::lint_paths` discovers from the filesystem.

use perf_lint::Diagnostic;
use perf_lint::arch::{ArchConfig, lint_sources};

fn lint(files: &[(&str, &str)]) -> Vec<Diagnostic> {
    lint_sources("p", files, &ArchConfig::default()).expect("lint sources")
}

fn only_rule<'a>(diagnostics: &'a [Diagnostic], rule: &str) -> Vec<&'a Diagnostic> {
    diagnostics
        .iter()
        .filter(|d| d.rule == rule)
        .collect()
}

// ------------------------------------------------------------ ARCH001 module-cycle

/// `socket` uses `kinds`, `kinds` uses `socket`: no order to read them in.
const CYCLE_SOCKET_KINDS: &[(&str, &str)] = &[
    ("src/lib.rs", ""),
    (
        "src/socket.rs",
        r#"use crate::kinds::Stream;

pub const LIMIT: usize = 4096;

pub fn connect(stream: Stream) -> usize {
    stream.max()
}
"#,
    ),
    (
        "src/kinds.rs",
        r#"use crate::socket::LIMIT;

pub struct Stream {
    max: usize,
}

impl Stream {
    pub fn max(&self) -> usize {
        LIMIT
    }
}
"#,
    ),
];

#[test]
fn arch001_sibling_modules_using_each_other_are_a_circle() {
    let diagnostics = lint(CYCLE_SOCKET_KINDS);
    let cycles = only_rule(&diagnostics, "ARCH001");
    assert_eq!(cycles.len(), 1, "expected one ARCH001: {diagnostics:?}");
    assert_eq!(
        cycles[0].message,
        "2 modules in `p` use each other in a circle"
    );
    assert!(cycles[0].help.contains("members: kinds, socket"));
    // No other architecture lint fires on this fixture.
    assert_eq!(diagnostics.len(), 1, "expected only ARCH001: {diagnostics:?}");
}

#[test]
fn arch001_one_way_use_is_not_a_circle() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/socket.rs",
            r#"use crate::kinds::Stream;

pub fn connect(stream: Stream) -> usize {
    stream.max()
}
"#,
        ),
        (
            "src/kinds.rs",
            r#"pub struct Stream;

impl Stream {
    pub fn max(&self) -> usize {
        0
    }
}
"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "one-way use must not report: {diagnostics:?}"
    );
}

#[test]
fn arch001_parent_and_child_modules_are_not_a_circle() {
    let diagnostics = lint(&[
        (
            "src/lib.rs",
            r#"pub struct Root;

pub fn root_fn(child: &child::Child) {}

mod child;
"#,
        ),
        (
            "src/child.rs",
            r#"pub struct Child;

pub fn child_fn(root: &crate::Root) {}
"#,
        ),
    ]);
    assert!(
        only_rule(&diagnostics, "ARCH001").is_empty(),
        "a module using its own parent is not a circle: {diagnostics:?}"
    );
}

#[test]
fn arch001_an_impl_written_in_another_module_counts_where_it_is_written() {
    // `impl A` is written in `b`; its references are `b`'s, not `a`'s.
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/a.rs",
            r#"use crate::b::B;

pub struct A;
pub const N: usize = 1;

pub fn make(b: &B) -> usize {
    b.id()
}
"#,
        ),
        (
            "src/b.rs",
            r#"use crate::a::N;

pub struct B;

impl crate::a::A {
    pub fn n(&self) -> usize {
        N
    }
}

impl B {
    pub fn id(&self) -> usize {
        0
    }
}
"#,
        ),
    ]);
    let cycles = only_rule(&diagnostics, "ARCH001");
    assert_eq!(cycles.len(), 1, "expected one ARCH001: {diagnostics:?}");
    assert_eq!(cycles[0].message, "2 modules in `p` use each other in a circle");
    assert!(cycles[0].help.contains("members: a, b"));
}

#[test]
fn arch001_test_code_does_not_count() {
    // The `kinds` -> `socket` direction exists only inside `#[cfg(test)]`.
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/socket.rs",
            r#"use crate::kinds::Stream;

pub const LIMIT: usize = 4096;

pub fn connect(stream: Stream) -> usize {
    stream.max()
}
"#,
        ),
        (
            "src/kinds.rs",
            r#"pub struct Stream;

impl Stream {
    pub fn max(&self) -> usize {
        0
    }
}

#[cfg(test)]
mod tests {
    use crate::socket::LIMIT;

    #[test]
    fn reads_limit() {
        let _ = LIMIT;
    }
}
"#,
        ),
    ]);
    assert!(
        only_rule(&diagnostics, "ARCH001").is_empty(),
        "test code must not tie modules: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH002 tangle

/// `Tasks` holds `Timers`, `Timers` works on `Tasks`, in two modules.
const TANGLE_KERNEL_TIMERS: &[(&str, &str)] = &[
    ("src/lib.rs", ""),
    (
        "src/kernel.rs",
        r#"use crate::timers::Timers;

pub struct Tasks {
    timers: Timers,
}

impl Tasks {
    pub fn tick(&self) -> &Timers {
        &self.timers
    }
}
"#,
    ),
    (
        "src/timers.rs",
        r#"use crate::kernel::Tasks;

pub struct Timers {
    pub interval: u32,
}

impl Timers {
    pub fn schedule(&self, tasks: &Tasks) -> u32 {
        let _ = tasks;
        self.interval
    }
}
"#,
    ),
];

#[test]
fn arch002_things_knowing_each_other_across_modules_are_a_tangle() {
    let diagnostics = lint(TANGLE_KERNEL_TIMERS);
    let tangles = only_rule(&diagnostics, "ARCH002");
    assert_eq!(tangles.len(), 1, "expected one ARCH002: {diagnostics:?}");
    assert_eq!(
        tangles[0].message,
        "2 things know each other in a circle, across 2 modules"
    );
    assert!(
        tangles[0]
            .help
            .contains("members: p::kernel::Tasks, p::timers::Timers")
    );
    assert!(tangles[0].help.contains("written in: p::kernel, p::timers"));
    // The same fixture is also a module circle.
    assert_eq!(only_rule(&diagnostics, "ARCH001").len(), 1);
}

#[test]
fn arch002_a_two_thing_circle_in_one_module_is_small_enough() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/kernel.rs",
            r#"pub struct Tasks {
    timers: Timers,
}

pub struct Timers {
    interval: u32,
}

impl Timers {
    pub fn schedule(&self, tasks: &Tasks) -> u32 {
        let _ = tasks;
        self.interval
    }
}

impl Tasks {
    pub fn tick(&self) -> u32 {
        0
    }
}
"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "a 2-thing circle in one module must not report: {diagnostics:?}"
    );
}

#[test]
fn arch002_more_than_seven_things_in_a_circle_is_too_much_anywhere() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/ring.rs",
            r#"pub struct A { b: B }
pub struct B { c: C }
pub struct C { d: D }
pub struct D { e: E }
pub struct E { f: F }
pub struct F { g: G }
pub struct G { h: H }
pub struct H { a: A }
"#,
        ),
    ]);
    let tangles = only_rule(&diagnostics, "ARCH002");
    assert_eq!(tangles.len(), 1, "expected one ARCH002: {diagnostics:?}");
    assert_eq!(
        tangles[0].message,
        "8 things know each other in a circle, all in `p::ring`"
    );
    assert_eq!(diagnostics.len(), 1, "expected only ARCH002: {diagnostics:?}");
}

#[test]
fn arch002_a_local_variable_shadows_module_items() {
    // `main` in `helper` is a local variable whose type is not a workspace
    // type; it must not resolve to the crate-root function `main`.
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/kinds.rs",
            r#"pub struct Stream;

impl Stream {
    pub fn max(&self) -> usize {
        0
    }
}
"#,
        ),
        (
            "src/helper.rs",
            r#"use crate::kinds::Stream;

pub fn main() {}

pub fn helper(entries: &mut Vec<String>) {
    let main = String::from("main.rs");
    entries.push(main);
    let stream = Stream;
    let _ = stream.max();
}
"#,
        ),
    ]);
    assert!(
        only_rule(&diagnostics, "ARCH002").is_empty(),
        "an untyped local must shadow module-scope items: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH003 field-leak

/// A queue that guards its fields, and a scheduler reaching into them.
const LEAK_QUEUE_SCHED: &[(&str, &str)] = &[
    ("src/lib.rs", ""),
    (
        "src/queue.rs",
        r#"pub struct RunQueue {
    items: Vec<u32>,
    head: usize,
    limit: usize,
}

impl RunQueue {
    pub fn full(&self) -> bool {
        self.head >= self.limit && !self.items.is_empty()
    }

    pub fn head(&self) -> usize {
        self.head
    }
}
"#,
    ),
    (
        "src/sched.rs",
        r#"use crate::queue::RunQueue;

pub fn rebalance(queue: &mut RunQueue) {
    queue.items.push(9);
    queue.head = 0;
}
"#,
    ),
];

#[test]
fn arch003_a_field_worked_on_outside_its_type_is_a_leak() {
    let diagnostics = lint(LEAK_QUEUE_SCHED);
    let leaks = only_rule(&diagnostics, "ARCH003");
    assert_eq!(leaks.len(), 2, "expected two ARCH003: {diagnostics:?}");
    assert_eq!(
        leaks[0].message,
        "`RunQueue::items` is known outside `RunQueue`: 1 place in 1 module (1x p::sched)"
    );
    assert_eq!(leaks[0].file, "src/sched.rs");
    // The report names the other known-outside fields and the kept ones.
    assert!(leaks[0].help.contains("also known outside: head"));
    assert!(leaks[0].help.contains("kept: limit"));
    assert_eq!(
        leaks[1].message,
        "`RunQueue::head` is known outside `RunQueue`: 1 place in 1 module (1x p::sched)"
    );
    assert_eq!(diagnostics.len(), 2, "expected only ARCH003: {diagnostics:?}");
}

#[test]
fn arch003_reading_a_copy_or_a_plain_getter_is_not_a_leak() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        ("src/queue.rs", LEAK_QUEUE_SCHED[1].1),
        (
            "src/sched.rs",
            r#"use crate::queue::RunQueue;

pub fn measure(queue: &RunQueue) -> usize {
    let n = queue.limit;
    let h = queue.head();
    n + h
}
"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "copies and a by-value getter must not leak: {diagnostics:?}"
    );
}

#[test]
fn arch003_a_leak_through_a_wrapper_names_the_wrapper() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/queue.rs",
            r#"pub struct RunQueue {
    items: Vec<u32>,
    head: usize,
    limit: usize,
}

impl RunQueue {
    pub fn full(&self) -> bool {
        self.head >= self.limit && !self.items.is_empty()
    }

    pub fn items_mut(&mut self) -> &mut Vec<u32> {
        &mut self.items
    }
}
"#,
        ),
        (
            "src/sched.rs",
            r#"use crate::queue::RunQueue;

pub fn extend(queue: &mut RunQueue) {
    queue.items_mut().push(9);
}
"#,
        ),
    ]);
    let leaks = only_rule(&diagnostics, "ARCH003");
    assert_eq!(leaks.len(), 1, "expected one ARCH003: {diagnostics:?}");
    assert_eq!(
        leaks[0].message,
        "`RunQueue::items` is known outside `RunQueue`: 1 place in 1 module (1x p::sched)"
    );
    assert!(leaks[0].help.contains("through `RunQueue::items_mut`"));
    assert!(leaks[0].help.contains("kept: head, limit"));
}

#[test]
fn arch003_public_fields_still_leak_but_do_not_count_as_kept() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/queue.rs",
            r#"pub struct RunQueue {
    pub items: Vec<u32>,
    pub head: usize,
    limit: usize,
}

impl RunQueue {
    pub fn full(&self) -> bool {
        !self.items.is_empty() && self.head >= self.limit
    }
}
"#,
        ),
        (
            "src/sched.rs",
            r#"use crate::queue::RunQueue;

pub fn rebalance(queue: &mut RunQueue) {
    queue.items.push(9);
}
"#,
        ),
    ]);
    let leaks = only_rule(&diagnostics, "ARCH003");
    assert_eq!(leaks.len(), 1, "expected one ARCH003: {diagnostics:?}");
    assert!(leaks[0].message.contains("`RunQueue::items` is known outside"));
    // The public `head` is neither reported nor named among the kept fields.
    assert!(leaks[0].help.contains("kept: limit"));
    assert!(!leaks[0].help.contains("kept: head"));
}

#[test]
fn arch003_nothing_kept_inside_is_not_a_guarded_type() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/queue.rs",
            r#"pub struct RunQueue {
    pub items: Vec<u32>,
    pub head: usize,
}

impl RunQueue {
    pub fn full(&self) -> bool {
        !self.items.is_empty() && self.head >= 1
    }
}
"#,
        ),
        (
            "src/sched.rs",
            r#"use crate::queue::RunQueue;

pub fn rebalance(queue: &mut RunQueue) {
    queue.items.push(9);
}
"#,
        ),
    ]);
    assert!(
        diagnostics.is_empty(),
        "a type keeping nothing inside is not a guarded type: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH004 shallow-module

/// A `store` module with a child, whose one type shows eight functions.
fn store_fixture(methods: &[&str], calls: &[&str]) -> Vec<(String, String)> {
    let store_impl = format!(
        r#"pub struct Store;

impl Store {{
{}
}}
"#,
        methods
            .iter()
            .enumerate()
            .map(|(index, name)| format!("    pub fn {name}(&self) -> u32 {{ {index} }}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let drive = format!(
        r#"use crate::store::Store;

pub fn drive(s: &Store) -> u32 {{
    {}
}}
"#,
        calls.join(" + ")
    );
    vec![
        ("src/lib.rs".to_owned(), drive),
        ("src/store/mod.rs".to_owned(), store_impl),
        (
            "src/store/inner.rs".to_owned(),
            "pub fn helper() {}\n".to_owned(),
        ),
    ]
}

fn store_fixture_refs(methods: &[&str]) -> Vec<(String, String)> {
    let calls: Vec<String> = methods
        .iter()
        .map(|name| format!("s.{name}()"))
        .collect();
    store_fixture(methods, &calls.iter().map(String::as_str).collect::<Vec<_>>())
}

fn lint_owned(files: &[(String, String)]) -> Vec<Diagnostic> {
    let refs: Vec<(&str, &str)> = files
        .iter()
        .map(|(path, source)| (path.as_str(), source.as_str()))
        .collect();
    lint(&refs)
}

const EIGHT_METHODS: &[&str] = &[
    "alpha", "beta", "gamma", "delta", "epsilon", "zeta", "eta", "theta",
];

#[test]
fn arch004_a_module_showing_more_than_seven_functions_is_shallow() {
    let diagnostics = lint_owned(&store_fixture_refs(EIGHT_METHODS));
    let shallow = only_rule(&diagnostics, "ARCH004");
    assert_eq!(shallow.len(), 1, "expected one ARCH004: {diagnostics:?}");
    assert_eq!(
        shallow[0].message,
        "`p::store` is shallow: it shows 8 of its 9 functions"
    );
    assert!(shallow[0].help.contains("`Store` shows 8 functions"));
    assert_eq!(diagnostics.len(), 1, "expected only ARCH004: {diagnostics:?}");
}

#[test]
fn arch004_seven_shown_functions_need_no_justification() {
    let diagnostics = lint_owned(&store_fixture_refs(&EIGHT_METHODS[..7]));
    assert!(
        diagnostics.is_empty(),
        "seven shown functions are small enough: {diagnostics:?}"
    );
}

#[test]
fn arch004_free_functions_group_under_the_types_they_know() {
    let store_impl = format!(
        r#"pub struct Store;

{}
"#,
        EIGHT_METHODS
            .iter()
            .enumerate()
            .map(|(index, name)| format!("pub fn {name}(s: &Store) -> u32 {{ {index} }}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let imports = EIGHT_METHODS.join(", ");
    let calls = EIGHT_METHODS
        .iter()
        .map(|name| format!("{name}(s)"))
        .collect::<Vec<_>>()
        .join(" + ");
    let drive = format!(
        r#"use crate::store::{{{imports}}};
use crate::store::Store;

pub fn drive(s: &Store) -> u32 {{
    {calls}
}}
"#
    );
    let diagnostics = lint_owned(&[
        ("src/lib.rs".to_owned(), drive),
        ("src/store/mod.rs".to_owned(), store_impl),
        (
            "src/store/inner.rs".to_owned(),
            "pub fn helper() {}\n".to_owned(),
        ),
    ]);
    let shallow = only_rule(&diagnostics, "ARCH004");
    assert_eq!(shallow.len(), 1, "expected one ARCH004: {diagnostics:?}");
    assert_eq!(
        shallow[0].message,
        "`p::store` is shallow: it shows 8 of its 9 functions"
    );
    // Free functions that know `Store` are listed under it, not one by one.
    assert!(shallow[0].help.contains("`Store` shows 8 functions"));
}

// ------------------------------------------------------------ suppression

#[test]
fn an_expect_marker_accounts_the_finding_with_its_reason() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        ("src/socket.rs", CYCLE_SOCKET_KINDS[1].1),
        (
            "src/kinds.rs",
            r#"use crate::socket::LIMIT;

pub struct Stream;

impl Stream {
    pub fn max(&self) -> usize {
        // perf-lint:expect(ARCH001, reason = "socket and kinds are one layer, split for the fixture")
        LIMIT
    }
}
"#,
        ),
    ]);
    assert_eq!(diagnostics.len(), 1, "expected one finding: {diagnostics:?}");
    assert_eq!(diagnostics[0].rule, "ARCH001-SUPPRESSED");
    assert_eq!(
        diagnostics[0].help,
        "socket and kinds are one layer, split for the fixture"
    );
}

// ------------------------------------------------------------ configuration

#[test]
fn a_lint_turned_off_does_not_run() {
    let cfg = ArchConfig {
        module_cycle: false,
        ..ArchConfig::default()
    };
    let diagnostics =
        lint_sources("p", CYCLE_SOCKET_KINDS, &cfg).expect("lint sources");
    assert!(
        only_rule(&diagnostics, "ARCH001").is_empty(),
        "a turned-off lint must not report: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH005 wide-directory

/// `count` letter-named files beside a lib.rs in `src/`.
fn wide_fixture(count: usize) -> Vec<(String, String)> {
    let mut files = vec![("src/lib.rs".to_owned(), String::new())];
    for name in ('a'..='z').take(count) {
        files.push((format!("src/{name}.rs"), String::new()));
    }
    files
}

#[test]
fn arch005_a_directory_of_more_than_fifteen_members_is_wide() {
    let diagnostics = lint_owned(&wide_fixture(15));
    let wide = only_rule(&diagnostics, "ARCH005");
    assert_eq!(wide.len(), 1, "expected one ARCH005: {diagnostics:?}");
    assert_eq!(
        wide[0].message,
        "`src/` is wide: it holds 16 files and directories, more than 15"
    );
    assert_eq!(wide[0].file, "src/lib.rs");
    assert!(wide[0].help.contains("16 files:"));
    assert_eq!(diagnostics.len(), 1, "expected only ARCH005: {diagnostics:?}");
}

#[test]
fn arch005_fifteen_members_are_still_readable() {
    let diagnostics = lint_owned(&wide_fixture(14));
    assert!(
        only_rule(&diagnostics, "ARCH005").is_empty(),
        "fifteen members need no split: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH006 long-file

/// A file of `lines` lines: one struct and comment filler.
fn long_source(lines: usize) -> String {
    let mut source = String::from("pub struct Big;\n");
    for _ in 1..lines {
        source.push_str("// filler\n");
    }
    source
}

#[test]
fn arch006_a_file_of_more_than_two_thousand_lines_is_long() {
    let diagnostics = lint(&[("src/lib.rs", &long_source(2_001))]);
    let long = only_rule(&diagnostics, "ARCH006");
    assert_eq!(long.len(), 1, "expected one ARCH006: {diagnostics:?}");
    assert_eq!(
        long[0].message,
        "`src/lib.rs` is long: it has 2001 lines, more than 2000"
    );
    assert_eq!(diagnostics.len(), 1, "expected only ARCH006: {diagnostics:?}");
}

#[test]
fn arch006_two_thousand_lines_need_no_split() {
    let diagnostics = lint(&[("src/lib.rs", &long_source(2_000))]);
    assert!(
        only_rule(&diagnostics, "ARCH006").is_empty(),
        "two thousand lines are the limit, not over it: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH007 time-in-test

#[test]
fn arch007_a_test_sleeping_on_the_real_clock() {
    let diagnostics = lint(&[(
        "src/lib.rs",
        r#"#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn waits() {
        std::thread::sleep(Duration::from_millis(5));
    }
}
"#,
    )]);
    let clocks = only_rule(&diagnostics, "ARCH007");
    assert_eq!(clocks.len(), 1, "expected one ARCH007: {diagnostics:?}");
    assert_eq!(
        clocks[0].message,
        "`p::tests::waits` uses the real clock: `std::thread::sleep`"
    );
    assert_eq!(clocks[0].file, "src/lib.rs");
    assert!(clocks[0].help.contains("src/lib.rs:7:1: `std::thread::sleep`"));
    assert_eq!(diagnostics.len(), 1, "expected only ARCH007: {diagnostics:?}");
}

#[test]
fn arch007_a_clock_call_named_through_an_import() {
    let diagnostics = lint(&[(
        "src/lib.rs",
        r#"use tokio::time::sleep;

#[cfg(test)]
mod tests {
    #[test]
    fn waits() {
        sleep(1);
    }
}
"#,
    )]);
    let clocks = only_rule(&diagnostics, "ARCH007");
    assert_eq!(clocks.len(), 1, "expected one ARCH007: {diagnostics:?}");
    assert!(clocks[0]
        .message
        .contains("uses the real clock: `tokio::time::sleep`"));
}

#[test]
fn arch007_a_wait_of_zero_only_yields() {
    let diagnostics = lint(&[(
        "src/lib.rs",
        r#"#[cfg(test)]
mod tests {
    #[test]
    fn yields() {
        std::thread::sleep(0);
    }
}
"#,
    )]);
    assert!(
        only_rule(&diagnostics, "ARCH007").is_empty(),
        "a wait of zero only yields: {diagnostics:?}"
    );
}

#[test]
fn arch007_a_fake_clock_stands_in_for_the_real_one() {
    let diagnostics = lint(&[(
        "src/lib.rs",
        r#"#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn waits() {
        tokio::time::pause();
        std::thread::sleep(Duration::from_millis(5));
    }
}
"#,
    )]);
    assert!(
        only_rule(&diagnostics, "ARCH007").is_empty(),
        "a paused clock is the fake one: {diagnostics:?}"
    );
}

#[test]
fn arch007_a_test_started_paused_uses_no_real_clock() {
    let diagnostics = lint(&[(
        "src/lib.rs",
        r#"#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn waits() {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}
"#,
    )]);
    assert!(
        only_rule(&diagnostics, "ARCH007").is_empty(),
        "start_paused puts the fake clock in: {diagnostics:?}"
    );
}

#[test]
fn arch007_production_code_on_the_clock_is_not_the_lints_concern() {
    let diagnostics = lint(&[(
        "src/lib.rs",
        r#"use std::time::Duration;

pub fn throttle() {
    std::thread::sleep(Duration::from_millis(5));
}
"#,
    )]);
    assert!(
        only_rule(&diagnostics, "ARCH007").is_empty(),
        "only tests are checked for the real clock: {diagnostics:?}"
    );
}

#[test]
fn arch007_a_tests_tree_file_is_a_test() {
    let diagnostics = lint(&[(
        "src/lib.rs",
        "",
    ), (
        "tests/waits.rs",
        r#"use std::time::Duration;

#[test]
fn waits() {
    std::thread::sleep(Duration::from_millis(5));
}
"#,
    )]);
    let clocks = only_rule(&diagnostics, "ARCH007");
    assert_eq!(clocks.len(), 1, "expected one ARCH007: {diagnostics:?}");
    assert_eq!(
        clocks[0].message,
        "`p::waits::waits` uses the real clock: `std::thread::sleep`"
    );
    assert_eq!(clocks[0].file, "tests/waits.rs");
}

// ------------------------------------------------------------ ARCH008 unused-pub

#[test]
fn arch008_a_pub_fn_nothing_in_a_binary_uses() {
    let diagnostics = lint(&[
        ("src/main.rs", "mod helper;\nfn main() { helper::used(); }\n"),
        ("src/helper.rs", "pub fn used() {}\npub fn unused() {}\n"),
    ]);
    let unused = only_rule(&diagnostics, "ARCH008");
    assert_eq!(unused.len(), 1, "expected one ARCH008: {diagnostics:?}");
    assert_eq!(
        unused[0].message,
        "`p::helper::unused` is `pub` but nothing uses it"
    );
    assert_eq!(unused[0].file, "src/helper.rs");
    assert_eq!(diagnostics.len(), 1, "expected only ARCH008: {diagnostics:?}");
}

#[test]
fn arch008_a_pub_fn_only_its_own_module_uses_is_too_wide() {
    let diagnostics = lint(&[
        ("src/main.rs", "mod helper;\nfn main() { helper::top(); }\n"),
        (
            "src/helper.rs",
            "pub fn top() { local(); }\npub fn local() {}\n",
        ),
    ]);
    let unused = only_rule(&diagnostics, "ARCH008");
    assert_eq!(unused.len(), 1, "expected one ARCH008: {diagnostics:?}");
    assert_eq!(
        unused[0].message,
        "`p::helper::local` is `pub` but is only used inside `p::helper`"
    );
    assert!(unused[0].help.contains("used by: p::helper"));
    assert_eq!(diagnostics.len(), 1, "expected only ARCH008: {diagnostics:?}");
}

#[test]
fn arch008_library_pub_items_are_left_alone() {
    // A library's `pub` items may serve consumers the linter cannot see.
    let diagnostics = lint(&[("src/lib.rs", "pub fn free() {}\n")]);
    assert!(
        only_rule(&diagnostics, "ARCH008").is_empty(),
        "a library crate is never checked for unused-pub: {diagnostics:?}"
    );
}

#[test]
fn arch008_uses_inside_macros_guards_and_else_blocks_count() {
    // The extractor reads macro bodies, match guards and patterns, and
    // let-else blocks, so an item used only there is not "unused".
    let diagnostics = lint(&[
        (
            "src/main.rs",
            "mod helper;\nfn main() {\n    let args = Some(1);\n    println!(\"{}\", helper::render());\n    match helper::kind() {\n        1 if helper::is_ready() => {}\n        _ => {}\n    }\n    let Some(x) = args else {\n        helper::fallback();\n        panic!()\n    };\n    let _ = x;\n}\n",
        ),
        (
            "src/helper.rs",
            "pub fn render() -> String { String::new() }\npub fn kind() -> i32 { 1 }\npub fn is_ready() -> bool { true }\npub fn fallback() {}\n",
        ),
    ]);
    assert!(
        only_rule(&diagnostics, "ARCH008").is_empty(),
        "uses inside macros, match guards, and let-else blocks count: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH009 hub-module

/// A crate with `count` leaf modules and a `hub` module wiring them all.
fn hub_fixture(count: usize) -> Vec<(String, String)> {
    let names: Vec<String> = ('a'..='z').take(count).map(|c| c.to_string()).collect();
    let mut files = vec![("src/lib.rs".to_owned(), "mod hub;\n".to_owned())];
    for name in &names {
        files.push((
            format!("src/{name}.rs"),
            "pub fn f() -> u32 { 0 }\n".to_owned(),
        ));
    }
    let uses = names
        .iter()
        .map(|name| format!("use crate::{name};"))
        .collect::<Vec<_>>()
        .join("\n");
    let calls = names
        .iter()
        .map(|name| format!("{name}::f()"))
        .collect::<Vec<_>>()
        .join(" + ");
    files.push((
        "src/hub.rs".to_owned(),
        format!("{uses}\npub fn wire() -> u32 {{ {calls} }}\n"),
    ));
    files
}

#[test]
fn arch009_a_module_knowing_more_than_seven_others_is_a_hub() {
    let diagnostics = lint_owned(&hub_fixture(8));
    let hubs = only_rule(&diagnostics, "ARCH009");
    assert_eq!(hubs.len(), 1, "expected one ARCH009: {diagnostics:?}");
    assert_eq!(
        hubs[0].message,
        "`p::hub` directly knows 8 other modules, more than a reader holds in mind"
    );
    assert!(hubs[0].help.contains("knows: p::a, p::b"));
    assert_eq!(diagnostics.len(), 1, "expected only ARCH009: {diagnostics:?}");
}

#[test]
fn arch009_seven_other_modules_need_no_grouping() {
    let diagnostics = lint_owned(&hub_fixture(7));
    assert!(
        only_rule(&diagnostics, "ARCH009").is_empty(),
        "seven others are small enough: {diagnostics:?}"
    );
}

#[test]
fn arch009_the_crate_root_is_the_composition_root() {
    let mut files = hub_fixture(8);
    // The wiring moves to the crate root: exempt, wiring is its job.
    let hub = files.pop().expect("hub file");
    let calls = ('a'..='h')
        .map(|name| format!("{name}::f()"))
        .collect::<Vec<_>>()
        .join(" + ");
    let _ = hub;
    files[0] = ("src/lib.rs".to_owned(), format!("pub fn wire() -> u32 {{ {calls} }}\n"));
    let diagnostics = lint_owned(&files);
    assert!(
        only_rule(&diagnostics, "ARCH009").is_empty(),
        "the crate root is exempt: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH010 impl-fragmentation

#[test]
fn arch010_methods_written_outside_the_types_home_are_fragments() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/a.rs",
            "pub struct T;\n\nimpl T {\n    pub fn m1(&self) -> u32 { 0 }\n}\n",
        ),
        ("src/b.rs", "impl crate::a::T { pub fn m2(&self) -> u32 { 0 } }\n"),
    ]);
    let fragments = only_rule(&diagnostics, "ARCH010");
    assert_eq!(fragments.len(), 1, "expected one ARCH010: {diagnostics:?}");
    assert_eq!(
        fragments[0].message,
        "`p::a::T` has 2 inherent methods, 1 of them written outside `p::a`"
    );
    assert!(fragments[0]
        .help
        .contains("src/b.rs:1:1: `T::m2` written in `p::b`"));
    assert!(fragments[0].help.contains("written in: 1x p::b"));
    assert_eq!(diagnostics.len(), 1, "expected only ARCH010: {diagnostics:?}");
}

#[test]
fn arch010_methods_beside_the_type_are_whole() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/a.rs",
            "pub struct T;\n\nimpl T {\n    pub fn m1(&self) -> u32 { 0 }\n    pub fn m2(&self) -> u32 { 0 }\n}\n",
        ),
    ]);
    assert!(
        only_rule(&diagnostics, "ARCH010").is_empty(),
        "methods beside their type are not fragments: {diagnostics:?}"
    );
}

#[test]
fn arch010_a_trait_impl_elsewhere_is_not_a_fragment() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        (
            "src/a.rs",
            r#"pub struct T;

impl T {
    pub fn m1(&self) -> u32 { 0 }
}

pub trait Tr {
    fn tr(&self);
}
"#,
        ),
        (
            "src/b.rs",
            "impl crate::a::Tr for crate::a::T { fn tr(&self) {} }\n",
        ),
    ]);
    assert!(
        only_rule(&diagnostics, "ARCH010").is_empty(),
        "trait impls elsewhere are ordinary Rust: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH011 layer-violation

const LAYER_FIXTURE: &[(&str, &str)] = &[
    ("src/lib.rs", ""),
    ("src/app.rs", "pub fn render() -> u32 { 0 }\n"),
    (
        "src/infra.rs",
        "use crate::app;\n\npub fn persist() -> u32 { app::render() }\n",
    ),
];

#[test]
fn arch011_a_lower_layer_knowing_a_higher_one_is_a_violation() {
    let cfg = ArchConfig {
        layers: vec!["app".to_owned(), "infra".to_owned()],
        ..ArchConfig::default()
    };
    let diagnostics = lint_sources("p", LAYER_FIXTURE, &cfg).expect("lint sources");
    let layers = only_rule(&diagnostics, "ARCH011");
    assert_eq!(layers.len(), 1, "expected one ARCH011: {diagnostics:?}");
    assert_eq!(
        layers[0].message,
        "`p::infra` (layer `infra`) uses `p::app` (layer `app`)"
    );
    assert!(layers[0].help.contains("by 1 item: render"));
    assert!(layers[0].help.contains("`infra` sits below `app` in app > infra"));
    assert_eq!(diagnostics.len(), 1, "expected only ARCH011: {diagnostics:?}");
}

#[test]
fn arch011_a_higher_layer_knowing_a_lower_one_is_the_design() {
    let cfg = ArchConfig {
        layers: vec!["app".to_owned(), "infra".to_owned()],
        ..ArchConfig::default()
    };
    let diagnostics = lint_sources(
        "p",
        &[
            ("src/lib.rs", ""),
            ("src/app.rs", "use crate::infra;\n\npub fn render() -> u32 { infra::persist() }\n"),
            ("src/infra.rs", "pub fn persist() -> u32 { 0 }\n"),
        ],
        &cfg,
    )
    .expect("lint sources");
    assert!(
        only_rule(&diagnostics, "ARCH011").is_empty(),
        "higher knowing lower is the point of layers: {diagnostics:?}"
    );
}

#[test]
fn arch011_without_configured_layers_the_lint_is_off() {
    let diagnostics = lint(LAYER_FIXTURE);
    assert!(
        only_rule(&diagnostics, "ARCH011").is_empty(),
        "no layers configured, no violations: {diagnostics:?}"
    );
}

// ------------------------------------------------------------ ARCH012 deep-nesting

#[test]
fn arch012_a_module_nested_more_than_four_levels_is_too_deep() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        ("src/a/b/c/d/e.rs", "pub fn f() {}\n"),
    ]);
    let deep = only_rule(&diagnostics, "ARCH012");
    assert_eq!(deep.len(), 1, "expected one ARCH012: {diagnostics:?}");
    assert_eq!(
        deep[0].message,
        "`p::a::b::c::d::e` is nested 5 modules deep, more than 4"
    );
    assert_eq!(deep[0].file, "src/a/b/c/d/e.rs");
    assert_eq!(diagnostics.len(), 1, "expected only ARCH012: {diagnostics:?}");
}

#[test]
fn arch012_four_levels_are_shallow_enough() {
    let diagnostics = lint(&[
        ("src/lib.rs", ""),
        ("src/a/b/c/d.rs", "pub fn f() {}\n"),
    ]);
    assert!(
        only_rule(&diagnostics, "ARCH012").is_empty(),
        "four levels are the limit, not over it: {diagnostics:?}"
    );
}
