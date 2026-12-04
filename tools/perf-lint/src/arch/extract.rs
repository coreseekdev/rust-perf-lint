//! `syn`-based extraction of one Rust file into a [`FileSummary`], adapted
//! from deslop-please's tree-sitter Rust frontend
//! (deterministic-machines/deslop-please, MIT).
//!
//! The extractor walks items with an explicit module-scope / holder stack
//! (syn nesting gives the scoping directly), and walks function bodies by
//! hand so every field access site carries its syntactic access mode
//! (read / shared borrow / method call / work) for the resolver.

use super::model::ItemKind;
use super::summary::*;
use syn::parse::Parser;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned;
use syn::{Expr, Item, Pat, Type, UseTree};

/// Extract the [`FileSummary`] of a file already parsed by `syn`.
///
/// `label` is the workspace-relative path diagnostics carry, `package` the
/// crate name, `module_path` the file's module path inside the crate (`[]`
/// for the crate root), and `file_is_test` whether the file itself is test
/// code (a `tests/` tree or `#[cfg(test)]` whole-file).
pub fn extract(
    label: &str,
    package: &str,
    module_path: &[String],
    source: &str,
    ast: &syn::File,
    file_is_test: bool,
) -> FileSummary {
    let mut extractor = Extractor {
        summary: FileSummary {
            label: label.to_owned(),
            package: package.to_owned(),
            module_path: module_path.to_vec(),
            is_test: file_is_test || is_cfg_test(&ast.attrs),
            lines: source.lines().count(),
            inline_modules: Vec::new(),
            imports: Vec::new(),
            decls: Vec::new(),
            refs: Vec::new(),
        },
        scope: ModuleScope::FileRoot,
        holder: None,
        test_context: file_is_test || is_cfg_test(&ast.attrs),
    };
    extractor.walk_items(&ast.items);
    extractor.summary.refs.sort_by_key(|r| r.line);
    extractor.summary
}

struct Extractor {
    summary: FileSummary,
    scope: ModuleScope,
    holder: Option<LocalDeclId>,
    /// `#[cfg(test)]` or test-name scope currently enclosing the walker.
    test_context: bool,
}

/// Position context pushed down the expression walker: how a field access at
/// this place is being used.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    /// Default: plain read of the value.
    Read,
    /// Left side of an assignment.
    AssignLhs,
    /// Inside `&expr`.
    BorrowShared,
    /// Inside `&mut expr`.
    BorrowMut,
    /// Receiver of a method call (`expr.m(...)`).
    MethodReceiver,
    /// Base of an index (`expr[..]`).
    IndexBase,
}

impl Ctx {
    fn access(self) -> AccessMode {
        match self {
            Ctx::Read => AccessMode::CopyOrRead,
            Ctx::AssignLhs | Ctx::BorrowMut | Ctx::IndexBase => AccessMode::Work,
            Ctx::BorrowShared => AccessMode::SharedBorrow,
            Ctx::MethodReceiver => AccessMode::MethodCall,
        }
    }
}

impl Extractor {
    fn push_decl(&mut self, mut decl: ItemDecl) -> LocalDeclId {
        decl.local_id = LocalDeclId(self.summary.decls.len() as u32);
        decl.scope = self.scope;
        let id = decl.local_id;
        self.summary.decls.push(decl);
        id
    }

    fn push_ref(&mut self, line: usize, kind: RawRefKind, access: AccessMode) {
        self.summary.refs.push(RawRef {
            line,
            scope: self.scope,
            holder: self.holder,
            kind,
            access,
            is_test: self.test_context,
            last_argument_zero: false,
        });
    }

    // ------------------------------------------------------------ items

    fn walk_items(&mut self, items: &[Item]) {
        for item in items {
            self.walk_item(item);
        }
    }

    fn walk_item(&mut self, item: &Item) {
        let prev_holder = self.holder;
        match item {
            Item::Struct(s) => {
                let name = s.ident.to_string();
                let is_test = self.test_context;
                let ty_id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name: name.clone(),
                    kind: ItemKind::Type,
                    parent_decl: None,
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&s.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test,
                    line: s.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: None,
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(ty_id);
                self.walk_fields(&s.fields, ty_id, &name);
                self.holder = prev_holder;
            }
            Item::Enum(e) => {
                let name = e.ident.to_string();
                let is_test = self.test_context;
                let ty_id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name: name.clone(),
                    kind: ItemKind::Type,
                    parent_decl: None,
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&e.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test,
                    line: e.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: None,
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(ty_id);
                for variant in &e.variants {
                    let variant_name = format!("{name}::{}", variant.ident);
                    let var_id = self.push_decl(ItemDecl {
                        local_id: LocalDeclId(0),
                        scope: self.scope,
                        name: variant_name.clone(),
                        kind: ItemKind::Variant,
                        parent_decl: Some(ty_id),
                        impl_target: None,
                        impl_trait: None,
                        is_exported: true,
                        takes_self: false,
                        takes_self_by_value: false,
                        self_is_shared_ref: false,
                        holds_nothing: false,
                        is_test,
                        line: variant.ident.span().start().line,
                        clock_paused: false,
                        type_annotation: None,
                        signature: None,
                        body_summary: None,
                    });
                    let prev = self.holder;
                    self.holder = Some(var_id);
                    self.walk_fields(&variant.fields, var_id, &variant_name);
                    self.holder = prev;
                }
                self.holder = prev_holder;
            }
            Item::Union(u) => {
                let name = u.ident.to_string();
                let ty_id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name: name.clone(),
                    kind: ItemKind::Type,
                    parent_decl: None,
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&u.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: u.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: None,
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(ty_id);
                self.walk_named_fields(&u.fields, ty_id, &name);
                self.holder = prev_holder;
            }
            Item::Trait(t) => {
                let name = t.ident.to_string();
                let ty_id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name: name.clone(),
                    kind: ItemKind::Type,
                    parent_decl: None,
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&t.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: t.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: None,
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(ty_id);
                for member in &t.items {
                    self.walk_trait_member(member, ty_id, &name);
                }
                self.holder = prev_holder;
            }
            Item::Type(t) => {
                let ty_id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name: t.ident.to_string(),
                    kind: ItemKind::Type,
                    parent_decl: None,
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&t.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: t.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: type_expr(&t.ty),
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(ty_id);
                self.walk_type_refs(&t.ty);
                self.holder = prev_holder;
            }
            Item::Const(c) => {
                let name = c.ident.to_string();
                let id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name,
                    kind: ItemKind::Constant,
                    parent_decl: None,
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&c.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: c.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: type_expr(&c.ty),
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(id);
                self.walk_type_refs(&c.ty);
                self.walk_expr_refs(&c.expr);
                self.holder = prev_holder;
            }
            Item::Static(s) => {
                let name = s.ident.to_string();
                let id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name,
                    kind: ItemKind::Constant,
                    parent_decl: None,
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&s.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: s.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: type_expr(&s.ty),
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(id);
                self.walk_type_refs(&s.ty);
                self.walk_expr_refs(&s.expr);
                self.holder = prev_holder;
            }
            Item::Fn(f) => {
                let name = f.sig.ident.to_string();
                let is_test = self.test_context || is_cfg_test(&f.attrs) || is_test_fn(&f.attrs);
                let id = self.push_fn_decl(
                    name,
                    None,
                    &f.sig,
                    is_exported(&f.vis),
                    is_test,
                    is_clock_paused(&f.attrs),
                );
                self.holder = Some(id);
                self.walk_signature_refs(&f.sig);
                let prev_test = self.test_context;
                self.test_context = self.test_context || is_test;
                self.walk_fn_body(&f.block, id);
                self.test_context = prev_test;
                self.holder = prev_holder;
            }
            Item::Impl(i) => {
                let target = type_expr(&i.self_ty);
                let trait_path = i.trait_.as_ref().map(|(_, path, _)| type_expr_path(path));
                let target_name = target
                    .as_ref()
                    .and_then(|t| t.path.last().cloned())
                    .unwrap_or_default();
                let impl_id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name: target_name.clone(),
                    kind: ItemKind::Impl,
                    parent_decl: None,
                    impl_target: target,
                    impl_trait: trait_path,
                    is_exported: false,
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: i.self_ty.span().start().line,
                    clock_paused: false,
                    type_annotation: None,
                    signature: None,
                    body_summary: None,
                });
                // An impl header holds no item: its references (the target and
                // the trait) belong to the enclosing one, with no holder.
                self.holder = None;
                self.walk_type_refs(&i.self_ty);
                if let Some((_, path, _)) = &i.trait_ {
                    self.walk_path_refs(path);
                }
                for member in &i.items {
                    self.walk_impl_member(member, impl_id, &target_name);
                }
                self.holder = prev_holder;
            }
            Item::Mod(m) => {
                if let Some((_, content)) = &m.content {
                    let name = m.ident.to_string();
                    let is_test = self.test_context
                        || is_cfg_test(&m.attrs)
                        || is_test_module_name(&name);
                    let parent = self.scope;
                    let local_id = LocalModId(self.summary.inline_modules.len() as u32);
                    self.summary.inline_modules.push(InlineModuleDecl {
                        parent,
                        name,
                        is_test,
                    });
                    let prev_scope = self.scope;
                    let prev_test = self.test_context;
                    self.scope = ModuleScope::Inline(local_id);
                    self.test_context = is_test;
                    self.walk_items(content);
                    self.scope = prev_scope;
                    self.test_context = prev_test;
                }
                // An external `mod foo;` is discovered from the filesystem.
            }
            Item::Use(u) => {
                self.flatten_use(&u.tree, Vec::new());
            }
            Item::Macro(_) | Item::ExternCrate(_) | Item::Verbatim(_) => {}
            _ => {}
        }
    }

    fn walk_impl_member(&mut self, member: &syn::ImplItem, impl_id: LocalDeclId, target: &str) {
        let prev_holder = self.holder;
        match member {
            syn::ImplItem::Fn(f) => {
                let name = if target.is_empty() {
                    f.sig.ident.to_string()
                } else {
                    format!("{target}::{}", f.sig.ident)
                };
                let is_test = self.test_context || is_test_fn(&f.attrs);
                let id = self.push_fn_decl(
                    name,
                    Some(impl_id),
                    &f.sig,
                    is_exported(&f.vis),
                    is_test,
                    is_clock_paused(&f.attrs),
                );
                self.holder = Some(id);
                self.walk_signature_refs(&f.sig);
                let prev_test = self.test_context;
                self.test_context = self.test_context || is_test;
                self.walk_fn_body(&f.block, id);
                self.test_context = prev_test;
                self.holder = prev_holder;
            }
            syn::ImplItem::Const(c) => {
                let name = if target.is_empty() {
                    c.ident.to_string()
                } else {
                    format!("{target}::{}", c.ident)
                };
                let id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name,
                    kind: ItemKind::Constant,
                    parent_decl: Some(impl_id),
                    impl_target: None,
                    impl_trait: None,
                    is_exported: is_exported(&c.vis),
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: c.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: type_expr(&c.ty),
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(id);
                self.walk_type_refs(&c.ty);
                self.walk_expr_refs(&c.expr);
                self.holder = prev_holder;
            }
            syn::ImplItem::Type(t) => {
                let name = if target.is_empty() {
                    t.ident.to_string()
                } else {
                    format!("{target}::{}", t.ident)
                };
                let id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name,
                    kind: ItemKind::Type,
                    parent_decl: Some(impl_id),
                    impl_target: None,
                    impl_trait: None,
                    is_exported: true,
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: t.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: type_expr(&t.ty),
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(id);
                self.walk_type_refs(&t.ty);
                self.holder = prev_holder;
            }
            _ => {}
        }
    }

    fn walk_trait_member(&mut self, member: &syn::TraitItem, trait_id: LocalDeclId, trait_name: &str) {
        let prev_holder = self.holder;
        match member {
            syn::TraitItem::Fn(f) => {
                let name = format!("{trait_name}::{}", f.sig.ident);
                let is_test = self.test_context || is_test_fn(&f.attrs);
                let id = self.push_fn_decl(name, Some(trait_id), &f.sig, true, is_test, is_clock_paused(&f.attrs));
                self.holder = Some(id);
                self.walk_signature_refs(&f.sig);
                if let Some(block) = &f.default {
                    self.walk_fn_body(block, id);
                }
                self.holder = prev_holder;
            }
            syn::TraitItem::Const(c) => {
                let name = format!("{trait_name}::{}", c.ident);
                let id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name,
                    kind: ItemKind::Constant,
                    parent_decl: Some(trait_id),
                    impl_target: None,
                    impl_trait: None,
                    is_exported: true,
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: c.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: type_expr(&c.ty),
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(id);
                self.walk_type_refs(&c.ty);
                self.holder = prev_holder;
            }
            syn::TraitItem::Type(t) => {
                let name = format!("{trait_name}::{}", t.ident);
                let id = self.push_decl(ItemDecl {
                    local_id: LocalDeclId(0),
                    scope: self.scope,
                    name,
                    kind: ItemKind::Type,
                    parent_decl: Some(trait_id),
                    impl_target: None,
                    impl_trait: None,
                    is_exported: true,
                    takes_self: false,
                    takes_self_by_value: false,
                    self_is_shared_ref: false,
                    holds_nothing: false,
                    is_test: self.test_context,
                    line: t.ident.span().start().line,
                    clock_paused: false,
                    type_annotation: None,
                    signature: None,
                    body_summary: None,
                });
                self.holder = Some(id);
                self.holder = prev_holder;
            }
            _ => {}
        }
    }

    fn push_fn_decl(
        &mut self,
        name: String,
        parent: Option<LocalDeclId>,
        sig: &syn::Signature,
        is_exported: bool,
        is_test: bool,
        clock_paused: bool,
    ) -> LocalDeclId {
        let mut params = Vec::new();
        let mut takes_self = false;
        let mut self_is_shared_ref = false;
        let mut self_by_value = false;
        for arg in &sig.inputs {
            match arg {
                syn::FnArg::Receiver(r) => {
                    takes_self = true;
                    self_is_shared_ref = r.reference.is_some() && r.mutability.is_none();
                    self_by_value = r.reference.is_none();
                }
                syn::FnArg::Typed(p) => {
                    let name = pattern_name(&p.pat);
                    if name == "self" {
                        takes_self = true;
                        self_is_shared_ref = matches!(p.ty.as_ref(), Type::Reference(r) if r.mutability.is_none());
                        self_by_value = !matches!(p.ty.as_ref(), Type::Reference(_));
                    } else {
                        params.push(ParamDecl {
                            name,
                            ty: type_expr(&p.ty),
                        });
                    }
                }
            }
        }
        let return_type = match &sig.output {
            syn::ReturnType::Type(_, ty) => type_expr(ty),
            syn::ReturnType::Default => None,
        };
        let signature = FunctionSig {
            params,
            return_type,
        };
        self.push_decl(ItemDecl {
            local_id: LocalDeclId(0),
            scope: self.scope,
            name,
            kind: ItemKind::Function,
            parent_decl: parent,
            impl_target: None,
            impl_trait: None,
            is_exported,
            takes_self,
            takes_self_by_value: self_by_value,
            self_is_shared_ref,
            holds_nothing: false,
            is_test,
            line: sig.ident.span().start().line,
            clock_paused,
            type_annotation: None,
            signature: Some(signature),
            body_summary: None,
        })
    }

    fn walk_fields(&mut self, fields: &syn::Fields, parent: LocalDeclId, parent_name: &str) {
        match fields {
            syn::Fields::Named(named) => self.walk_named_fields_impl(&named.named, parent, parent_name),
            syn::Fields::Unnamed(unnamed) => {
                for (index, field) in unnamed.unnamed.iter().enumerate() {
                    self.push_field(parent, parent_name, &index.to_string(), field);
                }
            }
            syn::Fields::Unit => {}
        }
    }

    fn walk_named_fields(&mut self, fields: &syn::FieldsNamed, parent: LocalDeclId, parent_name: &str) {
        self.walk_named_fields_impl(&fields.named, parent, parent_name);
    }

    fn walk_named_fields_impl(
        &mut self,
        fields: &Punctuated<syn::Field, syn::token::Comma>,
        parent: LocalDeclId,
        parent_name: &str,
    ) {
        for field in fields {
            let name = field.ident.as_ref().map(|i| i.to_string()).unwrap_or_default();
            self.push_field(parent, parent_name, &name, field);
        }
    }

    fn push_field(&mut self, parent: LocalDeclId, parent_name: &str, name: &str, field: &syn::Field) {
        let prev_holder = self.holder;
        let qualified = format!("{parent_name}::{name}");
        let id = self.push_decl(ItemDecl {
            local_id: LocalDeclId(0),
            scope: self.scope,
            name: qualified,
            kind: ItemKind::Field,
            parent_decl: Some(parent),
            impl_target: None,
            impl_trait: None,
            is_exported: is_exported(&field.vis),
            takes_self: false,
            takes_self_by_value: false,
            self_is_shared_ref: false,
            holds_nothing: type_expr(&field.ty).is_some_and(|t| holds_nothing(&t)),
            is_test: self.test_context,
            line: field.span().start().line,
            clock_paused: false,
            type_annotation: type_expr(&field.ty),
            signature: None,
            body_summary: None,
        });
        self.holder = Some(id);
        self.walk_type_refs(&field.ty);
        self.holder = prev_holder;
    }

    // ------------------------------------------------------------ imports

    fn flatten_use(&mut self, tree: &UseTree, mut prefix: Vec<String>) {
        match tree {
            UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                self.flatten_use(&p.tree, prefix);
            }
            UseTree::Name(n) => {
                let mut path = prefix;
                path.push(n.ident.to_string());
                let kind = if n.ident == "self" {
                    path.pop();
                    ImportKind::Namespace {
                        alias: path.last().cloned().unwrap_or_default(),
                    }
                } else {
                    ImportKind::Named {
                        name: n.ident.to_string(),
                        alias: None,
                    }
                };
                self.push_import(path, kind);
            }
            UseTree::Rename(r) => {
                let mut path = prefix;
                path.push(r.ident.to_string());
                let kind = ImportKind::Named {
                    name: r.ident.to_string(),
                    alias: Some(r.rename.to_string()),
                };
                self.push_import(path, kind);
            }
            UseTree::Group(g) => {
                for item in &g.items {
                    self.flatten_use(item, prefix.clone());
                }
            }
            UseTree::Glob(_) => {
                self.push_import(prefix, ImportKind::Glob);
            }
        }
    }

    fn push_import(&mut self, path_segments: Vec<String>, kind: ImportKind) {
        if path_segments.is_empty() {
            return;
        }
        self.summary.imports.push(RawImport {
            scope: self.scope,
            path_segments,
            kind,
        });
    }

    // ------------------------------------------------------- type refs

    /// Emit a reference for every named type path in `ty` (the outer path and
    /// each generic argument, recursively).
    fn walk_type_refs(&mut self, ty: &Type) {
        match ty {
            Type::Path(tp) => {
                if tp.qself.is_none() {
                    if let Some(first) = tp.path.segments.first() {
                        if first.ident == "Self" && tp.path.segments.len() == 1 {
                            return;
                        }
                    }
                    let segments = path_segments(&tp.path);
                    let line = tp.path.span().start().line;
                    self.push_ref(line, RawRefKind::Path(segments), AccessMode::CopyOrRead);
                }
                for seg in &tp.path.segments {
                    if let syn::PathArguments::AngleBracketed(args) = &seg.arguments {
                        for arg in &args.args {
                            if let syn::GenericArgument::Type(inner) = arg {
                                self.walk_type_refs(inner);
                            }
                        }
                    }
                }
            }
            Type::Reference(r) => self.walk_type_refs(&r.elem),
            Type::Tuple(t) => {
                for elem in &t.elems {
                    self.walk_type_refs(elem);
                }
            }
            Type::Paren(t) => self.walk_type_refs(&t.elem),
            Type::Group(g) => self.walk_type_refs(&g.elem),
            Type::Array(a) => self.walk_type_refs(&a.elem),
            Type::Slice(s) => self.walk_type_refs(&s.elem),
            Type::TraitObject(t) => {
                for bound in &t.bounds {
                    if let syn::TypeParamBound::Trait(b) = bound {
                        let segments = path_segments(&b.path);
                        let line = b.path.span().start().line;
                        self.push_ref(line, RawRefKind::Path(segments), AccessMode::CopyOrRead);
                    }
                }
            }
            _ => {}
        }
    }

    fn walk_path_refs(&mut self, path: &syn::Path) {
        let segments = path_segments(path);
        if segments.len() == 1 && segments[0] == "Self" {
            return;
        }
        let line = path.span().start().line;
        self.push_ref(line, RawRefKind::Path(segments), AccessMode::CopyOrRead);
    }

    fn walk_signature_refs(&mut self, sig: &syn::Signature) {
        for arg in &sig.inputs {
            if let syn::FnArg::Typed(p) = arg {
                self.walk_type_refs(&p.ty);
            }
        }
        if let syn::ReturnType::Type(_, ty) = &sig.output {
            self.walk_type_refs(ty);
        }
    }

    // ------------------------------------------------------- fn bodies

    fn walk_fn_body(&mut self, block: &syn::Block, fn_id: LocalDeclId) {
        let mut walker = BodyWalker {
            ex: self,
            locals: Vec::new(),
        };
        walker.walk_block(block);
        let summary = FunctionBodySummary {
            locals: walker.locals,
            forwarding_candidate: forwarding_candidate(block),
            accessor_candidate: accessor_candidate(block, fn_id, self),
        };
        if let Some(decl) = self
            .summary
            .decls
            .iter_mut()
            .find(|d| d.local_id == fn_id)
        {
            decl.body_summary = Some(summary);
        }
    }

    fn walk_expr_refs(&mut self, expr: &Expr) {
        let mut walker = BodyWalker {
            ex: self,
            locals: Vec::new(),
        };
        walker.walk_expr(expr, Ctx::Read);
    }
}

struct BodyWalker<'a> {
    ex: &'a mut Extractor,
    locals: Vec<LocalBinding>,
}

impl<'a> BodyWalker<'a> {
    fn walk_block(&mut self, block: &syn::Block) {
        for stmt in &block.stmts {
            self.walk_stmt(stmt);
        }
    }

    fn walk_stmt(&mut self, stmt: &syn::Stmt) {
        match stmt {
            syn::Stmt::Local(local) => {
                if let Some(init) = &local.init {
                    self.walk_expr(&init.expr, Ctx::Read);
                    if let Some((_, else_branch)) = &init.diverge {
                        self.walk_expr(else_branch, Ctx::Read);
                    }
                }
                let (name, declared_type) = match &local.pat {
                    Pat::Ident(pi) => (Some(pi.ident.to_string()), None),
                    Pat::Type(pt) => {
                        if let Pat::Ident(pi) = pt.pat.as_ref() {
                            (Some(pi.ident.to_string()), type_expr(&pt.ty))
                        } else {
                            (None, type_expr(&pt.ty))
                        }
                    }
                    _ => (None, None),
                };
                let init_expr = local.init.as_ref().and_then(|init| init_expr(&init.expr));
                if let Some(name) = name {
                    self.locals.push(LocalBinding {
                        name,
                        declared_type,
                        init: init_expr,
                    });
                }
            }
            syn::Stmt::Expr(expr, _) => self.walk_expr(expr, Ctx::Read),
            syn::Stmt::Item(item) => self.ex.walk_item(item),
            syn::Stmt::Macro(m) => self.walk_macro_exprs(&m.mac),
        }
    }

    /// The expressions a macro's tokens carry, when they read as a
    /// comma-separated list: `print!(a, b)`, `assert!(x == y)`,
    /// `format!("{out}", render(x))`. A macro meaning anything else keeps
    /// its tokens to itself; syn does not expand it.
    fn walk_macro_exprs(&mut self, mac: &syn::Macro) {
        let parser = Punctuated::<Expr, syn::Token![,]>::parse_terminated;
        if let Ok(args) = parser.parse2(mac.tokens.clone()) {
            for arg in &args {
                self.walk_expr(arg, Ctx::Read);
            }
        }
    }

    /// The types, variants, and struct fields a pattern names:
    /// `Some(x)`, `Kind::Ready`, `Point { x, y }`.
    fn walk_pat(&mut self, pat: &Pat) {
        match pat {
            Pat::Path(p) => {
                let segments = path_segments(&p.path);
                let line = p.path.span().start().line;
                self.ex
                    .push_ref(line, RawRefKind::Path(segments), AccessMode::CopyOrRead);
            }
            Pat::TupleStruct(t) => {
                let segments = path_segments(&t.path);
                let line = t.path.span().start().line;
                self.ex
                    .push_ref(line, RawRefKind::Path(segments), AccessMode::CopyOrRead);
                for elem in &t.elems {
                    self.walk_pat(elem);
                }
            }
            Pat::Struct(s) => {
                let segments = path_segments(&s.path);
                let line = s.path.span().start().line;
                self.ex
                    .push_ref(line, RawRefKind::Path(segments.clone()), AccessMode::CopyOrRead);
                for field in &s.fields {
                    if let syn::Member::Named(ident) = &field.member {
                        self.ex.push_ref(
                            ident.span().start().line,
                            RawRefKind::StructField {
                                type_path: segments.clone(),
                                field: ident.to_string(),
                            },
                            AccessMode::Work,
                        );
                    }
                    self.walk_pat(&field.pat);
                }
            }
            Pat::Tuple(t) => {
                for elem in &t.elems {
                    self.walk_pat(elem);
                }
            }
            Pat::Or(o) => {
                for case in &o.cases {
                    self.walk_pat(case);
                }
            }
            Pat::Paren(p) => self.walk_pat(&p.pat),
            Pat::Reference(r) => self.walk_pat(&r.pat),
            Pat::Type(t) => self.walk_pat(&t.pat),
            Pat::Slice(s) => {
                for elem in &s.elems {
                    self.walk_pat(elem);
                }
            }
            Pat::Ident(i) => {
                if let Some((_, sub)) = &i.subpat {
                    self.walk_pat(sub);
                }
            }
            _ => {}
        }
    }

    fn walk_expr(&mut self, expr: &Expr, ctx: Ctx) {
        match expr {
            Expr::Field(f) => {
                let member = match &f.member {
                    syn::Member::Named(ident) => ident.to_string(),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                let line = f.member.span().start().line;
                if let Some(receiver) = receiver_expr(&f.base) {
                    self.ex.push_ref(
                        line,
                        RawRefKind::MemberAccess {
                            receiver,
                            member,
                            is_call: false,
                        },
                        ctx.access(),
                    );
                } else {
                    // Unanalyzable base: keep the member name for the
                    // conservative escape marking.
                    self.ex.push_ref(
                        line,
                        RawRefKind::MemberAccess {
                            receiver: ReceiverExpr::Unknown,
                            member,
                            is_call: false,
                        },
                        ctx.access(),
                    );
                    self.walk_expr(&f.base, Ctx::Read);
                }
            }
            Expr::MethodCall(mc) => {
                let line = mc.method.span().start().line;
                let receiver = receiver_expr(&mc.receiver).unwrap_or(ReceiverExpr::Unknown);
                self.ex.push_ref(
                    line,
                    RawRefKind::MemberAccess {
                        receiver,
                        member: mc.method.to_string(),
                        is_call: true,
                    },
                    AccessMode::CopyOrRead,
                );
                self.walk_expr(&mc.receiver, Ctx::MethodReceiver);
                for arg in &mc.args {
                    self.walk_expr(arg, Ctx::Read);
                }
            }
            Expr::Call(call) => {
                match call.func.as_ref() {
                    Expr::Path(p) => {
                        let segments = path_segments(&p.path);
                        let line = p.path.span().start().line;
                        if !(segments.len() == 1 && segments[0] == "Self") {
                            self.ex
                                .push_ref(line, RawRefKind::Path(segments), AccessMode::CopyOrRead);
                            if let Some(raw) = self.ex.summary.refs.last_mut() {
                                raw.last_argument_zero = call
                                    .args
                                    .last()
                                    .is_some_and(is_zero_literal);
                            }
                        }
                    }
                    other => self.walk_expr(other, Ctx::Read),
                }
                for arg in &call.args {
                    self.walk_expr(arg, Ctx::Read);
                }
            }
            Expr::Struct(st) => {
                let segments = path_segments(&st.path);
                let line = st.path.span().start().line;
                self.ex
                    .push_ref(line, RawRefKind::Path(segments.clone()), AccessMode::CopyOrRead);
                for field in &st.fields {
                    if let syn::Member::Named(ident) = &field.member {
                        self.ex.push_ref(
                            ident.span().start().line,
                            RawRefKind::StructField {
                                type_path: segments.clone(),
                                field: ident.to_string(),
                            },
                            AccessMode::Work,
                        );
                    }
                    self.walk_expr(&field.expr, Ctx::Read);
                }
                if let Some(rest) = &st.rest {
                    self.walk_expr(rest, Ctx::Read);
                }
            }
            Expr::Path(p) => {
                let segments = path_segments(&p.path);
                if segments.len() == 1 && (segments[0] == "self" || segments[0] == "Self") {
                    return;
                }
                let line = p.path.span().start().line;
                self.ex
                    .push_ref(line, RawRefKind::Path(segments), AccessMode::CopyOrRead);
            }
            Expr::Reference(r) => {
                let ctx = if r.mutability.is_some() {
                    Ctx::BorrowMut
                } else {
                    Ctx::BorrowShared
                };
                self.walk_expr(&r.expr, ctx);
            }
            Expr::Assign(a) => {
                self.walk_expr(&a.left, Ctx::AssignLhs);
                self.walk_expr(&a.right, Ctx::Read);
            }
            Expr::Index(i) => {
                self.walk_expr(&i.expr, Ctx::IndexBase);
                self.walk_expr(&i.index, Ctx::Read);
            }
            Expr::Paren(p) => self.walk_expr(&p.expr, ctx),
            Expr::Group(g) => self.walk_expr(&g.expr, ctx),
            Expr::Binary(b) => {
                self.walk_expr(&b.left, Ctx::Read);
                self.walk_expr(&b.right, Ctx::Read);
            }
            Expr::Unary(u) => {
                self.walk_expr(&u.expr, Ctx::Read);
            }
            Expr::Cast(c) => {
                self.walk_expr(&c.expr, Ctx::Read);
                self.walk_type_cast_ref(&c.ty);
            }
            Expr::If(i) => {
                self.walk_expr(&i.cond, Ctx::Read);
                self.walk_block(&i.then_branch);
                if let Some((_, else_branch)) = &i.else_branch {
                    self.walk_expr(else_branch, Ctx::Read);
                }
            }
            Expr::Match(m) => {
                self.walk_expr(&m.expr, Ctx::Read);
                for arm in &m.arms {
                    self.walk_pat(&arm.pat);
                    if let Some((_, guard)) = &arm.guard {
                        self.walk_expr(guard, Ctx::Read);
                    }
                    self.walk_expr(&arm.body, Ctx::Read);
                }
            }
            Expr::While(w) => {
                self.walk_expr(&w.cond, Ctx::Read);
                self.walk_block(&w.body);
            }
            Expr::ForLoop(f) => {
                self.walk_pat(&f.pat);
                self.walk_expr(&f.expr, Ctx::Read);
                self.walk_block(&f.body);
            }
            Expr::Loop(l) => {
                self.walk_block(&l.body);
            }
            Expr::Block(b) => self.walk_block(&b.block),
            Expr::Return(r) => {
                if let Some(e) = &r.expr {
                    self.walk_expr(e, Ctx::Read);
                }
            }
            Expr::Await(a) => self.walk_expr(&a.base, Ctx::Read),
            Expr::Try(t) => self.walk_expr(&t.expr, Ctx::Read),
            Expr::Macro(m) => self.walk_macro_exprs(&m.mac),
            Expr::Closure(c) => {
                self.walk_expr(&c.body, Ctx::Read);
            }
            Expr::TryBlock(t) => self.walk_block(&t.block),
            Expr::Let(l) => {
                self.walk_pat(&l.pat);
                self.walk_expr(&l.expr, Ctx::Read);
            }
            Expr::Repeat(r) => {
                self.walk_expr(&r.expr, Ctx::Read);
                self.walk_expr(&r.len, Ctx::Read);
            }
            Expr::Array(a) => {
                for elem in &a.elems {
                    self.walk_expr(elem, Ctx::Read);
                }
            }
            Expr::Tuple(t) => {
                for elem in &t.elems {
                    self.walk_expr(elem, Ctx::Read);
                }
            }
            Expr::Range(r) => {
                if let Some(start) = &r.start {
                    self.walk_expr(start, Ctx::Read);
                }
                if let Some(end) = &r.end {
                    self.walk_expr(end, Ctx::Read);
                }
            }
            _ => {}
        }
    }

    fn walk_type_cast_ref(&mut self, ty: &Type) {
        // A cast's target type is a type-position reference.
        self.ex.walk_type_refs(ty);
    }
}

/// Receiver expression for a member access base, if analyzable.
fn receiver_expr(expr: &Expr) -> Option<ReceiverExpr> {
    match expr {
        Expr::Path(p) => {
            let segments = path_segments(&p.path);
            if segments.len() == 1 && segments[0] == "self" {
                Some(ReceiverExpr::SelfValue)
            } else if segments.len() == 1 {
                Some(ReceiverExpr::Local(segments[0].clone()))
            } else {
                Some(ReceiverExpr::Path(segments))
            }
        }
        Expr::Field(f) => {
            let member = match &f.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };
            let base = receiver_expr(&f.base)?;
            match base {
                ReceiverExpr::FieldChain {
                    base: inner,
                    mut fields,
                } => {
                    fields.push(member);
                    Some(ReceiverExpr::FieldChain { base: inner, fields })
                }
                other => Some(ReceiverExpr::FieldChain {
                    base: Box::new(other),
                    fields: vec![member],
                }),
            }
        }
        Expr::Reference(r) => receiver_expr(&r.expr),
        Expr::Paren(p) => receiver_expr(&p.expr),
        Expr::MethodCall(mc) => {
            let receiver = receiver_expr(&mc.receiver)?;
            Some(ReceiverExpr::CallResult {
                callee: Box::new(CalleeExpr::Method {
                    receiver,
                    method: mc.method.to_string(),
                }),
            })
        }
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(p) => Some(ReceiverExpr::CallResult {
                callee: Box::new(CalleeExpr::Path(path_segments(&p.path))),
            }),
            _ => None,
        },
        _ => None,
    }
}

/// `let x = <init>`: how the bound value is made.
fn init_expr(expr: &Expr) -> Option<InitExpr> {
    match expr {
        Expr::Struct(st) => Some(InitExpr::StructLiteral(path_segments(&st.path))),
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(p) => Some(InitExpr::Call(CalleeExpr::Path(path_segments(&p.path)))),
            Expr::Field(f) => {
                let method = match &f.member {
                    syn::Member::Named(ident) => ident.to_string(),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                let receiver = receiver_expr(&f.base)?;
                Some(InitExpr::Call(CalleeExpr::Method { receiver, method }))
            }
            _ => None,
        },
        Expr::MethodCall(mc) => {
            let receiver = receiver_expr(&mc.receiver)?;
            Some(InitExpr::Call(CalleeExpr::Method {
                receiver,
                method: mc.method.to_string(),
            }))
        }
        Expr::Field(f) => {
            let member = match &f.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };
            let base = receiver_expr(&f.base)?;
            match base {
                ReceiverExpr::FieldChain { base, mut fields } => {
                    fields.push(member);
                    Some(InitExpr::FieldChain { base: *base, fields })
                }
                other => Some(InitExpr::FieldChain {
                    base: other,
                    fields: vec![member],
                }),
            }
        }
        Expr::Path(p) => {
            let segments = path_segments(&p.path);
            if segments.len() == 1 {
                Some(InitExpr::Var(segments[0].clone()))
            } else {
                None
            }
        }
        Expr::Reference(r) => init_expr(&r.expr),
        Expr::Paren(p) => init_expr(&p.expr),
        _ => None,
    }
}

/// A function whose body is exactly one call of another function, passing
/// its parameters on: `fn push(&mut self, x: T) { self.inner.push(x) }`.
fn forwarding_candidate(block: &syn::Block) -> Option<ForwardingCandidate> {
    let tail = single_tail_expr(block)?;
    let (callee, self_fields) = match tail {
        Expr::Call(call) => match call.func.as_ref() {
            Expr::Path(p) => {
                let segments = path_segments(&p.path);
                if !pass_args(&call.args) {
                    return None;
                }
                (CalleeExpr::Path(segments), Vec::new())
            }
            Expr::Field(f) => {
                let method = match &f.member {
                    syn::Member::Named(ident) => ident.to_string(),
                    syn::Member::Unnamed(index) => index.index.to_string(),
                };
                let (receiver, fields) = self_chain(&f.base)?;
                if !pass_args(&call.args) {
                    return None;
                }
                (
                    CalleeExpr::Method { receiver, method },
                    fields,
                )
            }
            _ => return None,
        },
        Expr::MethodCall(mc) => {
            let (receiver, fields) = self_chain(&mc.receiver).unwrap_or_else(|| {
                (
                    receiver_expr(&mc.receiver).unwrap_or(ReceiverExpr::Unknown),
                    Vec::new(),
                )
            });
            if matches!(receiver, ReceiverExpr::Unknown) || !pass_args(&mc.args) {
                return None;
            }
            (
                CalleeExpr::Method {
                    receiver,
                    method: mc.method.to_string(),
                },
                fields,
            )
        }
        _ => return None,
    };
    Some(ForwardingCandidate { callee, self_fields })
}

/// `receiver` as a chain of fields on `self`, if that is its shape:
/// `self.inner` gives `(SelfValue, ["inner"])`.
fn self_chain(expr: &Expr) -> Option<(ReceiverExpr, Vec<String>)> {
    match receiver_expr(expr)? {
        ReceiverExpr::SelfValue => Some((ReceiverExpr::SelfValue, Vec::new())),
        ReceiverExpr::FieldChain { base, fields } => match *base {
            ReceiverExpr::SelfValue => Some((ReceiverExpr::SelfValue, fields)),
            _ => None,
        },
        _ => None,
    }
}

/// Whether every call argument only passes a parameter, a `self` field, or a
/// literal through, without computing.
fn pass_args(args: &Punctuated<Expr, syn::token::Comma>) -> bool {
    args.iter().all(|arg| match arg {
        Expr::Path(_) => true,
        Expr::Field(_) => true,
        Expr::Lit(_) => true,
        Expr::Reference(r) => matches!(r.expr.as_ref(), Expr::Path(_) | Expr::Field(_)),
        Expr::Paren(p) => matches!(p.expr.as_ref(), Expr::Path(_) | Expr::Field(_) | Expr::Lit(_)),
        _ => false,
    })
}

/// The block's single meaningful expression, if that is all it holds.
fn single_tail_expr(block: &syn::Block) -> Option<&Expr> {
    let mut tail = None;
    for stmt in &block.stmts {
        match stmt {
            syn::Stmt::Expr(expr, _) => {
                if tail.is_some() {
                    return None;
                }
                tail = Some(expr);
            }
            syn::Stmt::Local(_) | syn::Stmt::Item(_) | syn::Stmt::Macro(_) => return None,
        }
    }
    tail
}

/// A method that only hands out or overwrites fields of its own type,
/// computing nothing: every statement is a `self`-field operation (or a
/// plain return of one), with at most parameters indexing into them.
fn accessor_candidate(
    block: &syn::Block,
    fn_id: LocalDeclId,
    extractor: &Extractor,
) -> Option<AccessorCandidate> {
    let decl = extractor
        .summary
        .decls
        .iter()
        .find(|d| d.local_id == fn_id)?;
    if !decl.takes_self {
        return None;
    }
    let sig = decl.signature.as_ref()?;
    let mut ops: Vec<AccessorFieldOp> = Vec::new();
    let mut any_write = false;
    let mut ok = true;
    for stmt in &block.stmts {
        if !accessor_stmt(stmt, &mut ops, &mut any_write) {
            ok = false;
            break;
        }
    }
    if !ok || ops.is_empty() {
        return None;
    }
    let takes_self_by_value = sig_takes_self_by_value(fn_id, extractor);
    let returns_copies = decl.self_is_shared_ref
        && !any_write
        && sig.return_type.as_ref().is_some_and(|ty| {
            !ty.is_shared_ref && !ty.is_mut_ref && !ty.path.is_empty()
        });
    let lends_to_write = sig.return_type.as_ref().is_some_and(|ty| ty.is_mut_ref);
    Some(AccessorCandidate {
        ops,
        takes_self_by_value,
        returns_copies,
        lends_to_write,
    })
}

fn sig_takes_self_by_value(fn_id: LocalDeclId, extractor: &Extractor) -> bool {
    let Some(decl) = extractor
        .summary
        .decls
        .iter()
        .find(|d| d.local_id == fn_id)
    else {
        return false;
    };
    decl.takes_self && decl.takes_self_by_value
}

/// One statement of an accessor body: only `self`-field operations are
/// allowed. Records the ops it sees.
fn accessor_stmt(
    stmt: &syn::Stmt,
    ops: &mut Vec<AccessorFieldOp>,
    any_write: &mut bool,
) -> bool {
    match stmt {
        syn::Stmt::Expr(expr, _) => accessor_expr(expr, ops, any_write),
        _ => false,
    }
}

/// Shape-checked expression of an accessor body: `self` field ops and
/// literals only (parameters may appear as indices).
fn accessor_expr(
    expr: &Expr,
    ops: &mut Vec<AccessorFieldOp>,
    any_write: &mut bool,
) -> bool {
    match expr {
        Expr::Field(f) => {
            if !matches!(f.base.as_ref(), Expr::Path(p) if p.path.is_ident("self")) {
                return false;
            }
            let member = match &f.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };
            push_op(ops, member, false, false, false);
            true
        }
        Expr::Reference(r) => {
            let Expr::Field(f) = r.expr.as_ref() else {
                return false;
            };
            if !matches!(f.base.as_ref(), Expr::Path(p) if p.path.is_ident("self")) {
                return false;
            }
            let member = match &f.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };
            let lent = r.mutability.is_some();
            push_op(ops, member, lent, r.mutability.is_none(), false);
            if lent {
                *any_write = true;
            }
            true
        }
        Expr::Assign(a) => {
            let Expr::Field(f) = a.left.as_ref() else {
                return false;
            };
            if !matches!(f.base.as_ref(), Expr::Path(p) if p.path.is_ident("self")) {
                return false;
            }
            let member = match &f.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };
            push_op(ops, member, true, false, true);
            *any_write = true;
            // The assigned value must not compute anything.
            matches!(
                a.right.as_ref(),
                Expr::Path(_) | Expr::Lit(_) | Expr::Reference(_) | Expr::Call(_)
            )
        }
        Expr::Index(i) => {
            // `self.v[i]` — reaching into the field; the index may be a
            // parameter or a literal.
            let Expr::Field(f) = i.expr.as_ref() else {
                return false;
            };
            if !matches!(f.base.as_ref(), Expr::Path(p) if p.path.is_ident("self")) {
                return false;
            }
            let member = match &f.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };
            push_op(ops, member, true, false, false);
            matches!(i.index.as_ref(), Expr::Path(_) | Expr::Lit(_))
        }
        Expr::MethodCall(mc) => {
            // `self.f.read_method()` — the field is lent unless it is scalar.
            let Expr::Field(f) = mc.receiver.as_ref() else {
                return false;
            };
            if !matches!(f.base.as_ref(), Expr::Path(p) if p.path.is_ident("self")) {
                return false;
            }
            let member = match &f.member {
                syn::Member::Named(ident) => ident.to_string(),
                syn::Member::Unnamed(index) => index.index.to_string(),
            };
            push_op(ops, member, true, false, false);
            mc.args
                .iter()
                .all(|arg| matches!(arg, Expr::Path(_) | Expr::Lit(_)))
        }
        Expr::Call(call) => {
            // A setter's argument may be a parameter: `self.set(v) { self.v = f(v) }`
            // is only an accessor when the callee computes nothing — a call
            // computes, so veto.
            let _ = call;
            false
        }
        Expr::Return(r) => match &r.expr {
            Some(expr) => accessor_expr(expr, ops, any_write),
            None => true,
        },
        Expr::Paren(p) => accessor_expr(&p.expr, ops, any_write),
        Expr::Path(_) | Expr::Lit(_) => true,
        _ => false,
    }
}

fn push_op(
    ops: &mut Vec<AccessorFieldOp>,
    field_name: String,
    is_lent_or_written: bool,
    is_shared_borrow: bool,
    is_write: bool,
) {
    ops.push(AccessorFieldOp {
        field_name,
        is_lent_or_written,
        is_shared_borrow,
        is_write,
    });
}

// ------------------------------------------------------------ small helpers

fn path_segments(path: &syn::Path) -> Vec<String> {
    path.segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect()
}

fn type_expr(ty: &Type) -> Option<TypeExpr> {
    match ty {
        Type::Path(tp) => {
            let mut expr = TypeExpr::from_path(path_segments(&tp.path));
            expr.args = tp
                .path
                .segments
                .last()
                .map(|seg| match &seg.arguments {
                    syn::PathArguments::AngleBracketed(args) => args
                        .args
                        .iter()
                        .filter_map(|a| match a {
                            syn::GenericArgument::Type(t) => type_expr(t),
                            syn::GenericArgument::Const(_) => Some(TypeExpr::from_path(Vec::new())),
                            _ => None,
                        })
                        .collect(),
                    _ => Vec::new(),
                })
                .unwrap_or_default();
            Some(expr)
        }
        Type::Reference(r) => {
            let mut expr = type_expr(&r.elem)?;
            if r.mutability.is_some() {
                expr.is_mut_ref = true;
            } else {
                expr.is_shared_ref = true;
            }
            Some(expr)
        }
        Type::Tuple(t) if t.elems.is_empty() => Some(TypeExpr::from_path(Vec::new())),
        Type::Tuple(t) => {
            let mut expr = TypeExpr::from_path(Vec::new());
            expr.args = t.elems.iter().filter_map(type_expr).collect();
            Some(expr)
        }
        Type::Slice(s) => {
            let mut expr = TypeExpr::from_path(Vec::new());
            expr.args = type_expr(&s.elem).into_iter().collect();
            Some(expr)
        }
        Type::Array(a) => {
            let mut expr = TypeExpr::from_path(Vec::new());
            expr.args = type_expr(&a.elem).into_iter().collect();
            Some(expr)
        }
        Type::Paren(p) => type_expr(&p.elem),
        Type::Group(g) => type_expr(&g.elem),
        Type::TraitObject(t) => {
            let mut expr = TypeExpr::from_path(Vec::new());
            expr.args = t
                .bounds
                .iter()
                .filter_map(|b| match b {
                    syn::TypeParamBound::Trait(b) => Some(TypeExpr::from_path(path_segments(&b.path))),
                    _ => None,
                })
                .collect();
            Some(expr)
        }
        _ => None,
    }
}

/// Only the path of a type (used for `impl Trait` targets).
fn type_expr_path(path: &syn::Path) -> TypeExpr {
    TypeExpr::from_path(path_segments(path))
}

fn pattern_name(pat: &Pat) -> String {
    match pat {
        Pat::Ident(pi) => pi.ident.to_string(),
        Pat::Reference(r) => pattern_name(&r.pat),
        _ => String::new(),
    }
}

fn is_exported(vis: &syn::Visibility) -> bool {
    !matches!(vis, syn::Visibility::Inherited)
}

/// A marker-type field: `PhantomData` or `PhantomPinned` holds nothing.
fn holds_nothing(ty: &TypeExpr) -> bool {
    ty.path
        .last()
        .is_some_and(|name| name == "PhantomData" || name == "PhantomPinned")
}

fn is_cfg_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        if !attr.path().is_ident("cfg") {
            return false;
        }
        match &attr.meta {
            syn::Meta::List(list) => list.tokens.to_string().trim() == "test",
            _ => false,
        }
    })
}

fn is_test_fn(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "test")
    })
}

/// `#[tokio::test(start_paused = true)]` and the like: a fake clock stands in
/// for the code the attribute marks.
fn is_clock_paused(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|attr| {
        attr.path()
            .segments
            .last()
            .is_some_and(|s| s.ident == "test")
            && matches!(&attr.meta, syn::Meta::List(list) if list.tokens.to_string().contains("start_paused"))
    })
}

/// A literal zero (`0`, `0u64`): a wait of zero, which only yields.
fn is_zero_literal(expr: &Expr) -> bool {
    match expr {
        Expr::Lit(lit) => match &lit.lit {
            syn::Lit::Int(int) => int.base10_digits() == "0",
            _ => false,
        },
        _ => false,
    }
}

/// Names that mark test code even without `#[cfg(test)]`.
fn is_test_module_name(name: &str) -> bool {
    name == "tests" || name == "test" || name.ends_with("_tests") || name.starts_with("test_")
}
