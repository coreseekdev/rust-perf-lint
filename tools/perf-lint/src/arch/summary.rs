//! Pure, per-file syntax extraction summary produced by the `syn`-based
//! extractor. Contains zero AST lifetimes or cross-file pointers, so
//! extraction is a pure function of one file's source. Adapted from
//! deslop-please's FileSummary (deterministic-machines/deslop-please, MIT).

use super::model::ItemKind;

/// File-local identifier for a declaration inside a [`FileSummary`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalDeclId(pub u32);

/// File-local identifier for an inline module declared inside a file
/// (`mod inner { ... }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocalModId(pub u32);

/// Which module scope inside a file an import/declaration/reference lives in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ModuleScope {
    /// The file's own root module (the module its path places it in).
    FileRoot,
    /// An inline module declared within this file.
    Inline(LocalModId),
}

#[derive(Debug, Clone)]
pub struct InlineModuleDecl {
    pub parent: ModuleScope,
    pub name: String,
    pub is_test: bool,
}

#[derive(Debug, Clone)]
pub struct FileSummary {
    /// Workspace-relative, `/`-separated label for diagnostics.
    pub label: String,
    /// Crate name this file belongs to.
    pub package: String,
    /// Module path within the crate (`[]` = crate root).
    pub module_path: Vec<String>,
    pub is_test: bool,
    pub lines: usize,
    pub inline_modules: Vec<InlineModuleDecl>,
    pub imports: Vec<RawImport>,
    pub decls: Vec<ItemDecl>,
    pub refs: Vec<RawRef>,
}

#[derive(Debug, Clone)]
pub struct RawImport {
    pub scope: ModuleScope,
    /// Rust module path segments (`["crate", "kinds", "Kind"]`).
    pub path_segments: Vec<String>,
    pub kind: ImportKind,
}

#[derive(Debug, Clone)]
pub enum ImportKind {
    /// Named symbol import: `use a::b::Foo as Bar`.
    Named { name: String, alias: Option<String> },
    /// Namespace/module import: `use a::b`, `use a::b as ns`.
    Namespace { alias: String },
    /// Wildcard import: `use a::b::*`.
    Glob,
}

/// Simplified type expression extracted from signatures/annotations for
/// local type propagation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeExpr {
    /// Primary path segments of the outermost type (`["Queue"]`, `["crate", "q", "Queue"]`).
    pub path: Vec<String>,
    /// Generic type arguments.
    pub args: Vec<TypeExpr>,
    /// Written as a shared reference (`&T`).
    pub is_shared_ref: bool,
    /// Written as a mutable reference (`&mut T`).
    pub is_mut_ref: bool,
}

impl TypeExpr {
    pub fn from_path(path: Vec<String>) -> Self {
        Self {
            path,
            args: Vec::new(),
            is_shared_ref: false,
            is_mut_ref: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParamDecl {
    pub name: String,
    pub ty: Option<TypeExpr>,
}

#[derive(Debug, Clone)]
pub struct FunctionSig {
    pub params: Vec<ParamDecl>,
    pub return_type: Option<TypeExpr>,
}

#[derive(Debug, Clone)]
pub struct ItemDecl {
    pub local_id: LocalDeclId,
    pub scope: ModuleScope,
    /// Bare name (`Queue`, `push`, `items`). For `ItemKind::Impl`, the target name.
    pub name: String,
    pub kind: ItemKind,
    /// Enclosing type/impl/variant declaration in the same file, if any.
    pub parent_decl: Option<LocalDeclId>,
    /// For `ItemKind::Impl`: the type being implemented.
    pub impl_target: Option<TypeExpr>,
    /// For `ItemKind::Impl`: `Some(...)` for `impl Trait for Type`.
    pub impl_trait: Option<TypeExpr>,
    pub is_exported: bool,
    pub takes_self: bool,
    /// True when the receiver is `self` by value, not a reference.
    pub takes_self_by_value: bool,
    /// True when the method's receiver is immutable (`&self`).
    pub self_is_shared_ref: bool,
    pub holds_nothing: bool,
    pub is_test: bool,
    /// The declaration's own line in its file (1-based), for diagnostics.
    pub line: usize,
    /// Marked with a fake clock (`#[tokio::test(start_paused = true)]`), so
    /// real-clock uses written inside it are left out of `time-in-test`.
    pub clock_paused: bool,
    /// Declared type for `Field` or `Constant`.
    pub type_annotation: Option<TypeExpr>,
    /// Signature for `Function`.
    pub signature: Option<FunctionSig>,
    /// Body analysis summary for `Function`.
    pub body_summary: Option<FunctionBodySummary>,
}

#[derive(Debug, Clone)]
pub struct LocalBinding {
    pub name: String,
    pub declared_type: Option<TypeExpr>,
    pub init: Option<InitExpr>,
}

#[derive(Debug, Clone)]
pub enum InitExpr {
    StructLiteral(Vec<String>),
    Call(CalleeExpr),
    FieldChain {
        base: ReceiverExpr,
        fields: Vec<String>,
    },
    Var(String),
}

/// Receiver of a member access or method call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiverExpr {
    /// `self`.
    SelfValue,
    /// Local variable or parameter name (`q`).
    Local(String),
    /// Path/static receiver (`Queue`, `crate::q::Queue`).
    Path(Vec<String>),
    /// Chained field access (`self.ring`, `q.inner.buf`).
    FieldChain {
        base: Box<ReceiverExpr>,
        fields: Vec<String>,
    },
    /// Result of a call (`create_queue()`, `q.ring()`).
    CallResult { callee: Box<CalleeExpr> },
    /// Unanalyzable complex expression.
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CalleeExpr {
    Path(Vec<String>),
    Method {
        receiver: ReceiverExpr,
        method: String,
    },
}

#[derive(Debug, Clone)]
pub struct ForwardingCandidate {
    pub callee: CalleeExpr,
    /// Field names traversed on `self` as receiver (`["inner"]` for `self.inner.push(x)`).
    pub self_fields: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct AccessorFieldOp {
    pub field_name: String,
    /// True if written/mutably-lent/method-called; false if only copied or shared-borrowed.
    pub is_lent_or_written: bool,
    /// True if the body took a shared borrow (`&self.field`).
    pub is_shared_borrow: bool,
    /// True if overwritten (`self.x = val`).
    pub is_write: bool,
}

#[derive(Debug, Clone)]
pub struct AccessorCandidate {
    pub ops: Vec<AccessorFieldOp>,
    /// True if the method takes `self` by value (giving or taking fields whole).
    pub takes_self_by_value: bool,
    /// True if the method takes `&self`, returns a type that points nowhere,
    /// and neither writes nor calls a parameter (`fn get(&self, i: usize) -> u32 { self.v[i] }`).
    pub returns_copies: bool,
    /// True if the body overwrites through interior mutability, calls a
    /// parameter, or returns a mutable borrow, guard, or raw pointer.
    pub lends_to_write: bool,
}

#[derive(Debug, Clone, Default)]
pub struct FunctionBodySummary {
    pub locals: Vec<LocalBinding>,
    pub forwarding_candidate: Option<ForwardingCandidate>,
    pub accessor_candidate: Option<AccessorCandidate>,
}

/// Pure syntactic access context at a member/field reference site.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMode {
    /// Plain value read / copy (`let x = q.count`, `q.x + 1`).
    CopyOrRead,
    /// Shared read-only borrow (`&q.name`).
    SharedBorrow,
    /// Non-mutating method call on the field (`q.x.foo()`).
    MethodCall,
    /// Write, `&mut` borrow, indexing, mutating call, or reaching into the field.
    Work,
}

#[derive(Debug, Clone)]
pub enum RawRefKind {
    /// Path or identifier reference: `Queue`, `Queue::new`, `crate::a::foo`, `helper`.
    Path(Vec<String>),
    /// Member/field/method access: `q.items`, `q.push(...)`, `self.inner`.
    MemberAccess {
        receiver: ReceiverExpr,
        member: String,
        is_call: bool,
    },
    /// A field of a struct literal: `Queue { items: .. }` — `items` of `Queue`.
    StructField { type_path: Vec<String>, field: String },
}

#[derive(Debug, Clone)]
pub struct RawRef {
    pub line: usize,
    pub scope: ModuleScope,
    pub holder: Option<LocalDeclId>,
    pub kind: RawRefKind,
    pub access: AccessMode,
    pub is_test: bool,
    /// The call's last argument is a literal zero (`sleep(0)` only yields).
    pub last_argument_zero: bool,
}
