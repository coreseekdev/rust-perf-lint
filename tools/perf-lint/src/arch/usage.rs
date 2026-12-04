//! The usage lints: what the code reaches for — clocks in tests, the surface
//! a type or module shows, the modules one module knows, and the layers it
//! may know.
//!
//! `ARCH007` (`time-in-test`): a test that waits for real time to pass, or
//! reads the real clock, ported from deslop-please's clock lint
//! (deterministic-machines/deslop-please, MIT), Rust-only. A test that waits
//! a while for something to happen is slow when it passes and fails when the
//! machine is busy; one that reads the clock checks something else on each
//! run. Either way the test guesses at a timing the code it tests does not
//! tell it. The fix is for the code to tell it: by something the test can
//! wait on, which says the work is done, or by a clock passed in, which the
//! test sets. A test, here, is the innermost item the calls are written in,
//! or their file when they are written in none.
//!
//! `ARCH008` (`unused-pub`): a `pub` item of a *binary* crate that nothing
//! uses, or that only its own module's subtree uses, is wider than any
//! interface it needs — Rust items are visible to their module and its
//! descendants by default. Only binary crates are checked: a library's `pub`
//! items may serve consumers outside the workspace, which the linter cannot
//! see.
//!
//! `ARCH009` (`hub-module`): a module whose code directly knows more other
//! modules than a reader holds in mind. The crate root is exempt: it is the
//! composition root, the place a crate wires its pieces together. Using one's
//! own subtree or one's ancestors is intra-subsystem and does not count
//! either; what counts is what a reader of the module must also load.
//!
//! `ARCH010` (`impl-fragmentation`): inherent methods of a type written
//! outside the module subtree the type is defined in. A type's own methods
//! belong with it; scattered `impl` blocks make its surface impossible to
//! read in one place.
//!
//! `ARCH011` (`layer-violation`): a lower layer using a higher one. Layers
//! are configured, highest first (`[rules.arch] layers = ["app", "domain",
//! "infra"]`); a module's layer is its outermost ancestor named in the list
//! (its crate's name counts too), and code may only know layers at or below
//! its own. The lint is off until `layers` names them.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use super::graph::Graph;
use super::model::{Item, ItemId, ItemKind, Model, NodeId, NodeKind};
use super::report::{counted, emit, item_site, listed, module_location, without_generics, HELD_IN_MIND};
use super::summary::{FileSummary, ImportKind, LocalDeclId, ModuleScope, RawImport, RawRef, RawRefKind};
use crate::Diagnostic;

/// What a call does with time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Clock {
    /// Waits for real time to pass, or reads the real clock.
    Real,
    /// Puts a fake clock in the real one's place for the code around it.
    Fake,
}

use Clock::{Fake, Real};

/// What keeps time in Rust. A timeout, such as `tokio::time::timeout`, only
/// bounds a wait for something else, and is not here.
const RUST: &[(&str, Clock)] = &[
    ("std::thread::sleep", Real),
    ("std::thread::sleep_ms", Real),
    ("std::thread::park_timeout", Real),
    ("std::time::Instant::now", Real),
    ("std::time::SystemTime::now", Real),
    ("tokio::time::sleep", Real),
    ("tokio::time::sleep_until", Real),
    ("tokio::time::interval", Real),
    ("tokio::time::interval_at", Real),
    ("tokio::time::Instant::now", Real),
    ("async_std::task::sleep", Real),
    ("chrono::Utc::now", Real),
    ("chrono::Local::now", Real),
    ("tokio::time::pause", Fake),
    ("tokio::time::advance", Fake),
];

/// A call of what keeps time, found in a test.
struct Found {
    call: &'static str,
    clock: Clock,
    line: usize,
    holder: Option<LocalDeclId>,
    zero: bool,
}

/// `ARCH007`: the reports of every test of every file, by its uses of the
/// real clock. The lint works on [`FileSummary`]s directly, not on the
/// resolved model: a clock call names a library's own function, not a
/// workspace item.
pub fn clocks_check(summaries: &[FileSummary]) -> Vec<Diagnostic> {
    summaries.iter().flat_map(clocks_in_file).collect()
}

fn clocks_in_file(summary: &FileSummary) -> Vec<Diagnostic> {
    let mut found: Vec<Found> = Vec::new();
    for raw in &summary.refs {
        if raw.is_test {
            if let Some(clock) = found_call(summary, raw) {
                found.push(clock);
            }
        }
    }
    // Fake clocks stand in for what is written inside their item: one set up
    // outside any item stands in for the whole file, one set up in an item
    // for what is written inside it.
    let fakes: Vec<Option<LocalDeclId>> = found
        .iter()
        .filter(|found| found.clock == Fake)
        .map(|found| found.holder)
        .chain(
            summary
                .decls
                .iter()
                .filter(|decl| decl.clock_paused)
                .map(|decl| Some(decl.local_id)),
        )
        .collect();
    let mut tests: BTreeMap<Option<LocalDeclId>, Vec<&Found>> = BTreeMap::new();
    for clock in found.iter().filter(|found| found.clock == Real && !found.zero) {
        let faked = fakes.iter().any(|fake| match (*fake, clock.holder) {
            (None, _) => true,
            (Some(fake), Some(holder)) => is_inside(summary, holder, fake),
            (Some(_), None) => false,
        });
        if !faked {
            tests.entry(clock.holder).or_default().push(clock);
        }
    }
    tests
        .into_iter()
        .map(|(holder, uses)| report(summary, holder, uses))
        .collect()
}

/// Whether code in `holder` is written inside `outer`, by the chain of
/// parents the extractor recorded.
fn is_inside(summary: &FileSummary, holder: LocalDeclId, outer: LocalDeclId) -> bool {
    let mut at = Some(holder);
    for _ in 0..16 {
        match at {
            None => return false,
            Some(id) if id == outer => return true,
            Some(id) => at = summary.decls[id.0 as usize].parent_decl,
        }
    }
    false
}

/// What keeps time that `raw`, a reference in `summary`'s file, names.
fn found_call(summary: &FileSummary, raw: &RawRef) -> Option<Found> {
    let RawRefKind::Path(segments) = &raw.kind else {
        return None;
    };
    let name = segments.last()?;
    if !RUST
        .iter()
        .any(|(call, _)| parts(call).last() == Some(name.as_str()))
    {
        return None;
    }
    let (first, rest) = segments.split_first()?;
    let mut path = imported(summary, raw.scope, first).unwrap_or_else(|| vec![first.clone()]);
    path.extend(rest.iter().cloned());
    let &(call, clock) = RUST
        .iter()
        .find(|(name, _)| parts(name).eq(path.iter().map(String::as_str)))?;
    Some(Found {
        call,
        clock,
        line: raw.line,
        holder: raw.holder,
        zero: raw.last_argument_zero,
    })
}

/// `std::thread::sleep`: a name's parts.
fn parts(name: &str) -> impl Iterator<Item = &str> {
    name.split(['/', '.', ':']).filter(|part| !part.is_empty())
}

/// The path `name` stands for in `scope` of `summary`'s file, by an import
/// there or in a scope around it.
fn imported(summary: &FileSummary, scope: ModuleScope, name: &str) -> Option<Vec<String>> {
    let mut scopes = std::iter::successors(Some(scope), |scope| match scope {
        ModuleScope::FileRoot => None,
        ModuleScope::Inline(local) => summary
            .inline_modules
            .get(local.0 as usize)
            .map(|module| module.parent),
    });
    scopes.find_map(|scope| {
        summary
            .imports
            .iter()
            .filter(|import| import.scope == scope)
            .find_map(|import| {
                binding(import).filter(|(alias, _)| *alias == name)
            })
            .map(|(_, path)| path)
    })
}

/// The name an import binds, and the path it stands for. Rust writes the name
/// in the path: `use std::time::Instant as Now`, `use std::thread`.
fn binding(import: &RawImport) -> Option<(&str, Vec<String>)> {
    match &import.kind {
        ImportKind::Namespace { alias } => Some((alias, import.path_segments.clone())),
        ImportKind::Named { name, alias } => Some((
            alias.as_deref().unwrap_or(name),
            import.path_segments.clone(),
        )),
        ImportKind::Glob => None,
    }
}

/// `p::foo::tests::test_waits`: the package, module path, and inline modules
/// a declaration's scope displays as.
fn scope_display(summary: &FileSummary, scope: ModuleScope) -> String {
    let mut segments: Vec<&str> = summary.module_path.iter().map(String::as_str).collect();
    let mut inline = Vec::new();
    let mut at = scope;
    while let ModuleScope::Inline(local) = at {
        let module = &summary.inline_modules[local.0 as usize];
        inline.push(module.name.as_str());
        at = module.parent;
    }
    inline.reverse();
    segments.extend(inline);
    if segments.is_empty() {
        summary.package.clone()
    } else {
        format!("{}::{}", summary.package, segments.join("::"))
    }
}

/// The report of the test `holder`, by its `uses` of the clock.
fn report(summary: &FileSummary, holder: Option<LocalDeclId>, mut uses: Vec<&Found>) -> Diagnostic {
    let test = match holder {
        Some(id) => {
            let decl = &summary.decls[id.0 as usize];
            format!("{}::{}", scope_display(summary, decl.scope), decl.name)
        }
        None => summary.label.clone(),
    };
    uses.sort_by_key(|clock| (clock.line, clock.call));
    let mut notes: Vec<String> = uses
        .iter()
        .take(HELD_IN_MIND)
        .map(|clock| format!("{}:{}:1: `{}`", summary.label, clock.line, clock.call))
        .collect();
    if uses.len() > HELD_IN_MIND {
        notes.push(format!(
            "and {}",
            counted(uses.len() - HELD_IN_MIND, "more call")
        ));
    }
    // By what it calls, how many times, most first.
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for clock in &uses {
        *counts.entry(clock.call).or_default() += 1;
    }
    let mut calls: Vec<(usize, String)> = counts
        .into_iter()
        .map(|(call, count)| (count, call.to_owned()))
        .collect();
    calls.sort_by(|(a, call_a), (b, call_b)| b.cmp(a).then_with(|| call_a.cmp(call_b)));
    let named: Vec<String> = calls.iter().map(|(_, call)| format!("`{call}`")).collect();
    emit(
        "ARCH007",
        summary.label.clone(),
        uses[0].line,
        format!("`{test}` uses the real clock: {}", listed(&named)),
        notes,
        "what is the test waiting for? wait for that itself (a channel, a join handle, a barrier), or pass the clock in and let the test set it",
    )
}

/// `ARCH008`: the `pub` items of binary crates that are wider than their use.
pub fn unused_pub(model: &Model) -> Vec<Diagnostic> {
    let binaries = binary_packages(model);
    if binaries.is_empty() {
        return Vec::new();
    }
    // Usage of an item: every reference to it, or to anything hanging on it
    // (a type's methods, variants and fields), by the module it is written in.
    let mut uses: HashMap<ItemId, BTreeSet<NodeId>> = HashMap::new();
    for reference in &model.references {
        let mut at = Some(reference.item);
        for _ in 0..16 {
            let Some(item) = at else { break };
            uses.entry(item).or_default().insert(reference.from);
            at = model.items[item.index()].parent;
        }
    }
    let mut diagnostics = Vec::new();
    for (index, item) in model.items.iter().enumerate() {
        if !candidate(model, item, &binaries) {
            continue;
        }
        let id = ItemId::new(index);
        let display = format!("{}::{}", model.tree.display(item.owner), item.name);
        let (file, line) = item_site(model, id);
        match uses.get(&id) {
            None => diagnostics.push(emit(
                "ARCH008",
                file,
                line,
                format!("`{display}` is `pub` but nothing uses it"),
                Vec::new(),
                "drop the `pub` — nothing in this binary crate uses it, and a binary has no outside consumers; or remove the item if it is dead",
            )),
            Some(froms) if froms.iter().all(|from| model.tree.is_within(*from, item.owner)) => {
                let mut modules: Vec<String> = froms
                    .iter()
                    .map(|&module| model.tree.display(module))
                    .collect();
                modules.sort();
                diagnostics.push(emit(
                    "ARCH008",
                    file,
                    line,
                    format!(
                        "`{display}` is `pub` but is only used inside `{}`",
                        model.tree.display(item.owner)
                    ),
                    vec![format!("used by: {}", listed(&modules))],
                    "drop the `pub`: Rust items are visible to their module and its descendants by default, which already covers every use",
                ));
            }
            _ => {}
        }
    }
    diagnostics
}

/// A candidate for narrowing: a top-level `pub` type, function or constant of
/// a non-test binary crate, other than the entry point.
fn candidate(model: &Model, item: &Item, binaries: &HashSet<NodeId>) -> bool {
    if item.parent.is_some() || item.module.is_some() {
        return false;
    }
    if !matches!(
        item.kind,
        ItemKind::Type | ItemKind::Function | ItemKind::Constant
    ) {
        return false;
    }
    if !item.exported {
        return false;
    }
    if model.tree.is_test(item.owner)
        || item.file.is_some_and(|file| model.files[file.index()].test)
    {
        return false;
    }
    let Some(package) = model.tree.package_of(item.owner) else {
        return false;
    };
    if !binaries.contains(&package) {
        return false;
    }
    // `fn main` is the entry point, not an interface.
    !(item.kind == ItemKind::Function
        && item.name == "main"
        && model.tree.node(item.owner).kind == NodeKind::Package)
}

/// Packages carrying a `src/main.rs` and no `src/lib.rs`: binary crates,
/// whose `pub` marks can never serve an outside consumer.
fn binary_packages(model: &Model) -> HashSet<NodeId> {
    let mut set = HashSet::new();
    for id in model.tree.ids() {
        if model.tree.node(id).kind != NodeKind::Package {
            continue;
        }
        let root_file = |name: &str| {
            model.files.iter().any(|file| {
                file.module == id && (file.path == name || file.path.ends_with(&format!("/{name}")))
            })
        };
        if root_file("src/main.rs") && !root_file("src/lib.rs") {
            set.insert(id);
        }
    }
    set
}

/// `ARCH009`: a module whose code directly knows more other modules than a
/// reader holds in mind.
pub fn hub_check(model: &Model, graph: &Graph) -> Vec<Diagnostic> {
    // By module, the distinct outside modules its things know, wrapper-
    // resolved and test-free, as the graph records uses.
    let mut known: BTreeMap<NodeId, BTreeSet<NodeId>> = BTreeMap::new();
    for usage in &graph.uses {
        let Some(user) = usage.user else { continue };
        let Some(used) = graph.thing_of[usage.item.index()] else {
            continue;
        };
        if user == used {
            continue;
        }
        let home = graph.things[user.index()].home;
        let other = graph.things[used.index()].home;
        if home == other {
            continue;
        }
        // Using one's own subtree or one's ancestors is intra-subsystem.
        if model.tree.is_within(other, home) || model.tree.is_within(home, other) {
            continue;
        }
        known.entry(home).or_default().insert(other);
    }
    let mut diagnostics = Vec::new();
    for (module, others) in known {
        if others.len() <= HELD_IN_MIND {
            continue;
        }
        // The crate root is the composition root: wiring is its job.
        if model.tree.node(module).kind == NodeKind::Package {
            continue;
        }
        let mut modules: Vec<String> = others
            .iter()
            .map(|&other| model.tree.display(other))
            .collect();
        modules.sort();
        let (file, line) = module_location(model, module)
            .map(|location| (location.file, location.line))
            .unwrap_or_else(|| (model.files[0].path.clone(), 1));
        diagnostics.push(emit(
            "ARCH009",
            file,
            line,
            format!(
                "`{}` directly knows {} other modules, more than a reader holds in mind",
                model.tree.display(module),
                others.len()
            ),
            vec![format!("knows: {}", listed(&modules))],
            "a module that directly knows more than seven others cannot be read without loading them all — group the uses behind narrower modules, or split this one by what its parts actually need",
        ));
    }
    diagnostics
}

/// `ARCH010`: types whose inherent methods are written outside their home.
pub fn fragments(model: &Model) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    for (index, item) in model.items.iter().enumerate() {
        if item.kind != ItemKind::Type || item.parent.is_some() {
            continue;
        }
        if model.tree.is_test(item.owner)
            || item.file.is_some_and(|file| model.files[file.index()].test)
        {
            continue;
        }
        let id = ItemId::new(index);
        // Inherent methods: non-test, non-trait functions hanging on the type.
        let methods: Vec<(ItemId, &Item)> = model
            .items
            .iter()
            .enumerate()
            .filter(|(_, method)| {
                method.parent == Some(id)
                    && method.kind == ItemKind::Function
                    && !method.trait_impl
                    && !model.tree.is_test(method.owner)
                    && !method.file.is_some_and(|file| model.files[file.index()].test)
            })
            .map(|(index, method)| (ItemId::new(index), method))
            .collect();
        let outsiders: Vec<(ItemId, &Item)> = methods
            .iter()
            .filter(|(_, method)| !model.tree.is_within(method.owner, item.owner))
            .copied()
            .collect();
        if methods.len() < 2 || outsiders.is_empty() {
            continue;
        }
        let display = format!("{}::{}", model.tree.display(item.owner), item.name);
        let home = model.tree.display(item.owner);
        let (file, line) = item_site(model, id);
        let mut notes: Vec<String> = outsiders
            .iter()
            .take(HELD_IN_MIND)
            .map(|(method_id, method)| {
                let (file, line) = item_site(model, *method_id);
                format!(
                    "{file}:{line}:1: `{}` written in `{}`",
                    method.name,
                    model.tree.display(method.owner)
                )
            })
            .collect();
        if outsiders.len() > HELD_IN_MIND {
            notes.push(format!(
                "and {}",
                counted(outsiders.len() - HELD_IN_MIND, "more method")
            ));
        }
        // The modules the outsiders are written in, for the overview.
        let mut modules: BTreeMap<String, usize> = BTreeMap::new();
        for (_, method) in &outsiders {
            *modules.entry(model.tree.display(method.owner)).or_default() += 1;
        }
        let modules: Vec<String> = modules
            .into_iter()
            .map(|(module, count)| format!("{count}x {module}"))
            .collect();
        notes.push(format!("written in: {}", listed(&modules)));
        diagnostics.push(emit(
            "ARCH010",
            file,
            line,
            format!(
                "`{display}` has {}, {} of them written outside `{home}`",
                counted(methods.len(), "inherent method"),
                outsiders.len()
            ),
            notes,
            "a type's inherent methods belong with it — move the `impl` block next to the type, or move the type; scattered impl blocks make its surface impossible to read in one place",
        ));
    }
    diagnostics
}

/// The items of a violating tie, with the first site they are written at.
#[derive(Default)]
struct Tie {
    items: BTreeSet<String>,
    sites: BTreeSet<(String, usize)>,
}

/// `ARCH011`: a lower layer using a higher one, by the configured order.
pub fn layers_check(model: &Model, layers: &[String]) -> Vec<Diagnostic> {
    let order: HashMap<&str, usize> = layers
        .iter()
        .enumerate()
        .map(|(index, name)| (name.as_str(), index))
        .collect();
    // By (from, to) module pair, the items a lower layer knows of a higher.
    let mut ties: BTreeMap<(NodeId, NodeId), Tie> = BTreeMap::new();
    for reference in model.references.iter().filter(|r| !r.test) {
        let item = &model.items[reference.item.index()];
        let test = model.tree.is_test(item.owner)
            || item.file.is_some_and(|file| model.files[file.index()].test);
        if item.kind == ItemKind::Module || test {
            continue;
        }
        let Some(from_layer) = layer_of(model, &order, reference.from) else {
            continue;
        };
        let Some(to_layer) = layer_of(model, &order, item.owner) else {
            continue;
        };
        // Knowing one's own layer or a lower one is the layer's job.
        if to_layer >= from_layer {
            continue;
        }
        let tie = ties.entry((reference.from, item.owner)).or_default();
        tie.items.insert(without_generics(&item.name));
        tie.sites.insert((
            model.files[reference.file.index()].path.clone(),
            reference.line,
        ));
    }
    let mut diagnostics = Vec::new();
    for ((from, to), tie) in ties {
        let from_name = model.tree.node(from).name.clone();
        let to_name = model.tree.node(to).name.clone();
        let order_display = layers.join(" > ");
        let mut notes: Vec<String> = tie
            .sites
            .iter()
            .take(HELD_IN_MIND)
            .map(|(file, line)| format!("{file}:{line}:1"))
            .collect();
        if tie.sites.len() > HELD_IN_MIND {
            notes.push(format!(
                "and {}",
                counted(tie.sites.len() - HELD_IN_MIND, "more place")
            ));
        }
        let items: Vec<String> = tie.items.into_iter().collect();
        notes.push(format!("by {}: {}", counted(items.len(), "item"), listed(&items)));
        let (file, line) = tie.sites.first().expect("a tie has a site").clone();
        diagnostics.push(emit(
            "ARCH011",
            file,
            line,
            format!(
                "`{}` (layer `{from_name}`) uses `{}` (layer `{to_name}`)",
                model.tree.display(from),
                model.tree.display(to)
            ),
            notes,
            &format!(
                "`{from_name}` sits below `{to_name}` in {order_display} and may not know it — move the shared item down, invert the dependency, or re-tier the modules",
            ),
        ));
    }
    diagnostics
}

/// A module's layer: the index of its outermost ancestor (crate name
/// included) named in the layer order.
fn layer_of(model: &Model, order: &HashMap<&str, usize>, module: NodeId) -> Option<usize> {
    let mut ancestors: Vec<NodeId> = model
        .tree
        .ancestors(module)
        .filter(|&ancestor| model.tree.node(ancestor).kind != NodeKind::Workspace)
        .collect();
    ancestors.reverse();
    ancestors
        .into_iter()
        .find_map(|ancestor| order.get(model.tree.node(ancestor).name.as_str()).copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_name_is_read_by_parts() {
        assert_eq!(parts("std::thread::sleep").count(), 3);
        assert_eq!(
            parts("std::thread::sleep").collect::<Vec<_>>(),
            ["std", "thread", "sleep"]
        );
    }
}
