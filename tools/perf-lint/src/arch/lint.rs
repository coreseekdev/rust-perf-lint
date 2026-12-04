//! The architecture lints, ported from deslop-please
//! (deterministic-machines/deslop-please, MIT) onto this crate's
//! `Diagnostic` shape:
//!
//! - `ARCH001` (`module-cycle`): sibling modules that use each other in a
//!   circle, so there is no order to read them in.
//! - `ARCH002` (`tangle`): things that know each other in a circle, written
//!   in more than one module, or more of them than a reader holds in mind.
//! - `ARCH003` (`field-leak`): code that works on a field of a type it is not
//!   part of, where the type otherwise guards its fields.
//! - `ARCH004` (`shallow-module`): a crate, or a module with child modules,
//!   that shows more functions than a reader holds in mind, at least as many
//!   as it hides, and a list that long.
//! - `ARCH005` (`wide-directory`, in `shape`): a directory holding more
//!   files and directories than a listing makes readable.
//! - `ARCH006` (`long-file`, in `shape`): a file of more lines than a
//!   reader scrolls through.
//! - `ARCH007` (`time-in-test`, in `usage`): a test that waits for real
//!   time to pass, or reads the real clock.
//! - `ARCH008` (`unused-pub`, in `usage`): a `pub` item of a binary crate
//!   that nothing uses, or that only its own module uses.
//! - `ARCH009` (`hub-module`, in `usage`): a module that directly knows more
//!   other modules than a reader holds in mind.
//! - `ARCH010` (`impl-fragmentation`, in `usage`): inherent methods of a
//!   type written outside the module subtree it is defined in.
//! - `ARCH011` (`layer-violation`, in `usage`): a lower layer using a
//!   higher one, from the configured layer order.
//! - `ARCH012` (`deep-nesting`, in `shape`): a module nested deeper than
//!   four levels below its crate.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use super::graph::{circles, Graph, ThingId};
use super::model::{ItemId, ItemKind, Model, NodeId, NodeKind, Reference, Tree};
use super::summary::FileSummary;
use super::{shape, usage};
use crate::Diagnostic;

// The reporting helpers every lint shares, defined in `report` (a leaf
// module) and re-exported here so the lints below reach them by `use super::*`.
pub(crate) use super::report::{
    clickable, counted, emit, full_name, in_scope, listed, module_location, without_generics,
    Location, HELD_IN_MIND,
};

/// Which architecture lints are enabled. All are on by default; each can be
/// turned off in `perf-lint.toml` (`[rules.arch]`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ArchConfig {
    #[serde(default = "default_true")]
    pub module_cycle: bool,
    #[serde(default = "default_true")]
    pub tangle: bool,
    #[serde(default = "default_true")]
    pub field_leak: bool,
    #[serde(default = "default_true")]
    pub shallow_module: bool,
    /// `ARCH005` (`wide-directory`).
    #[serde(default = "default_true")]
    pub wide_directory: bool,
    /// `ARCH006` (`long-file`).
    #[serde(default = "default_true")]
    pub long_file: bool,
    /// `ARCH007` (`time-in-test`).
    #[serde(default = "default_true")]
    pub time_in_test: bool,
    /// `ARCH008` (`unused-pub`, binary crates only).
    #[serde(default = "default_true")]
    pub unused_pub: bool,
    /// `ARCH009` (`hub-module`).
    #[serde(default = "default_true")]
    pub hub_module: bool,
    /// `ARCH010` (`impl-fragmentation`).
    #[serde(default = "default_true")]
    pub impl_fragmentation: bool,
    /// `ARCH011` (`layer-violation`); only active when `layers` names them.
    #[serde(default = "default_true")]
    pub layer_violation: bool,
    /// `ARCH012` (`deep-nesting`).
    #[serde(default = "default_true")]
    pub deep_nesting: bool,
    /// Ordered layer names for `ARCH011`, highest first
    /// (`["app", "domain", "infra"]`). Empty leaves the lint off.
    #[serde(default)]
    pub layers: Vec<String>,
}

fn default_true() -> bool {
    true
}

impl Default for ArchConfig {
    fn default() -> Self {
        Self {
            module_cycle: true,
            tangle: true,
            field_leak: true,
            shallow_module: true,
            wide_directory: true,
            long_file: true,
            time_in_test: true,
            unused_pub: true,
            hub_module: true,
            impl_fragmentation: true,
            layer_violation: true,
            deep_nesting: true,
            layers: Vec::new(),
        }
    }
}

/// Every enabled architecture lint over `model`, as crate diagnostics.
pub fn check(model: &Model, summaries: &[FileSummary], cfg: &ArchConfig) -> Vec<Diagnostic> {
    let graph = Graph::new(model);
    let mut diagnostics = Vec::new();
    if cfg.module_cycle {
        diagnostics.extend(cycles::check(model, None));
    }
    if cfg.tangle {
        diagnostics.extend(tangles::check(model, &graph, None));
    }
    if cfg.field_leak {
        diagnostics.extend(leaks::check(model, &graph, None));
    }
    if cfg.shallow_module {
        diagnostics.extend(shallow::check(model, &graph, None));
    }
    if cfg.wide_directory {
        diagnostics.extend(shape::wide_directories(model));
    }
    if cfg.long_file {
        diagnostics.extend(shape::long_files(model));
    }
    if cfg.time_in_test {
        diagnostics.extend(usage::clocks_check(summaries));
    }
    if cfg.unused_pub {
        diagnostics.extend(usage::unused_pub(model));
    }
    if cfg.hub_module {
        diagnostics.extend(usage::hub_check(model, &graph));
    }
    if cfg.impl_fragmentation {
        diagnostics.extend(usage::fragments(model));
    }
    if cfg.layer_violation && !cfg.layers.is_empty() {
        diagnostics.extend(usage::layers_check(model, &cfg.layers));
    }
    if cfg.deep_nesting {
        diagnostics.extend(shape::nesting_check(model));
    }
    diagnostics.sort_by(|a, b| {
        a.rule
            .cmp(&b.rule)
            .then_with(|| a.file.cmp(&b.file))
            .then_with(|| a.line.cmp(&b.line))
    });
    diagnostics
}

/// The references by which one member of a circle knows another.
#[derive(Default)]
struct Tie {
    items: BTreeSet<ItemId>,
    /// The items whose code holds them.
    holders: BTreeSet<ItemId>,
    sites: BTreeSet<(String, usize)>,
    /// By each module it is written in, as its report counts them, its
    /// first site there.
    written: BTreeMap<NodeId, (String, usize)>,
}

impl Tie {
    /// Adds `reference`, which is to `item` or to a wrapper of it, written in
    /// `module`.
    fn add(&mut self, model: &Model, item: ItemId, reference: &Reference, module: NodeId) {
        self.items.insert(item);
        self.holders.extend(reference.holder);
        let path = &model.files[reference.file.index()].path;
        let site = (path.clone(), reference.line);
        let first = self.written.entry(module).or_insert_with(|| site.clone());
        if site < *first {
            *first = site.clone();
        }
        self.sites.insert(site);
    }

    /// How many items it ties by: what cutting it takes.
    fn cost(&self) -> usize {
        self.items.len()
    }

    fn site(&self) -> Location {
        let (file, line) = self.sites.first().expect("a tie has a site");
        Location {
            file: file.clone(),
            line: *line,
        }
    }

    /// `src/kinds.rs:2:1: `kinds` uses `socket` by 1 item: LIMIT`, and the
    /// first site in each other module it is written in.
    fn note(&self, model: &Model, verb: &str, (user, used): &(String, String)) -> String {
        let site = self.site();
        let firsts: BTreeSet<&(String, usize)> = self.written.values().collect();
        let elsewhere: Vec<String> = firsts
            .into_iter()
            .filter(|(file, line)| (file, *line) != (&site.file, site.line))
            .map(|(file, line)| {
                clickable(&Location {
                    file: file.clone(),
                    line: *line,
                })
            })
            .collect();
        let also = if elsewhere.is_empty() {
            String::new()
        } else {
            format!("; also at {}", listed(&elsewhere))
        };
        format!(
            "{}: `{user}` {verb} `{used}` by {}: {}{also}",
            clickable(&site),
            counted(self.items.len(), "item"),
            listed(&names(model, &self.items))
        )
    }
}

/// `Stream::{self, new}, LIMIT`: `names`, with those under one name written
/// once, as a `use` declaration writes them.
fn grouped(names: &[String]) -> String {
    let mut groups: Vec<(&str, Vec<String>)> = Vec::new();
    for name in names {
        let (head, tail) = name.split_once("::").unwrap_or((name, "self"));
        match groups.iter_mut().find(|(other, _)| *other == head) {
            Some((_, tails)) => tails.push(tail.to_owned()),
            None => groups.push((head, vec![tail.to_owned()])),
        }
    }
    let written: Vec<String> = groups
        .into_iter()
        .map(|(head, tails)| match &tails[..] {
            [tail] if tail == "self" => head.to_owned(),
            [tail] => format!("{head}::{tail}"),
            _ => format!("{head}::{{{}}}", listed(&tails)),
        })
        .collect();
    listed(&written)
}

fn names(model: &Model, items: &BTreeSet<ItemId>) -> Vec<String> {
    items
        .iter()
        .map(|item| without_generics(&model.items[item.index()].name))
        .collect()
}

/// What is reported of a circle of `members` `noun`s, by the ties between
/// them, each by the names of the two it ties: where its cheapest tie is, and
/// a note for each tie. The ties of fewest items come first: they are the
/// cheapest to cut.
fn circle_report(
    model: &Model,
    verb: &str,
    noun: &str,
    members: usize,
    mut ties: Vec<((String, String), &Tie)>,
) -> (Option<Location>, Vec<String>) {
    ties.sort_by(|(a, tie_a), (b, tie_b)| (tie_a.cost(), a).cmp(&(tie_b.cost(), b)));
    let mut notes: Vec<String> = ties
        .iter()
        .take(HELD_IN_MIND)
        .map(|(names, tie)| tie.note(model, verb, names))
        .collect();
    if ties.len() > HELD_IN_MIND {
        notes.push(format!(
            "and {}",
            counted(ties.len() - HELD_IN_MIND, "more tie")
        ));
    }
    let circle = shortest_circle(&ties);
    let steps: Vec<String> = circle
        .iter()
        .map(|&at| {
            let ((user, _), tie) = &ties[at];
            let holders = names(model, &tie.holders);
            let items = grouped(&names(model, &tie.items));
            match &holders[..] {
                [holder] => format!("{user}: {holder} uses {items}"),
                _ => format!("{user} uses {items}"),
            }
        })
        .collect();
    let mut rest_parts = Vec::new();
    if members > circle.len() {
        rest_parts.push(counted(members - circle.len(), &format!("more {noun}")));
    }
    if ties.len() > circle.len() {
        rest_parts.push(counted(ties.len() - circle.len(), "more tie"));
    }
    let circle_note = format!(
        "circle: {}{}{}",
        steps.join(" -> "),
        if rest_parts.is_empty() { "" } else { " (" },
        rest_parts.join(", ")
    );
    let circle_note = if rest_parts.is_empty() {
        circle_note
    } else {
        format!("{circle_note})")
    };
    notes.push(circle_note);
    (ties.first().map(|(_, tie)| tie.site()), notes)
}

/// The shortest circle through the first of `ties`, each by the names of the
/// two it ties: the indexes of the ties it takes, in order, the first first.
/// Of two as short, it takes the cheaper ties, which come first.
fn shortest_circle<T>(ties: &[((String, String), T)]) -> Vec<usize> {
    let ((start, end), _) = &ties[0];
    let mut reached: BTreeMap<&str, Option<usize>> = BTreeMap::from([(end.as_str(), None)]);
    let mut queue = VecDeque::from([end.as_str()]);
    while let Some(at) = queue.pop_front().filter(|&at| at != start) {
        for (index, ((user, used), _)) in ties.iter().enumerate() {
            if user == at && !reached.contains_key(used.as_str()) {
                reached.insert(used, Some(index));
                queue.push_back(used);
            }
        }
    }
    let mut circle = vec![];
    let mut at = start.as_str();
    while let Some(&Some(index)) = reached.get(at) {
        circle.push(index);
        at = &ties[index].0.0;
    }
    circle.push(0);
    circle.reverse();
    circle
}

/// ARCH001 `module-cycle`: sibling modules that use each other in a circle.
mod cycles {
    use super::*;

    pub fn check(model: &Model, scope: Option<NodeId>) -> Vec<Diagnostic> {
        let tree = &model.tree;
        // By parent, the ties between its children.
        let mut ties: BTreeMap<NodeId, BTreeMap<(NodeId, NodeId), Tie>> = BTreeMap::new();
        for reference in model.references.iter().filter(|r| !r.test) {
            let item = &model.items[reference.item.index()];
            let test = tree.is_test(item.owner)
                || item.file.is_some_and(|file| model.files[file.index()].test);
            if item.kind == ItemKind::Module || test {
                continue;
            }
            if let Some((parent, user, used)) = siblings(tree, reference.from, item.owner) {
                ties.entry(parent)
                    .or_default()
                    .entry((user, used))
                    .or_default()
                    .add(model, reference.item, reference, user);
            }
        }
        let mut diagnostics = Vec::new();
        for (parent, ties) in ties {
            let mut children: Vec<NodeId> = ties.keys().flat_map(|&(a, b)| [a, b]).collect();
            children.sort();
            children.dedup();
            let place = |child: NodeId| children.binary_search(&child).expect("a tied child");
            let mut uses = vec![Vec::new(); children.len()];
            for &(user, used) in ties.keys() {
                uses[place(user)].push(place(used));
            }
            for circle in circles(&uses) {
                let members: Vec<NodeId> = circle.into_iter().map(|at| children[at]).collect();
                if members.iter().any(|&member| in_scope(tree, scope, member)) {
                    diagnostics.push(diagnostic(model, parent, &members, &ties));
                }
            }
        }
        diagnostics
    }

    /// The module that holds both `a` and `b`, and its children that hold
    /// each, unless one of the two holds the other or they are in different
    /// crates.
    fn siblings(tree: &Tree, a: NodeId, b: NodeId) -> Option<(NodeId, NodeId, NodeId)> {
        let parent = tree.common_ancestor(a, b);
        if parent == a || parent == b || tree.node(parent).kind == NodeKind::Workspace {
            return None;
        }
        let child = |of: NodeId| {
            tree.ancestors(of)
                .find(|&node| tree.parent(node) == Some(parent))
        };
        Some((parent, child(a)?, child(b)?))
    }

    fn diagnostic(
        model: &Model,
        parent: NodeId,
        members: &[NodeId],
        ties: &BTreeMap<(NodeId, NodeId), Tie>,
    ) -> Diagnostic {
        let tree = &model.tree;
        let name = |module: NodeId| tree.node(module).name.clone();
        let mut names: Vec<String> = members.iter().map(|&member| name(member)).collect();
        names.sort();
        let inside = ties
            .iter()
            .filter(|((user, used), _)| members.contains(user) && members.contains(used))
            .map(|(&(user, used), tie)| ((name(user), name(used)), tie))
            .collect();
        let (location, mut notes) = circle_report(model, "uses", "module", members.len(), inside);
        notes.insert(0, format!("members: {}", listed(&names)));
        let (file, line) = location
            .map(|l| (l.file, l.line))
            .unwrap_or_else(|| (model.files[0].path.clone(), 1));
        emit(
            "ARCH001",
            file,
            line,
            format!(
                "{} in `{}` use each other in a circle",
                counted(members.len(), "module"),
                tree.display(parent)
            ),
            notes,
            "decide the intended layer of abstraction: which module should sit at which layer? Cut one tie — move the shared item down a layer or split the modules so there is an order to read them in",
        )
    }
}

/// ARCH002 `tangle`: things that know each other in a circle, written in more
/// than one module, or more of them than a reader holds in mind.
mod tangles {
    use super::*;

    #[derive(Default)]
    struct Written {
        modules: BTreeSet<NodeId>,
        ties: BTreeMap<(ThingId, ThingId), Tie>,
    }

    pub fn check(model: &Model, graph: &Graph, scope: Option<NodeId>) -> Vec<Diagnostic> {
        let mut written: Vec<Written> = graph
            .tangles
            .iter()
            .map(|members| Written {
                modules: members
                    .iter()
                    .map(|&member| graph.things[member.index()].home)
                    .collect(),
                ties: BTreeMap::new(),
            })
            .collect();
        let tangle_of = |thing: ThingId| graph.tangle_of[thing.index()];
        for usage in &graph.uses {
            let Some(user) = usage.user else { continue };
            let Some(used) = graph.thing_of[usage.item.index()] else {
                continue;
            };
            let Some(tangle) =
                tangle_of(user).filter(|&t| user != used && tangle_of(used) == Some(t))
            else {
                continue;
            };
            let reference = &model.references[usage.reference];
            let written = &mut written[tangle.index()];
            written.modules.insert(reference.from);
            let tie = written.ties.entry((user, used)).or_default();
            tie.add(model, usage.item, reference, reference.from);
        }
        let mut diagnostics = Vec::new();
        for (index, written) in written.into_iter().enumerate() {
            let members = &graph.tangles[index];
            let concerned = members
                .iter()
                .any(|&member| in_scope(&model.tree, scope, graph.things[member.index()].home));
            let modules = written.modules.len();
            if concerned && (modules > 1 || members.len() > HELD_IN_MIND) {
                diagnostics.push(diagnostic(model, graph, members, written));
            }
        }
        diagnostics
    }

    fn diagnostic(
        model: &Model,
        graph: &Graph,
        members: &[ThingId],
        written: Written,
    ) -> Diagnostic {
        let mut names: Vec<String> = members
            .iter()
            .map(|&member| full_name(model, graph, member))
            .collect();
        names.sort();
        let ties = written
            .ties
            .iter()
            .map(|(&(user, used), tie)| {
                let names = (full_name(model, graph, user), full_name(model, graph, used));
                (names, tie)
            })
            .collect();
        let (location, mut notes) = circle_report(model, "knows", "thing", members.len(), ties);
        notes.insert(0, format!("members: {}", listed(&names)));
        if written.modules.len() > 1 {
            let mut modules: Vec<String> = written
                .modules
                .iter()
                .map(|&module| model.tree.display(module))
                .collect();
            modules.sort();
            notes.insert(1, format!("written in: {}", listed(&modules)));
        }
        let count = names.len();
        let message = match written.modules.iter().collect::<Vec<_>>()[..] {
            [only] => format!(
                "{count} things know each other in a circle, all in `{}`",
                model.tree.display(*only)
            ),
            _ => format!(
                "{count} things know each other in a circle, across {}",
                counted(written.modules.len(), "module")
            ),
        };
        let (file, line) = location
            .map(|l| (l.file, l.line))
            .unwrap_or_else(|| (model.files[0].path.clone(), 1));
        emit(
            "ARCH002",
            file,
            line,
            message,
            notes,
            "things that know each other in a circle cannot be learned one at a time — break one tie: move a member, invert a dependency, or merge the modules",
        )
    }
}

/// ARCH003 `field-leak`: code that works on a field of a type it is not part
/// of, where the type otherwise guards its fields.
mod leaks {
    use super::*;

    pub fn check(model: &Model, graph: &Graph, scope: Option<NodeId>) -> Vec<Diagnostic> {
        let mut fields: BTreeMap<ThingId, Vec<ItemId>> = BTreeMap::new();
        for (index, item) in model.items.iter().enumerate() {
            let of_struct = item
                .parent
                .is_some_and(|parent| model.items[parent.index()].kind == ItemKind::Type);
            if item.kind == ItemKind::Field
                && of_struct
                && !item.holds_nothing
            {
                if let Some(thing) = graph.thing_of[index] {
                    fields.entry(thing).or_default().push(ItemId::new(index));
                }
            }
        }
        let mut outside: HashMap<ItemId, Vec<&crate::arch::graph::Use>> = HashMap::new();
        let mut working: HashSet<ThingId> = HashSet::new();
        for usage in &graph.uses {
            let field = &model.items[usage.item.index()];
            let Some(owner) =
                graph.thing_of[usage.item.index()].filter(|_| field.kind == ItemKind::Field)
            else {
                continue;
            };
            let tangle = graph.tangle_of[owner.index()];
            let insider = usage.user.is_some_and(|user| {
                user == owner || (tangle.is_some() && graph.tangle_of[user.index()] == tangle)
            });
            if !insider {
                outside.entry(usage.item).or_default().push(usage);
            } else if usage.user == Some(owner) && works(model, usage) {
                working.insert(owner);
            }
        }
        let mut diagnostics = Vec::new();
        for (thing, fields) in fields {
            let kept = fields
                .iter()
                .any(|field| !model.items[field.index()].may_escape && !outside.contains_key(field));
            if !kept || !working.contains(&thing) {
                continue;
            }
            for &field in &fields {
                let uses: Vec<&crate::arch::graph::Use> = outside
                    .get(&field)
                    .into_iter()
                    .flatten()
                    .copied()
                    .filter(|usage| !usage.copies)
                    .collect();
                if uses.is_empty() {
                    continue;
                }
                let home = graph.things[thing.index()].home;
                let concerned = in_scope(&model.tree, scope, home)
                    || uses.iter().any(|usage| {
                        in_scope(&model.tree, scope, model.references[usage.reference].from)
                    });
                if concerned {
                    let others = others(model, field, &fields, &outside);
                    diagnostics.push(diagnostic(model, graph, thing, field, &uses, others));
                }
            }
        }
        diagnostics
    }

    /// Whether `usage` is by a method with a `self` parameter: one that works
    /// on its type's fields.
    fn works(model: &Model, usage: &crate::arch::graph::Use) -> bool {
        model.references[usage.reference]
            .holder
            .map(|holder| &model.items[holder.index()])
            .is_some_and(|holder| holder.kind == ItemKind::Function && holder.takes_self)
    }

    /// What a report of a leak of `field` says of the other `fields` of its
    /// type: those that are known outside too, and those it keeps.
    fn others(
        model: &Model,
        field: ItemId,
        fields: &[ItemId],
        outside: &HashMap<ItemId, Vec<&crate::arch::graph::Use>>,
    ) -> Vec<String> {
        let (mut known, mut kept) = (Vec::new(), Vec::new());
        for &other in fields.iter().filter(|&&other| other != field) {
            match outside.get(&other) {
                None if !model.items[other.index()].may_escape => {
                    kept.push(bare_field_name(model, other))
                }
                None => {}
                Some(uses) if uses.iter().any(|usage| !usage.copies) => {
                    known.push(bare_field_name(model, other));
                }
                Some(_) => {}
            }
        }
        let mut others = Vec::new();
        if !known.is_empty() {
            others.push(format!("also known outside: {}", listed(&known)));
        }
        if !kept.is_empty() {
            others.push(format!("kept: {}", listed(&kept)));
        }
        others
    }

    /// `items` for `RunQueue::items`.
    fn bare_field_name(model: &Model, field: ItemId) -> String {
        let name = &model.items[field.index()].name;
        name.rsplit("::").next().unwrap_or(name).to_owned()
    }

    fn diagnostic(
        model: &Model,
        graph: &Graph,
        thing: ThingId,
        field: ItemId,
        uses: &[&crate::arch::graph::Use],
        others: Vec<String>,
    ) -> Diagnostic {
        let tree = &model.tree;
        let mut sites: BTreeMap<Location, String> = BTreeMap::new();
        let mut places: BTreeMap<NodeId, BTreeSet<Location>> = BTreeMap::new();
        for usage in uses {
            let reference = &model.references[usage.reference];
            let user = match reference.holder {
                Some(holder) => {
                    let holder = &model.items[holder.index()];
                    format!(
                        "{}::{}",
                        tree.display(holder.owner),
                        without_generics(&holder.name)
                    )
                }
                None => tree.display(reference.from),
            };
            let through = usage.through.map_or(String::new(), |wrapper| {
                let name = without_generics(&model.items[wrapper.index()].name);
                format!(", through `{name}`")
            });
            let at = Location {
                file: model.files[reference.file.index()].path.clone(),
                line: reference.line,
            };
            places.entry(reference.from).or_default().insert(at.clone());
            sites.entry(at).or_insert(format!("`{user}`{through}"));
        }
        let owner = &graph.things[thing.index()];
        let type_name = without_generics(&model.items[owner.item.index()].name);
        let field_name = &model.items[field.index()].name;
        let mut notes: Vec<String> = sites
            .iter()
            .take(HELD_IN_MIND)
            .map(|(at, user)| format!("{}: {user}", clickable(at)))
            .collect();
        if sites.len() > HELD_IN_MIND {
            notes.push(format!(
                "and {}",
                counted(sites.len() - HELD_IN_MIND, "more place")
            ));
        }
        let mut modules: Vec<(usize, String)> = places
            .iter()
            .map(|(&module, places)| (places.len(), tree.display(module)))
            .collect();
        modules.sort_by(|(a, name_a), (b, name_b)| b.cmp(a).then_with(|| name_a.cmp(name_b)));
        let module_count = modules.len();
        if module_count > HELD_IN_MIND {
            let more = modules.split_off(HELD_IN_MIND);
            let count: usize = more.iter().map(|(places, _)| places).sum();
            modules.push((count, format!("in {}", counted(more.len(), "more module"))));
        }
        let spread = modules
            .iter()
            .map(|(count, module)| format!("{count}x {module}"))
            .collect::<Vec<_>>()
            .join(", ");
        notes.extend(others);
        let (file, line) = sites
            .keys()
            .next()
            .map(|l| (l.file.clone(), l.line))
            .unwrap_or_else(|| (model.files[0].path.clone(), 1));
        emit(
            "ARCH003",
            file,
            line,
            format!(
                "`{field_name}` is known outside `{type_name}`: {} in {} ({spread})",
                counted(sites.len(), "place"),
                counted(module_count, "module")
            ),
            notes,
            "why do these places work on this field at all? Fix leaks holistically — give the type methods that do the work and hide the field behind that narrow interface; do not fix each leak one at a time",
        )
    }
}

/// ARCH004 `shallow-module`: shows more functions than a reader holds in
/// mind, at least as many as it hides, and a list that long.
mod shallow {
    use super::*;
    use std::cmp::Reverse;

    /// What a module hides for each function it shows, at break-even.
    const BREAK_EVEN: usize = 1;

    pub fn check(model: &Model, graph: &Graph, scope: Option<NodeId>) -> Vec<Diagnostic> {
        let tree = &model.tree;
        let judged = judged(tree);
        let home = |item: ItemId| {
            graph.thing_of[item.index()].map(|thing| graph.things[thing.index()].home)
        };
        let working = |item: ItemId| {
            let function = &model.items[item.index()];
            function.kind == ItemKind::Function
                && !function.trait_impl
                && !model.wrappers.contains_key(&item)
        };
        let mut total: HashMap<NodeId, usize> = HashMap::new();
        for index in 0..model.items.len() {
            let item = ItemId::new(index);
            if let Some(home) = home(item).filter(|_| working(item)) {
                for module in modules_around(tree, home).filter(|m| judged.contains(m)) {
                    *total.entry(module).or_default() += 1;
                }
            }
        }
        let mut shown: HashMap<NodeId, BTreeSet<ItemId>> = HashMap::new();
        for usage in &graph.uses {
            let Some(at) = home(usage.item).filter(|_| working(usage.item)) else {
                continue;
            };
            let reference = &model.references[usage.reference];
            let user = usage
                .user
                .map_or(reference.from, |user| graph.things[user.index()].home);
            for module in modules_around(tree, at) {
                if within(tree, user, module) {
                    break;
                }
                if judged.contains(&module) {
                    shown.entry(module).or_default().insert(usage.item);
                }
            }
        }
        let known = types_known(model, graph);
        let mut diagnostics = Vec::new();
        for module in judged {
            let total = total.get(&module).copied().unwrap_or(0);
            let Some(shown) = shown.get(&module) else {
                continue;
            };
            let hidden = total.saturating_sub(shown.len());
            let (notes, _) = too_long(&lists(model, graph, &known, module, shown));
            let shallow = shown.len() > HELD_IN_MIND
                && !notes.is_empty()
                && hidden <= shown.len() * BREAK_EVEN;
            if shallow && in_scope(tree, scope, module) {
                let name = tree.display(module);
                let (file, line) = module_location(model, module)
                    .map(|l| (l.file, l.line))
                    .unwrap_or_else(|| (model.files[0].path.clone(), 1));
                diagnostics.push(emit(
                    "ARCH004",
                    file,
                    line,
                    format!(
                        "`{name}` is shallow: it shows {} of its {}",
                        shown.len(),
                        counted(total, "function")
                    ),
                    notes,
                    "make the module deep: move functionality behind the interface or split it, so it hides more than it shows",
                ));
            }
        }
        diagnostics
    }

    /// The types each free function knows: those whose items its code uses.
    fn types_known(model: &Model, graph: &Graph) -> HashMap<ThingId, BTreeSet<ThingId>> {
        let kind = |thing: ThingId| model.items[graph.things[thing.index()].item.index()].kind;
        let mut known: HashMap<ThingId, BTreeSet<ThingId>> = HashMap::new();
        for usage in &graph.uses {
            if let (Some(user), Some(used)) = (usage.user, graph.thing_of[usage.item.index()]) {
                if kind(user) == ItemKind::Function && kind(used) == ItemKind::Type {
                    known.entry(user).or_default().insert(used);
                }
            }
        }
        known
    }

    /// The lists a reader learns what `module` shows by, one at a time: each
    /// thing it shows, by name, with the names of its functions there, widest
    /// first.
    fn lists(
        model: &Model,
        graph: &Graph,
        known: &HashMap<ThingId, BTreeSet<ThingId>>,
        module: NodeId,
        shown: &BTreeSet<ItemId>,
    ) -> Vec<(String, Vec<String>)> {
        let name = |item: ItemId| without_generics(&model.items[item.index()].name);
        let of_module = |ty: &ThingId| within(&model.tree, graph.things[ty.index()].home, module);
        let mut lists: BTreeMap<ThingId, Vec<String>> = BTreeMap::new();
        for &function in shown {
            let Some(thing) = graph.thing_of[function.index()] else {
                continue;
            };
            let mut on = vec![thing];
            if graph.things[thing.index()].item == function {
                let types = known.get(&thing).into_iter().flatten();
                let types: Vec<ThingId> = types.filter(|ty| of_module(ty)).copied().collect();
                if !types.is_empty() {
                    on = types;
                }
            }
            for list in on {
                lists.entry(list).or_default().push(name(function));
            }
        }
        let mut lists: Vec<(String, Vec<String>)> = lists
            .into_iter()
            .map(|(thing, mut functions)| {
                functions.sort();
                (name(graph.things[thing.index()].item), functions)
            })
            .collect();
        lists.sort();
        lists.sort_by_key(|(_, functions)| Reverse(functions.len()));
        lists
    }

    /// A note for each of `lists` longer than a reader holds in mind.
    fn too_long(lists: &[(String, Vec<String>)]) -> (Vec<String>, Vec<(String, usize)>) {
        let (mut notes, mut long) = (Vec::new(), Vec::new());
        if lists.len() > HELD_IN_MIND {
            let names: Vec<String> = lists.iter().map(|(thing, _)| thing.clone()).collect();
            let count = counted(lists.len(), "thing");
            notes.push(format!("shows {count}: {}", listed(&names)));
            long.push(("things".to_owned(), lists.len()));
        }
        for (thing, functions) in lists {
            if functions.len() > HELD_IN_MIND {
                let count = counted(functions.len(), "function");
                notes.push(format!("`{thing}` shows {count}: {}", listed(functions)));
                long.push((thing.clone(), functions.len()));
            }
        }
        (notes, long)
    }

    /// Every crate, and every non-test module with child modules.
    fn judged(tree: &Tree) -> BTreeSet<NodeId> {
        let mut parents = BTreeSet::new();
        for id in tree.ids() {
            if let Some(parent) = tree.parent(id).filter(|_| !tree.is_test(id)) {
                parents.insert(parent);
            }
        }
        tree.ids()
            .filter(|&id| {
                !tree.is_test(id)
                    && match tree.node(id).kind {
                        NodeKind::Package => true,
                        NodeKind::Module => parents.contains(&id),
                        NodeKind::Workspace => false,
                    }
            })
            .collect()
    }

    /// `node`, then the modules around it, up to its crate.
    fn modules_around(tree: &Tree, node: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        let package = tree.package_of(node);
        tree.ancestors(node).take_while(move |&a| {
            tree.package_of(a) == package && tree.node(a).kind != NodeKind::Workspace
        })
    }

    /// Whether `node` is in `module`'s subtree, its crate's code and not
    /// another crate's.
    fn within(tree: &Tree, node: NodeId, module: NodeId) -> bool {
        tree.is_within(node, module) && tree.package_of(node) == tree.package_of(module)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_circle_drawn_is_the_shortest_through_the_first_tie_of_the_cheapest() {
        let tie = |user: &str, used: &str| ((user.to_owned(), used.to_owned()), ());
        let ring = [tie("a", "b"), tie("b", "c"), tie("c", "a")];
        assert_eq!(shortest_circle(&ring), [0, 1, 2]);
        let chord = [tie("a", "b"), tie("b", "c"), tie("c", "a"), tie("b", "a")];
        assert_eq!(shortest_circle(&chord), [0, 3]);
        let two_ways = [
            tie("a", "b"),
            tie("b", "d"),
            tie("b", "c"),
            tie("c", "a"),
            tie("d", "a"),
        ];
        assert_eq!(shortest_circle(&two_ways), [0, 1, 4]);
    }

    #[test]
    fn names_under_one_name_are_written_once() {
        let names = |names: &[&str]| -> Vec<String> { names.iter().map(|&n| n.into()).collect() };
        assert_eq!(grouped(&names(&["LIMIT"])), "LIMIT");
        assert_eq!(grouped(&names(&["Stream::new"])), "Stream::new");
        assert_eq!(
            grouped(&names(&["Stream", "LIMIT", "Stream::new", "Stream::Kind::Ready"])),
            "Stream::{self, new, Kind::Ready}, LIMIT"
        );
    }
}
