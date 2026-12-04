//! Shared reporting helpers for the architecture lints, ported from
//! deslop-please (deterministic-machines/deslop-please, MIT): the
//! `Diagnostic` emitter, list and count formatting, name display, and site
//! lookup. A leaf module: it knows the model and the graph, but no lint
//! knows it back, so it is in no circle.

use super::graph::{Graph, ThingId};
use super::model::{ItemId, Model, NodeId, Tree};
use crate::Diagnostic;

/// What a reader can hold in mind at once: seven (Miller, "The Magical Number
/// Seven, Plus or Minus Two", 1956). The members of a tangle cannot be learned
/// one at a time, so a tangle of more than seven is too much anywhere; an
/// interface of up to seven things, each with up to seven functions, is small
/// enough to need no justification.
pub(crate) const HELD_IN_MIND: usize = 7;

pub(crate) fn emit(
    rule: &str,
    file: String,
    line: usize,
    message: String,
    notes: Vec<String>,
    remediation: &str,
) -> Diagnostic {
    let help = if notes.is_empty() {
        remediation.to_owned()
    } else {
        format!("{remediation} — {}", notes.join("; "))
    };
    Diagnostic {
        file,
        line,
        rule: rule.to_owned(),
        message,
        help,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Location {
    pub(crate) file: String,
    pub(crate) line: usize,
}

pub(crate) fn clickable(location: &Location) -> String {
    format!("{}:{}:1", location.file, location.line)
}

pub(crate) fn in_scope(tree: &Tree, scope: Option<NodeId>, node: NodeId) -> bool {
    scope.is_none_or(|scope| tree.is_within(node, scope))
}

/// `my_crate::kinds::Ready`: where a thing is defined, and its name there.
pub(crate) fn full_name(model: &Model, graph: &Graph, thing: ThingId) -> String {
    let thing = &graph.things[thing.index()];
    let name = without_generics(&model.items[thing.item.index()].name);
    format!("{}::{name}", model.tree.display(thing.home))
}

/// `a, b, c, +2 more`: at most [`HELD_IN_MIND`] of `names`.
pub(crate) fn listed(names: &[String]) -> String {
    let shown = names
        .iter()
        .take(HELD_IN_MIND)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    match names.len().checked_sub(HELD_IN_MIND) {
        Some(more) if more > 0 => format!("{shown}, +{more} more"),
        _ => shown,
    }
}

/// `1 module`, `2 modules`.
pub(crate) fn counted(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// `<Ready as Display>`: a name with generic arguments left out.
pub(crate) fn without_generics(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut depth = 0;
    for c in name.chars() {
        match c {
            '<' if depth > 0 || out.ends_with(|c: char| c.is_alphanumeric() || c == '_') => {
                depth += 1
            }
            '>' if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            _ => out.push(c),
        }
    }
    out
}

/// The first line of `module`'s primary non-test file, if it has one.
pub(crate) fn module_location(model: &Model, module: NodeId) -> Option<Location> {
    model
        .files
        .iter()
        .filter(|file| !file.test && file.module == module)
        .min_by_key(|file| {
            let path = file.path.as_str();
            let entry = path == "src/lib.rs" || path.ends_with("/src/lib.rs");
            let rank = if entry {
                0
            } else if path.ends_with("/mod.rs") || path.ends_with("src/main.rs") {
                1
            } else {
                2
            };
            (rank, path)
        })
        .map(|file| Location {
            file: file.path.clone(),
            line: 1,
        })
}

/// An item's definition site, for diagnostics anchored to a declaration.
pub(crate) fn item_site(model: &Model, item: ItemId) -> (String, usize) {
    let it = &model.items[item.index()];
    let file = it
        .file
        .map(|f| model.files[f.index()].path.clone())
        .unwrap_or_else(|| model.files[0].path.clone());
    (file, it.line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_without_its_generic_arguments() {
        assert_eq!(
            without_generics("<Vec<T> as From<(A, B)>>::from"),
            "<Vec as From>::from"
        );
        assert_eq!(without_generics("Ready::new"), "Ready::new");
    }
}
