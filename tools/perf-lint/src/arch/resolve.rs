//! Workspace resolver: turns each file's [`FileSummary`] into the complete
//! architectural [`Model`]. Adapted from deslop-please's language-agnostic
//! resolver (deterministic-machines/deslop-please, MIT), Rust-only.
//!
//! Passes, in order:
//! 1. module tree, files and items, the per-module symbol tables and `impl`
//!    binding,
//! 2. import resolution and reference resolution with per-function local
//!    type propagation,
//! 3. forwarder and accessor detection, then conservative escape marking for
//!    fields syntax cannot prove are kept inside their type.

use super::model::{File, FileId, Item, ItemId, ItemKind, Model, NodeId, NodeKind, Reference, Tree, Wrapper};
use super::summary::*;

/// Build the model from each discovered file's summary.
pub fn build_model(summaries: &[FileSummary]) -> Model {
    Resolver::new().build(summaries)
}

/// A module named like a test directory: `tests`, `test`, `…_tests`,
/// `test_…`, as deslop-please marks them.
fn is_test_module(name: &str) -> bool {
    name == "tests" || name == "test" || name.ends_with("_tests") || name.starts_with("test_")
}

struct FileCtx {
    entry: File,
    /// `LocalDeclId` to `ItemId` for this file.
    decls: Vec<Option<ItemId>>,
    /// `LocalModId` to `NodeId` for this file's inline modules.
    inline: Vec<NodeId>,
}

struct UnresolvedMember {
    from: NodeId,
    holder_type: Option<ItemId>,
    member: String,
    is_call: bool,
}

enum Target {
    Module(NodeId),
    Item(ItemId),
}

pub(crate) struct Resolver {
    tree: Tree,
    files: Vec<FileCtx>,
    items: Vec<Item>,
    references: Vec<Reference>,
    accesses: Vec<AccessMode>,
    wrappers: std::collections::HashMap<ItemId, Wrapper>,
    /// The module item of every package and module node.
    module_items: std::collections::HashMap<NodeId, ItemId>,
    /// Every item declared directly in a module (exported or not), by bare name.
    module_decls: std::collections::HashMap<NodeId, std::collections::HashMap<String, ItemId>>,
    /// Names a module imports or re-exports, by the name code uses for them.
    module_imports: std::collections::HashMap<NodeId, std::collections::HashMap<String, ItemId>>,
    /// Namespace imports: alias to the imported module.
    module_namespaces: std::collections::HashMap<NodeId, std::collections::HashMap<String, NodeId>>,
    /// Glob imports: modules whose exports are bound in a module's scope.
    module_globs: std::collections::HashMap<NodeId, Vec<NodeId>>,
    /// Fields of a type (or variant), by name.
    type_fields: std::collections::HashMap<ItemId, std::collections::HashMap<String, ItemId>>,
    /// Variants of an enum, by name.
    type_variants: std::collections::HashMap<ItemId, std::collections::HashMap<String, ItemId>>,
    /// Methods and associated items of a type, by name.
    type_methods: std::collections::HashMap<ItemId, std::collections::HashMap<String, ItemId>>,
    /// A field's declared type, resolved to the workspace type it holds.
    field_types: std::collections::HashMap<ItemId, ItemId>,
    /// A field's declared type as written, for accessor signature checks.
    field_type_exprs: std::collections::HashMap<ItemId, TypeExpr>,
    /// Type aliases resolved to their target workspace type (`type A = B`).
    type_aliases: std::collections::HashMap<ItemId, ItemId>,
    /// `Self` type for items written inside an `impl` block.
    self_types: std::collections::HashMap<ItemId, ItemId>,
    /// A function's return type, resolved to the workspace type it holds.
    return_types: std::collections::HashMap<ItemId, ItemId>,
    test_items: std::collections::HashSet<ItemId>,
    /// Package name (as code writes it) to package node.
    package_names: std::collections::HashMap<String, NodeId>,
    unresolved_members: Vec<UnresolvedMember>,
}

impl Resolver {
    fn new() -> Resolver {
        Resolver {
            tree: Tree::new(),
            files: Vec::new(),
            items: Vec::new(),
            references: Vec::new(),
            accesses: Vec::new(),
            wrappers: std::collections::HashMap::new(),
            module_items: std::collections::HashMap::new(),
            module_decls: std::collections::HashMap::new(),
            module_imports: std::collections::HashMap::new(),
            module_namespaces: std::collections::HashMap::new(),
            module_globs: std::collections::HashMap::new(),
            type_fields: std::collections::HashMap::new(),
            type_variants: std::collections::HashMap::new(),
            type_methods: std::collections::HashMap::new(),
            field_types: std::collections::HashMap::new(),
            field_type_exprs: std::collections::HashMap::new(),
            type_aliases: std::collections::HashMap::new(),
            self_types: std::collections::HashMap::new(),
            return_types: std::collections::HashMap::new(),
            test_items: std::collections::HashSet::new(),
            package_names: std::collections::HashMap::new(),
            unresolved_members: Vec::new(),
        }
    }

    /// Run every pass and hand the assembled [`Model`] out: the passes are
    /// the resolver's own methods working on its own fields.
    fn build(mut self, summaries: &[FileSummary]) -> Model {
        self.add_files(summaries);
        self.mark_test_only_modules();
        self.add_declarations(summaries);
        self.resolve_imports(summaries);
        self.bind_types(summaries);
        self.resolve_references(summaries);
        self.detect_wrappers(summaries);
        self.mark_escaping_fields(summaries);
        Model {
            tree: self.tree,
            files: self
                .files
                .into_iter()
                .map(|context| context.entry)
                .collect(),
            items: self.items,
            references: self.references,
            wrappers: self.wrappers,
        }
    }

    fn scope_of(&self, file: usize, scope: &ModuleScope) -> NodeId {
        match scope {
            ModuleScope::FileRoot => self.files[file].entry.module,
            ModuleScope::Inline(local) => self.files[file].inline[local.0 as usize],
        }
    }

    // ------------------------------------------------------------ pass 1: tree + items

    fn add_files(&mut self, files: &[FileSummary]) {
        for info in files {
            let package = self
                .tree
                .child(self.tree.root(), NodeKind::Package, &info.package);
            let mut module = package;
            for name in &info.module_path {
                module = self.tree.child(module, NodeKind::Module, name);
            }
            self.files.push(FileCtx {
                entry: File {
                    path: info.label.clone(),
                    module,
                    test: info.is_test,
                    lines: info.lines,
                },
                decls: Vec::new(),
                inline: Vec::new(),
            });
        }
    }

    /// Modules whose every file is a test file are test code too, like the
    /// `tests/` trees they come from; a module mixing both stays normal
    /// code. Modules named like test directories (`tests`, `test`, `…`)
    /// count as test code wherever they are, as deslop-please marks them.
    fn mark_test_only_modules(&mut self) {
        let mut all_test: std::collections::HashMap<NodeId, bool> =
            std::collections::HashMap::new();
        for context in &self.files {
            let entry = all_test.entry(context.entry.module).or_insert(true);
            *entry &= context.entry.test;
        }
        for (module, all_test) in all_test {
            if all_test && self.tree.node(module).kind == NodeKind::Module {
                self.tree.node_mut(module).test = true;
            }
        }
        let ids: Vec<NodeId> = self.tree.ids().collect();
        for id in ids {
            let node = self.tree.node(id);
            if node.kind == NodeKind::Module && is_test_module(&node.name) {
                self.tree.node_mut(id).test = true;
            }
        }
    }

    fn module_item(&mut self, module: NodeId) -> ItemId {
        if let Some(&item) = self.module_items.get(&module) {
            return item;
        }
        let node = self.tree.node(module);
        let item = Item {
            name: node.name.clone(),
            owner: node.parent.unwrap_or(module),
            module: Some(module),
            file: None,
            line: 1,
            kind: ItemKind::Module,
            parent: None,
            exported: false,
            trait_impl: false,
            takes_self: false,
            holds_nothing: false,
            may_escape: false,
        };
        self.items.push(item);
        let id = ItemId::new(self.items.len() - 1);
        self.module_items.insert(module, id);
        id
    }

    fn add_declarations(&mut self, summaries: &[FileSummary]) {
        for (index, summary) in summaries.iter().enumerate() {
            // Inline module nodes for this file. A nested inline module's
            // parent is found in the nodes already registered here, which
            // come in pre-order: parents before their children.
            let mut inline: Vec<NodeId> = Vec::new();
            for module in &summary.inline_modules {
                let parent = match &module.parent {
                    ModuleScope::FileRoot => self.files[index].entry.module,
                    ModuleScope::Inline(local) => inline[local.0 as usize],
                };
                let node = self.tree.child(parent, NodeKind::Module, &module.name);
                if module.is_test {
                    self.tree.node_mut(node).test = true;
                }
                self.module_item(node);
                inline.push(node);
            }
            // Decls inside inline modules find their scope here, so register
            // the inline nodes before walking the declarations.
            self.files[index].inline = inline;
            let mut decls: Vec<Option<ItemId>> = vec![None; summary.decls.len()];
            for decl in &summary.decls {
                let module = self.scope_of(index, &decl.scope);
                let item = Item {
                    name: decl.name.clone(),
                    owner: module,
                    module: None,
                    file: Some(FileId::new(index)),
                    line: decl.line,
                    kind: decl.kind,
                    // `impl` targets are bound in pass 3; a trait's members
                    // hang on the trait type directly.
                    parent: decl
                        .parent_decl
                        .and_then(|parent| decls.get(parent.0 as usize).copied().flatten()),
                    exported: decl.is_exported,
                    trait_impl: false,
                    takes_self: decl.takes_self,
                    holds_nothing: decl.holds_nothing,
                    may_escape: false,
                };
                self.items.push(item);
                let id = ItemId::new(self.items.len() - 1);
                decls[decl.local_id.0 as usize] = Some(id);
                if decl.is_test {
                    self.test_items.insert(id);
                }
                match decl.kind {
                    // A type, function, constant, or module at the module's
                    // top level is found by its bare name.
                    ItemKind::Type | ItemKind::Function | ItemKind::Constant
                        if decl.parent_decl.is_none() =>
                    {
                        self.module_decls
                            .entry(module)
                            .or_default()
                            .insert(decl.name.clone(), id);
                    }
                    ItemKind::Field => {
                        if let Some(parent) = decl
                            .parent_decl
                            .and_then(|p| decls.get(p.0 as usize).copied().flatten())
                        {
                            let bare = bare_name(&decl.name);
                            self.type_fields
                                .entry(parent)
                                .or_default()
                                .insert(bare.to_owned(), id);
                        }
                    }
                    ItemKind::Variant => {
                        if let Some(parent) = decl
                            .parent_decl
                            .and_then(|p| decls.get(p.0 as usize).copied().flatten())
                        {
                            let bare = bare_name(&decl.name);
                            self.type_variants
                                .entry(parent)
                                .or_default()
                                .insert(bare.to_owned(), id);
                        }
                    }
                    _ => {}
                }
                if let Some(ty) = &decl.type_annotation {
                    self.field_type_exprs.insert(id, ty.clone());
                }
            }
            self.files[index].decls = decls;
        }
    }

    // ------------------------------------------------------------ pass 2: imports

    fn resolve_imports(&mut self, summaries: &[FileSummary]) {
        for (index, summary) in summaries.iter().enumerate() {
            for import in &summary.imports {
                let module = self.scope_of(index, &import.scope);
                let segments = &import.path_segments;
                if segments.is_empty() {
                    continue;
                }
                match &import.kind {
                    ImportKind::Glob => {
                        let Some(node) = self.resolve_module_path(module, segments) else {
                            continue;
                        };
                        self.module_globs.entry(module).or_default().push(node);
                    }
                    ImportKind::Namespace { alias } => {
                        if let Some(node) = self.resolve_module_path(module, segments) {
                            self.module_namespaces
                                .entry(module)
                                .or_default()
                                .insert(alias.clone(), node);
                            continue;
                        }
                        // `use crate::kinds::Stream` — the last segment names
                        // an item, not a module.
                        let Some(item) = self.resolve_path(module, segments) else {
                            continue;
                        };
                        self.module_imports
                            .entry(module)
                            .or_default()
                            .insert(alias.clone(), item);
                    }
                    ImportKind::Named { name, alias } => {
                        let bound = alias.clone().unwrap_or_else(|| name.clone());
                        // A `use crate::kinds` may name a module; a
                        // `use crate::kinds::Stream` names an item.
                        if let Some(node) = self.resolve_module_path(module, segments) {
                            self.module_namespaces
                                .entry(module)
                                .or_default()
                                .insert(bound, node);
                            continue;
                        }
                        let Some(item) = self.resolve_path(module, segments) else {
                            continue;
                        };
                        self.module_imports
                            .entry(module)
                            .or_default()
                            .insert(bound, item);
                    }
                }
            }
        }
    }

    /// Resolve `crate::a::b`, `super::a`, `self::a`, a sibling crate, or a
    /// relative child module to a node of the workspace tree.
    fn resolve_module_path(&self, from_module: NodeId, segments: &[String]) -> Option<NodeId> {
        let mut segments = segments.iter();
        let first = segments.next()?;
        let mut current = match first.as_str() {
            "crate" => self.package_root(from_module),
            "self" => from_module,
            "super" => self
                .tree
                .parent(from_module)
                .filter(|&parent| self.tree.node(parent).kind != NodeKind::Workspace)?,
            name => {
                if let Some(&package) = self.package_names.get(name) {
                    package
                } else {
                    let mut found = self.tree.find_child_by_name(from_module, name);
                    if found.is_none() {
                        found = self
                            .tree
                            .ancestors(from_module)
                            .skip(1)
                            .find_map(|ancestor| {
                                let node = self.tree.find_child_by_name(ancestor, name);
                                node.filter(|_| self.tree.node(ancestor).kind != NodeKind::Workspace)
                            });
                    }
                    found?
                }
            }
        };
        for segment in segments {
            match segment.as_str() {
                "self" => {}
                "crate" => current = self.package_root(current),
                "super" => {
                    current = self
                        .tree
                        .parent(current)
                        .filter(|&parent| self.tree.node(parent).kind != NodeKind::Workspace)?;
                }
                name => current = self.tree.find_child_by_name(current, name)?,
            }
        }
        Some(current)
    }

    // ------------------------------------------------------------ pass 3: bind types

    fn bind_types(&mut self, summaries: &[FileSummary]) {
        for (index, summary) in summaries.iter().enumerate() {
            for decl in &summary.decls {
                let Some(item) = self.files[index].decls[decl.local_id.0 as usize] else {
                    continue;
                };
                let module = self.scope_of(index, &decl.scope);
                match decl.kind {
                    ItemKind::Impl => {
                        let Some(target) = decl
                            .impl_target
                            .as_ref()
                            .and_then(|ty| self.resolve_type_expr(module, ty))
                        else {
                            continue;
                        };
                        if self.items[target.index()].kind != ItemKind::Type {
                            continue;
                        }
                        let target = self.resolve_alias(target);
                        self.self_types.insert(item, target);
                        self.items[item.index()].parent = Some(target);
                    }
                    ItemKind::Function | ItemKind::Constant => {
                        let Some(parent_decl) = decl.parent_decl else {
                            continue;
                        };
                        let Some(parent_item) = self.files[index].decls[parent_decl.0 as usize]
                        else {
                            continue;
                        };
                        let parent_kind = self.items[parent_item.index()].kind;
                        let trait_member = matches!(decl.kind, ItemKind::Function)
                            && matches!(
                                summary.decls[parent_decl.0 as usize].kind,
                                ItemKind::Impl
                            )
                            && summary.decls[parent_decl.0 as usize]
                                .impl_trait
                                .is_some();
                        if trait_member {
                            self.items[item.index()].trait_impl = true;
                        }
                        let ty = match parent_kind {
                            // A trait's members hang on the trait type.
                            ItemKind::Type => Some(parent_item),
                            // An impl's members hang on the impl's target.
                            ItemKind::Impl => self.self_types.get(&parent_item).copied(),
                            _ => None,
                        };
                        let Some(ty) = ty else {
                            continue;
                        };
                        self.items[item.index()].parent = Some(ty);
                        if decl.kind == ItemKind::Function && decl.takes_self {
                            self.self_types.entry(item).or_insert(ty);
                        }
                        let bare = bare_name(&decl.name);
                        let members = self.type_methods.entry(ty).or_default();
                        // An inherent method wins over a trait's of the same name.
                        if !trait_member || !members.contains_key(bare) {
                            members.insert(bare.to_owned(), item);
                        }
                    }
                    ItemKind::Type => {
                        // `type A = B` aliases: resolve to the target type so
                        // every later use of `A` expands.
                        if decl.parent_decl.is_none() {
                            if let Some(annotation) = &decl.type_annotation {
                                if let Some(target) = self.resolve_type_expr(module, annotation) {
                                    self.type_aliases.insert(item, target);
                                }
                            }
                        } else {
                            // An associated type of an impl hangs on its target.
                            let Some(parent_decl) = decl.parent_decl else {
                                continue;
                            };
                            let Some(parent_item) =
                                self.files[index].decls[parent_decl.0 as usize]
                            else {
                                continue;
                            };
                            let ty = match self.items[parent_item.index()].kind {
                                ItemKind::Type => Some(parent_item),
                                ItemKind::Impl => self.self_types.get(&parent_item).copied(),
                                _ => None,
                            };
                            if let Some(ty) = ty {
                                self.items[item.index()].parent = Some(ty);
                            }
                        }
                    }
                    ItemKind::Field => {
                        if let Some(annotation) = &decl.type_annotation {
                            if let Some(ty) = self.resolve_type_expr(module, annotation) {
                                self.field_types.insert(item, ty);
                            }
                        }
                    }
                    _ => {}
                }
                if decl.kind == ItemKind::Function {
                    if let Some(signature) = &decl.signature {
                        let self_type = self.enclosing_type(item);
                        if let Some(return_type) = &signature.return_type {
                            if let Some(ty) =
                                self.resolve_type_expr_with_self(module, return_type, self_type)
                            {
                                self.return_types.insert(item, ty);
                            }
                        }
                    }
                }
            }
        }
    }

    fn enclosing_type(&self, mut item: ItemId) -> Option<ItemId> {
        for _ in 0..16 {
            let entry = &self.items[item.index()];
            if entry.kind == ItemKind::Type {
                return Some(item);
            }
            item = entry.parent?;
        }
        None
    }

    fn resolve_type_expr(&self, module: NodeId, ty: &TypeExpr) -> Option<ItemId> {
        self.resolve_type_expr_with_self(module, ty, None)
    }

    fn resolve_alias(&self, mut item: ItemId) -> ItemId {
        for _ in 0..32 {
            match self.type_aliases.get(&item) {
                Some(&target) => item = target,
                None => return item,
            }
        }
        item
    }

    fn resolve_type_expr_with_self(
        &self,
        module: NodeId,
        ty: &TypeExpr,
        self_type: Option<ItemId>,
    ) -> Option<ItemId> {
        if ty.path.is_empty() {
            return None;
        }
        if ty.path.len() == 1 && ty.path[0] == "Self" {
            return self_type;
        }
        let item = self.resolve_path(module, &ty.path)?;
        let item = self.resolve_alias(item);
        if self.items[item.index()].kind == ItemKind::Type {
            Some(item)
        } else {
            None
        }
    }

    /// Resolve a path of segments to an item: through a module's own
    /// declarations and imports, its child modules, and its globs.
    pub(crate) fn resolve_path(&self, module: NodeId, segments: &[String]) -> Option<ItemId> {
        let (first, rest) = segments.split_first()?;
        let mut target = self.lookup_name(module, first)?;
        let mut item = match target {
            Target::Module(_) => None,
            Target::Item(item) => Some(item),
        };
        for segment in rest {
            match item {
                None => {
                    let Target::Module(node) = target else {
                        return None;
                    };
                    let relative = match segment.as_str() {
                        "super" => self.tree.parent(node).map(Target::Module),
                        "self" => Some(Target::Module(node)),
                        "crate" => Some(Target::Module(self.package_root(node))),
                        _ => None,
                    };
                    if let Some(next) = relative {
                        target = next;
                        continue;
                    }
                    match self.lookup_direct(node, segment)? {
                        Target::Module(next) => {
                            target = Target::Module(next);
                            item = None;
                        }
                        Target::Item(next) => item = Some(next),
                    }
                }
                Some(current) => item = Some(self.member_any(current, segment)?),
            }
        }
        match item {
            Some(item) => Some(item),
            None => match target {
                Target::Module(node) => self.module_items.get(&node).copied(),
                Target::Item(_) => None,
            },
        }
    }

    /// A member of an item: a method, associated constant, variant, or field.
    fn member_any(&self, item: ItemId, name: &str) -> Option<ItemId> {
        if let Some(&member) = self
            .type_methods
            .get(&item)
            .and_then(|members| members.get(name))
        {
            return Some(member);
        }
        if let Some(&member) = self
            .type_variants
            .get(&item)
            .and_then(|members| members.get(name))
        {
            return Some(member);
        }
        if let Some(&member) = self
            .type_fields
            .get(&item)
            .and_then(|members| members.get(name))
        {
            return Some(member);
        }
        // A module's own items (a module item resolves through its tree node).
        let module = self.items[item.index()].module?;
        match self.lookup_direct(module, name)? {
            Target::Item(item) => Some(item),
            Target::Module(node) => self.module_items.get(&node).copied(),
        }
    }

    /// Look up a single name as code written in `module` sees it.
    fn lookup_name(&self, module: NodeId, name: &str) -> Option<Target> {
        match name {
            "crate" => return Some(Target::Module(self.package_root(module))),
            "self" => return Some(Target::Module(module)),
            "super" => return self.tree.parent(module).map(Target::Module),
            _ => {}
        }
        // Rust resolves names lexically: the module, then its ancestors.
        for ancestor in self.tree.ancestors(module) {
            if self.tree.node(ancestor).kind == NodeKind::Workspace {
                break;
            }
            if let Some(target) = self.lookup_direct(ancestor, name) {
                return Some(target);
            }
        }
        if let Some(&node) = self.package_names.get(name) {
            return Some(Target::Module(node));
        }
        None
    }

    /// Look up a name in one module only, without walking its ancestors.
    fn lookup_direct(&self, module: NodeId, name: &str) -> Option<Target> {
        if let Some(&node) = self
            .module_namespaces
            .get(&module)
            .and_then(|names| names.get(name))
        {
            return Some(Target::Module(node));
        }
        if let Some(&item) = self
            .module_decls
            .get(&module)
            .and_then(|decls| decls.get(name))
        {
            return Some(Target::Item(item));
        }
        if let Some(&item) = self
            .module_imports
            .get(&module)
            .and_then(|imports| imports.get(name))
        {
            return Some(Target::Item(item));
        }
        if let Some(node) = self.tree.find_child_by_name(module, name) {
            return Some(Target::Module(node));
        }
        for glob in self.module_globs.get(&module).map(Vec::as_slice).unwrap_or(&[]) {
            if let Some(&item) = self
                .module_decls
                .get(glob)
                .and_then(|decls| decls.get(name))
                .or_else(|| {
                    self.module_imports
                        .get(glob)
                        .and_then(|imports| imports.get(name))
                })
            {
                return Some(Target::Item(item));
            }
        }
        None
    }

    fn package_root(&self, module: NodeId) -> NodeId {
        self.tree
            .package_of(module)
            .unwrap_or_else(|| self.tree.root())
    }

    // ------------------------------------------------------------ pass 4: references

    fn resolve_references(&mut self, summaries: &[FileSummary]) {
        // Package names for sibling-crate imports.
        for id in self.tree.ids() {
            if self.tree.node(id).kind == NodeKind::Package {
                let name = self.tree.node(id).name.clone();
                self.package_names.insert(name, id);
            }
        }
        for (index, summary) in summaries.iter().enumerate() {
            let mut envs: std::collections::HashMap<ItemId, TypeEnv> =
                std::collections::HashMap::new();
            for raw in &summary.refs {
                let from = self.scope_of(index, &raw.scope);
                let holder = raw
                    .holder
                    .and_then(|local| self.files[index].decls.get(local.0 as usize).copied().flatten());
                let env = match holder {
                    Some(holder) => envs
                        .entry(holder)
                        .or_insert_with(|| {
                            let decl = &summary.decls[raw.holder.expect("holder").0 as usize];
                            self.local_env(index, decl, holder)
                        })
                        .clone(),
                    None => TypeEnv::new(),
                };
                let test = raw.is_test
                    || self.files[index].entry.test
                    || self.tree.is_test(from)
                    || holder.is_some_and(|holder| self.test_items.contains(&holder));
                let Some((item, copies)) = self.resolve_raw_ref(raw, from, &env) else {
                    let mut unresolved: Option<UnresolvedMember> = None;
                    if let RawRefKind::MemberAccess {
                        receiver,
                        member,
                        is_call,
                    } = &raw.kind
                    {
                        if *receiver != ReceiverExpr::SelfValue
                            && (*is_call || !matches!(receiver, ReceiverExpr::Path(_)))
                            && !test
                        {
                            let holder_type = holder.and_then(|h| self.enclosing_type(h));
                            unresolved = Some(UnresolvedMember {
                                from,
                                holder_type,
                                member: member.clone(),
                                is_call: *is_call,
                            });
                        }
                    }
                    if let Some(member) = unresolved {
                        self.unresolved_members.push(member);
                    }
                    continue;
                };
                self.references.push(Reference {
                    file: FileId::new(index),
                    line: raw.line,
                    from,
                    holder,
                    item,
                    copies,
                    test,
                });
                self.accesses.push(raw.access);
            }
        }
    }

    fn resolve_raw_ref(
        &self,
        raw: &RawRef,
        module: NodeId,
        env: &TypeEnv,
    ) -> Option<(ItemId, bool)> {
        match &raw.kind {
            RawRefKind::Path(segments) => {
                let first = segments.first()?;
                if segments.len() == 1 {
                    if first == "Self" {
                        return env.get("self").copied().map(|item| (item, false));
                    }
                    if first == "self" || env.contains_key(first) {
                        return None;
                    }
                }
                let item = self.resolve_path_in_env(module, env, segments)?;
                Some((item, self.field_copies(item, raw.access)))
            }
            RawRefKind::MemberAccess {
                receiver,
                member,
                is_call,
            } => {
                let receiver = self.eval_receiver(module, env, receiver)?;
                let item = match receiver {
                    ReceiverTarget::Module(node) => self.module_member(node, member)?,
                    ReceiverTarget::Type(ty) => {
                        self.member_of_type(ty, member, *is_call)?
                    }
                };
                Some((item, self.field_copies(item, raw.access)))
            }
            RawRefKind::StructField { type_path, field } => {
                let ty = self.type_from_path(module, env, type_path)?;
                let ty = self.resolve_alias(ty);
                let field = self.type_fields.get(&ty)?.get(field)?;
                Some((*field, self.field_copies(*field, raw.access)))
            }
        }
    }

    /// Whether this reference only copies what it names. The reference site's
    /// syntax says how the field is used; the field's declared type says
    /// whether that use can reach past its value.
    fn field_copies(&self, field: ItemId, access: AccessMode) -> bool {
        if self.items[field.index()].kind != ItemKind::Field {
            return false;
        }
        match access {
            AccessMode::CopyOrRead => true,
            AccessMode::Work => false,
            AccessMode::SharedBorrow => self
                .field_type_exprs
                .get(&field)
                .is_some_and(is_plain_data),
            AccessMode::MethodCall => self
                .field_type_exprs
                .get(&field)
                .is_some_and(is_scalar),
        }
    }

    /// Whether code at an `access` site only reads every one of `fields`.
    fn fields_copy(&self, fields: &[ItemId], access: AccessMode) -> bool {
        match access {
            AccessMode::CopyOrRead => true,
            AccessMode::Work => false,
            AccessMode::SharedBorrow => fields
                .iter()
                .all(|&field| self.field_type_exprs.get(&field).is_some_and(is_plain_data)),
            AccessMode::MethodCall => fields
                .iter()
                .all(|&field| self.field_type_exprs.get(&field).is_some_and(is_scalar)),
        }
    }

    /// A member named through a namespace import or a module path.
    fn module_member(&self, module: NodeId, member: &str) -> Option<ItemId> {
        match self.lookup_direct(module, member)? {
            Target::Item(item) => Some(item),
            Target::Module(node) => self.module_items.get(&node).copied(),
        }
    }

    fn member_of_type(&self, ty: ItemId, member: &str, prefer_method: bool) -> Option<ItemId> {
        let methods = || {
            self.type_methods
                .get(&ty)
                .and_then(|members| members.get(member))
                .copied()
        };
        let fields = || {
            self.type_fields
                .get(&ty)
                .and_then(|members| members.get(member))
                .copied()
        };
        let variants = || {
            self.type_variants
                .get(&ty)
                .and_then(|members| members.get(member))
                .copied()
        };
        if prefer_method {
            methods().or_else(fields).or_else(variants)
        } else {
            fields().or_else(variants).or_else(methods)
        }
    }

    /// The types a function body can name: `self`, its parameters, and each
    /// local in source order. Every name is recorded even when its type
    /// cannot be resolved: an unresolvable local still shadows module-scope
    /// items, and must not resolve to them.
    fn local_env(&self, index: usize, decl: &ItemDecl, item: ItemId) -> TypeEnv {
        let module = self.scope_of(index, &decl.scope);
        let mut env = TypeEnv::new();
        let self_type = self.self_types.get(&item).copied().or_else(|| {
            self.items[item.index()]
                .parent
                .filter(|parent| self.items[parent.index()].kind == ItemKind::Type)
        });
        if let Some(parent) = self_type {
            env.insert("self".to_owned(), Some(parent));
            env.insert("Self".to_owned(), Some(parent));
        }
        if let Some(signature) = &decl.signature {
            for param in &signature.params {
                let resolved = param
                    .ty
                    .as_ref()
                    .and_then(|ty| self.resolve_type_expr_with_self(module, ty, self_type));
                env.insert(param.name.clone(), resolved);
            }
        }
        if let Some(body) = &decl.body_summary {
            for local in &body.locals {
                let resolved = match (&local.declared_type, &local.init) {
                    (Some(ty), _) => self.resolve_type_expr_with_self(module, ty, self_type),
                    (None, Some(init)) => self.init_type(module, &env, init),
                    (None, None) => None,
                };
                env.insert(local.name.clone(), resolved);
            }
        }
        env
    }

    fn init_type(&self, module: NodeId, env: &TypeEnv, init: &InitExpr) -> Option<ItemId> {
        match init {
            InitExpr::StructLiteral(path) => self.type_from_path(module, env, path),
            InitExpr::Call(callee) => self.callee_return(module, env, callee),
            InitExpr::FieldChain { base, fields } => {
                let ReceiverTarget::Type(ty) = self.eval_receiver(
                    module,
                    env,
                    &ReceiverExpr::FieldChain {
                        base: Box::new(base.clone()),
                        fields: fields.clone(),
                    },
                )?
                else {
                    return None;
                };
                Some(ty)
            }
            InitExpr::Var(name) => env.get(name).copied(),
        }
    }

    fn type_from_path(&self, module: NodeId, env: &TypeEnv, path: &[String]) -> Option<ItemId> {
        if let [name] = path {
            if let Some(&ty) = env.get(name) {
                return Some(ty);
            }
            if name == "Self" {
                return env.get("self").copied();
            }
        }
        self.resolve_type_expr(module, &TypeExpr::from_path(path.to_vec()))
    }

    fn resolve_path_in_env(
        &self,
        module: NodeId,
        env: &TypeEnv,
        segments: &[String],
    ) -> Option<ItemId> {
        if let [first, member] = segments {
            if first == "Self" {
                let ty = *env.get("self")?;
                return self.member_of_type(ty, member, true);
            }
        }
        self.resolve_path(module, segments)
    }

    fn resolve_callee(
        &self,
        module: NodeId,
        env: &TypeEnv,
        callee: &CalleeExpr,
    ) -> Option<ItemId> {
        match callee {
            CalleeExpr::Path(segments) => self.resolve_path_in_env(module, env, segments),
            CalleeExpr::Method { receiver, method } => {
                match self.eval_receiver(module, env, receiver)? {
                    ReceiverTarget::Type(ty) => self.type_methods.get(&ty)?.get(method).copied(),
                    ReceiverTarget::Module(target) => self.module_member(target, method),
                }
            }
        }
    }

    fn callee_return(&self, module: NodeId, env: &TypeEnv, callee: &CalleeExpr) -> Option<ItemId> {
        match callee {
            CalleeExpr::Path(segments) => {
                let item = self.resolve_path_in_env(module, env, segments)?;
                match self.items[item.index()].kind {
                    ItemKind::Function => self.return_types.get(&item).copied(),
                    // A Rust tuple-struct call, `Wrap(x)`.
                    ItemKind::Type => Some(self.resolve_alias(item)),
                    _ => None,
                }
            }
            CalleeExpr::Method { receiver, method } => {
                match self.eval_receiver(module, env, receiver)? {
                    ReceiverTarget::Type(ty) => {
                        if let Some(function) =
                            self.type_methods.get(&ty).and_then(|m| m.get(method))
                        {
                            return self.return_types.get(function).copied();
                        }
                        TRANSPARENT_METHODS.contains(&method.as_str()).then_some(ty)
                    }
                    ReceiverTarget::Module(target) => {
                        let item = self.module_member(target, method)?;
                        match self.items[item.index()].kind {
                            ItemKind::Function => self.return_types.get(&item).copied(),
                            ItemKind::Type => Some(self.resolve_alias(item)),
                            _ => None,
                        }
                    }
                }
            }
        }
    }

    /// What `expression` evaluates to, if it names a workspace type or module.
    fn eval_receiver(
        &self,
        module: NodeId,
        env: &TypeEnv,
        expression: &ReceiverExpr,
    ) -> Option<ReceiverTarget> {
        match expression {
            ReceiverExpr::SelfValue => env.get("self").copied().map(ReceiverTarget::Type),
            ReceiverExpr::Local(name) => env.get(name).copied().map(ReceiverTarget::Type),
            ReceiverExpr::Path(segments) => {
                if let [name] = segments.as_slice() {
                    if name == "self" || name == "Self" {
                        return env.get("self").copied().map(ReceiverTarget::Type);
                    }
                    if let Some(&ty) = env.get(name) {
                        return Some(ReceiverTarget::Type(ty));
                    }
                }
                let item = self.resolve_path(module, segments)?;
                match self.items[item.index()].kind {
                    ItemKind::Type => Some(ReceiverTarget::Type(self.resolve_alias(item))),
                    ItemKind::Module => self.items[item.index()].module.map(ReceiverTarget::Module),
                    _ => None,
                }
            }
            ReceiverExpr::FieldChain { base, fields } => {
                let mut current = self.eval_receiver(module, env, base)?;
                for field in fields {
                    current = match current {
                        ReceiverTarget::Type(ty) => {
                            let field = self.type_fields.get(&ty)?.get(field)?;
                            ReceiverTarget::Type(*self.field_types.get(field)?)
                        }
                        ReceiverTarget::Module(node) => {
                            let item = self.module_member(node, field)?;
                            match self.items[item.index()].kind {
                                ItemKind::Type => ReceiverTarget::Type(item),
                                ItemKind::Module => {
                                    ReceiverTarget::Module(self.items[item.index()].module?)
                                }
                                _ => return None,
                            }
                        }
                    };
                }
                Some(current)
            }
            ReceiverExpr::CallResult { callee } => self
                .callee_return(module, env, callee)
                .map(ReceiverTarget::Type),
            ReceiverExpr::Unknown => None,
        }
    }

    // ------------------------------------------------------------ pass 5: wrappers

    fn detect_wrappers(&mut self, summaries: &[FileSummary]) {
        self.detect_forwarders(summaries);
        self.detect_accessors(summaries);
        self.propagate_accessor_reads();
    }

    fn detect_forwarders(&mut self, summaries: &[FileSummary]) {
        for (index, summary) in summaries.iter().enumerate() {
            for decl in &summary.decls {
                if decl.kind != ItemKind::Function {
                    continue;
                }
                let Some(item) = self.files[index].decls[decl.local_id.0 as usize] else {
                    continue;
                };
                if self.items[item.index()].trait_impl {
                    continue;
                }
                let Some(body) = &decl.body_summary else {
                    continue;
                };
                let Some(candidate) = &body.forwarding_candidate else {
                    continue;
                };
                let module = self.scope_of(index, &decl.scope);
                let env = self.local_env(index, decl, item);
                let Some(target) = self.resolve_callee(module, &env, &candidate.callee) else {
                    continue;
                };
                if target == item || self.items[target.index()].kind != ItemKind::Function {
                    continue;
                }
                let Some(fields) = self.forward_fields(item, &candidate.self_fields) else {
                    continue;
                };
                if self.forwarder_reaches(target, item) {
                    continue;
                }
                self.wrappers
                    .insert(item, Wrapper::Forwarder { target, fields });
            }
        }
    }

    fn forward_fields(&self, item: ItemId, names: &[String]) -> Option<Vec<ItemId>> {
        if names.is_empty() {
            return Some(Vec::new());
        }
        let mut current = self.items[item.index()].parent?;
        if self.items[current.index()].kind != ItemKind::Type {
            return None;
        }
        let mut out = Vec::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let field = *self.type_fields.get(&current)?.get(name)?;
            out.push(field);
            if index + 1 < names.len() {
                current = *self.field_types.get(&field)?;
            }
        }
        Some(out)
    }

    /// Whether following forwarders from `from` reaches `to`.
    fn forwarder_reaches(&self, from: ItemId, to: ItemId) -> bool {
        let mut at = from;
        for _ in 0..1024 {
            if at == to {
                return true;
            }
            match self.wrappers.get(&at) {
                Some(Wrapper::Forwarder { target, .. }) => at = *target,
                _ => return false,
            }
        }
        false
    }

    fn detect_accessors(&mut self, summaries: &[FileSummary]) {
        for (index, summary) in summaries.iter().enumerate() {
            for decl in &summary.decls {
                if decl.kind != ItemKind::Function || !decl.takes_self {
                    continue;
                }
                let Some(item) = self.files[index].decls[decl.local_id.0 as usize] else {
                    continue;
                };
                if self.items[item.index()].trait_impl || self.wrappers.contains_key(&item) {
                    continue;
                }
                let Some(body) = &decl.body_summary else {
                    continue;
                };
                let Some(candidate) = &body.accessor_candidate else {
                    continue;
                };
                if candidate.ops.is_empty() {
                    continue;
                }
                let Some(parent) = self.items[item.index()].parent else {
                    continue;
                };
                if self.items[parent.index()].kind != ItemKind::Type {
                    continue;
                }
                let mut lent: Vec<ItemId> = Vec::new();
                let mut copied: Vec<ItemId> = Vec::new();
                let mut any_write = false;
                let mut valid = true;
                for op in &candidate.ops {
                    let Some(&field) = self
                        .type_fields
                        .get(&parent)
                        .and_then(|fields| fields.get(&op.field_name))
                    else {
                        valid = false;
                        break;
                    };
                    if !self.accessor_type_mentioned(decl, field) {
                        valid = false;
                        break;
                    }
                    any_write |= op.is_write;
                    let lent_op = op.is_lent_or_written
                        || (op.is_shared_borrow
                            && !self.field_copies(field, AccessMode::SharedBorrow));
                    if candidate.takes_self_by_value || candidate.returns_copies {
                        if !lent.contains(&field) && !copied.contains(&field) {
                            copied.push(field);
                        }
                    } else if lent_op {
                        if !lent.contains(&field) {
                            lent.push(field);
                        }
                        if let Some(position) = copied.iter().position(|&other| other == field) {
                            copied.remove(position);
                        }
                    } else if !lent.contains(&field) && !copied.contains(&field) {
                        copied.push(field);
                    }
                }
                if !valid || (lent.is_empty() && copied.is_empty()) {
                    continue;
                }
                let to_read = decl.self_is_shared_ref && !any_write && !candidate.lends_to_write;
                self.wrappers.insert(
                    item,
                    Wrapper::Accessor {
                        lent,
                        copied,
                        to_read,
                    },
                );
            }
        }
    }

    /// Whether the method's signature writes the field's declared type, after
    /// peeling holders and allowing what a getter may hand out instead.
    fn accessor_type_mentioned(&self, decl: &ItemDecl, field: ItemId) -> bool {
        let Some(ty) = self.field_type_exprs.get(&field) else {
            return true;
        };
        let Some(signature) = &decl.signature else {
            return false;
        };
        let written: Vec<&TypeExpr> = signature
            .params
            .iter()
            .filter_map(|param| param.ty.as_ref())
            .chain(signature.return_type.as_ref())
            .collect();
        let peeled = peel_accessor_holder(ty);
        written.iter().any(|candidate| mentions(candidate, peeled)) || hands_out(&written, peeled)
    }

    /// Relax `copies` on calls of accessors that only lend data to read.
    fn propagate_accessor_reads(&mut self) {
        for index in 0..self.references.len() {
            let mut item = self.references[index].item;
            for _ in 0..256 {
                match self.wrappers.get(&item) {
                    Some(Wrapper::Forwarder { target, .. }) => item = *target,
                    _ => break,
                }
            }
            let copies = match self.wrappers.get(&item) {
                Some(Wrapper::Accessor {
                    lent,
                    to_read: true,
                    ..
                }) if !lent.is_empty() => Some(self.fields_copy(lent, self.accesses[index])),
                _ => None,
            };
            if let Some(copies) = copies {
                self.references[index].copies = copies;
            }
        }
    }

    /// Conservatively mark fields that syntax-only resolution cannot prove are
    /// kept inside their type so `field-leak` does not emit false positives.
    fn mark_escaping_fields(&mut self, summaries: &[FileSummary]) {
        use std::collections::HashMap;

        // Map each field to the bare names of wrappers that expose it.
        let mut field_wrappers: HashMap<ItemId, Vec<String>> = HashMap::new();
        for &wrapper_item in self.wrappers.keys() {
            let bare = bare_name(&self.items[wrapper_item.index()].name);
            if bare.is_empty() {
                continue;
            }
            let mut at = wrapper_item;
            for _ in 0..256 {
                match self.wrappers.get(&at) {
                    Some(Wrapper::Forwarder { target, fields }) => {
                        for &field in fields {
                            field_wrappers
                                .entry(field)
                                .or_default()
                                .push(bare.to_owned());
                        }
                        at = *target;
                    }
                    Some(Wrapper::Accessor { lent, copied, .. }) => {
                        for &field in lent.iter().chain(copied.iter()) {
                            field_wrappers
                                .entry(field)
                                .or_default()
                                .push(bare.to_owned());
                        }
                        break;
                    }
                    None => break,
                }
            }
        }

        let mut unresolved_by_name: HashMap<&str, Vec<&UnresolvedMember>> = HashMap::new();
        for unresolved in &self.unresolved_members {
            unresolved_by_name
                .entry(unresolved.member.as_str())
                .or_default()
                .push(unresolved);
        }

        for (index, summary) in summaries.iter().enumerate() {
            for decl in &summary.decls {
                if decl.kind != ItemKind::Field {
                    continue;
                }
                let Some(field) = self.files[index].decls[decl.local_id.0 as usize] else {
                    continue;
                };
                if self.items[field.index()].holds_nothing {
                    continue;
                }
                let Some(owner_type) = self.items[field.index()]
                    .parent
                    .filter(|&p| self.items[p.index()].kind == ItemKind::Type)
                else {
                    continue;
                };
                // 1. Public fields are explicitly exposed by visibility:
                // syntax alone cannot prove they are kept.
                if decl.is_exported {
                    self.items[field.index()].may_escape = true;
                    continue;
                }
                let field_owner = self.items[field.index()].owner;
                // 2. Unresolved direct outsider field access `.field` in scope
                // (visible to the defining module and its descendants).
                let direct_unresolved =
                    unresolved_by_name
                        .get(decl.name.rsplit("::").next().unwrap_or(""))
                        .is_some_and(|sites| {
                            sites.iter().any(|site| {
                                !site.is_call
                                    && site.holder_type != Some(owner_type)
                                    && self.tree.is_within(site.from, field_owner)
                            })
                        });
                if direct_unresolved {
                    self.items[field.index()].may_escape = true;
                    continue;
                }
                // 3. Unresolved outsider access to a wrapper exposing this field.
                let wrapper_unresolved = field_wrappers.get(&field).is_some_and(|wrapper_names| {
                    wrapper_names.iter().any(|wname| {
                        unresolved_by_name.get(wname.as_str()).is_some_and(|sites| {
                            sites
                                .iter()
                                .any(|site| site.holder_type != Some(owner_type))
                        })
                    })
                });
                if wrapper_unresolved {
                    self.items[field.index()].may_escape = true;
                }
            }
        }
    }
}

type TypeEnv = LocalEnv;

/// The names a function body binds: each parameter and local, resolved to
/// its workspace type where possible (`types`), and every bound name
/// (`names`), so an unresolvable local still shadows a module-scope item.
#[derive(Default, Clone)]
struct LocalEnv {
    types: std::collections::HashMap<String, ItemId>,
    names: std::collections::HashSet<String>,
}

impl LocalEnv {
    fn new() -> LocalEnv {
        LocalEnv::default()
    }

    fn insert(&mut self, name: String, ty: Option<ItemId>) {
        if let Some(ty) = ty {
            self.types.insert(name.clone(), ty);
        }
        self.names.insert(name);
    }

    fn get(&self, name: &str) -> Option<&ItemId> {
        self.types.get(name)
    }

    fn contains_key(&self, name: &str) -> bool {
        self.names.contains(name)
    }
}

enum ReceiverTarget {
    Type(ItemId),
    Module(NodeId),
}

/// Standard wrapper/container/borrow methods that preserve the peeled inner
/// type when the inner type itself does not define a method of that name.
const TRANSPARENT_METHODS: &[&str] = &[
    "as_deref", "as_deref_mut", "as_mut", "as_ref", "borrow", "borrow_mut", "clone", "cloned",
    "copied", "deref", "deref_mut", "downgrade", "drain", "entry", "expect", "first", "first_mut",
    "get", "get_mut", "get_or_insert", "get_or_insert_default", "get_or_insert_with",
    "get_unchecked", "get_unchecked_mut", "into_inner", "into_iter", "iter", "iter_mut", "last",
    "last_mut", "lock", "ok", "ok_or", "ok_or_else", "or_default", "or_insert", "or_insert_with",
    "pop", "pop_back", "pop_front", "read", "remove", "take", "to_owned", "try_borrow",
    "try_borrow_mut", "try_lock", "try_read", "try_write", "unwrap", "unwrap_or",
    "unwrap_or_default", "unwrap_or_else", "upgrade", "values", "values_mut", "write",
];

/// Types whose values are plain data: a borrow of one reads a value, no matter
/// how the owning struct keeps it.
const PLAIN_DATA: &[&str] = &[
    "bool", "char", "i8", "i16", "i32", "i64", "i128", "u8", "u16", "u32", "u64", "u128", "isize",
    "usize", "f32", "f64", "str", "String", "Path", "PathBuf", "OsStr", "OsString", "CStr",
    "CString", "Ipv4Addr", "Ipv6Addr", "IpAddr", "SocketAddr", "Duration", "SystemTime", "Instant",
];

/// Scalar primitives: a non-mutating method call on one cannot reach into more
/// than its own value.
const SCALARS: &[&str] = &[
    "bool", "char", "i8", "i16", "i32", "i64", "i128", "u8", "u16", "u32", "u64", "u128", "isize",
    "usize", "f32", "f64", "str",
];

/// Whether `ty` holds only plain data (numbers, text, bytes, optionally inside
/// `Option`/`Box`/`Vec`, arrays, slices, or tuples of plain data).
fn is_plain_data(ty: &TypeExpr) -> bool {
    if ty.path.is_empty() {
        return ty.args.iter().all(is_plain_data);
    }
    let Some(name) = ty.path.last().map(String::as_str) else {
        return false;
    };
    if matches!(name, "Option" | "Box" | "Vec") && ty.args.len() == 1 {
        return is_plain_data(&ty.args[0]);
    }
    ty.args.is_empty() && PLAIN_DATA.contains(&name)
}

/// Whether `ty` is a bare scalar primitive (not wrapped in `Option`, `Box`,
/// `Vec`, etc.), so a non-mutating method call cannot reach past its value.
fn is_scalar(ty: &TypeExpr) -> bool {
    !ty.is_shared_ref
        && !ty.is_mut_ref
        && ty.args.is_empty()
        && ty.path
            .last()
            .is_some_and(|name| SCALARS.contains(&name.as_str()))
}

/// `items` for `RunQueue::items`, `fmt` for `<T as Display>::fmt`.
fn bare_name(name: &str) -> &str {
    name.rsplit("::").next().unwrap_or(name)
}

/// Single-argument holder wrappers peeled off a field's declared type when
/// checking that an accessor's signature writes it.
const HOLDERS: [&str; 8] = [
    "Option", "Cell", "RefCell", "Rc", "Arc", "Box", "Mutex", "RwLock",
];

fn peel_accessor_holder(ty: &TypeExpr) -> &TypeExpr {
    let mut current = ty;
    loop {
        let Some(name) = current.path.last().map(String::as_str) else {
            return current;
        };
        if HOLDERS.contains(&name) && current.args.len() == 1 {
            current = &current.args[0];
        } else {
            return current;
        }
    }
}

/// Whether a written type is `target`, or holds it.
fn mentions(written: &TypeExpr, target: &TypeExpr) -> bool {
    if written.path == target.path
        && written.args.len() == target.args.len()
        && written
            .args
            .iter()
            .zip(&target.args)
            .all(|(written, target)| mentions(written, target))
    {
        return true;
    }
    written
        .args
        .iter()
        .any(|argument| mentions(argument, target))
}

/// Whether a getter may hand out the peeled field type in another form:
/// `[T]` for `Vec<T>`, and what a `String`-like type or an atomic hands out.
fn hands_out(written: &[&TypeExpr], peeled: &TypeExpr) -> bool {
    let handled = match peeled.path.last().map(String::as_str) {
        Some("Vec") if peeled.args.len() == 1 => Some(Handed::Array(&peeled.args[0])),
        Some(name) => HANDED_OUT
            .iter()
            .find(|(from, _)| *from == name)
            .map(|(_, to)| Handed::Name(to)),
        None => None,
    };
    let Some(handled) = handled else {
        return false;
    };
    written.iter().any(|candidate| match handled {
        Handed::Array(element) => mentions_array(candidate, element),
        Handed::Name(name) => mentions_name(candidate, name),
    })
}

enum Handed<'a> {
    Array(&'a TypeExpr),
    Name(&'a str),
}

/// Whether a written type is the array `element` writes, or holds it.
fn mentions_array(written: &TypeExpr, element: &TypeExpr) -> bool {
    (written.path.is_empty() && written.args.len() == 1 && mentions(&written.args[0], element))
        || written
            .args
            .iter()
            .any(|argument| mentions_array(argument, element))
}

/// Whether a written type names `name` somewhere.
fn mentions_name(written: &TypeExpr, name: &str) -> bool {
    written.path.last().is_some_and(|segment| segment == name)
        || written
            .args
            .iter()
            .any(|argument| mentions_name(argument, name))
}

/// Types and what a getter of one may hand out instead: what it dereferences
/// to, or the value an atomic holds.
const HANDED_OUT: [(&str, &str); 15] = [
    ("String", "str"),
    ("PathBuf", "Path"),
    ("OsString", "OsStr"),
    ("CString", "CStr"),
    ("AtomicBool", "bool"),
    ("AtomicI8", "i8"),
    ("AtomicI16", "i16"),
    ("AtomicI32", "i32"),
    ("AtomicI64", "i64"),
    ("AtomicIsize", "isize"),
    ("AtomicU8", "u8"),
    ("AtomicU16", "u16"),
    ("AtomicU32", "u32"),
    ("AtomicU64", "u64"),
    ("AtomicUsize", "usize"),
];
