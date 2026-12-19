use std::cell::OnceCell;

use qbx_fivem_data::Side;
use qbx_lua_syntax::ast::*;
use qbx_lua_syntax::visit::{self, Visitor};
use qbx_lua_syntax::{SmolStr, Span};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::env::builtins;
use crate::scope::{self, Resolution, Resolved};

/// Parts of a file that only run on one side, whatever the manifest says about the file:
/// the branches of `if IsDuplicityVersion() then ... else ... end`, of `lib.context == 'server'`,
/// of `if os then`, which only the server opens unless `os` is a local, or of a local that holds the context as ox_lib's
/// `IsDuplicityVersion() and 'server' or 'client'` does, or a field of a local table built with
/// one, as `context.isServer` of `local context = { isServer = IsDuplicityVersion() }`, the code
/// after `if not IsDuplicityVersion() then return end`, the right side of `IsDuplicityVersion() and ...`, and the
/// `B` of `IsDuplicityVersion() and A or B`, which runs on the client.
#[derive(Debug, Default)]
pub struct SideRegions {
    regions: Vec<(Span, Side)>,
}

impl SideRegions {
    pub fn of(source: &str, chunk: &Chunk) -> Self {
        if !source.contains("IsDuplicityVersion") && !source.contains("lib.context") && !tests_library(source) {
            return Self::default();
        }
        Self::of_chunk(chunk)
    }

    pub fn of_chunk(chunk: &Chunk) -> Self {
        let mut flags = Flags { names: Names::new(chunk) };
        flags.visit_block(&chunk.block);
        Self::find(chunk, flags.names)
    }

    /// Automatic edits require a direct test of the runtime function. A library field,
    /// a variable named like a flag or a possibly false branch value is insufficient.
    pub(crate) fn runtime_guards(chunk: &Chunk, resolution: &Resolution) -> Self {
        let mut names = Names::new(chunk);
        names.runtime_only = Some(resolution);
        Self::find(chunk, names)
    }

    fn find(chunk: &Chunk, names: Names<'_>) -> Self {
        let mut finder = Finder { names, regions: Vec::new() };
        finder.visit_block(&chunk.block);
        Self { regions: finder.regions }
    }

    pub fn is_empty(&self) -> bool {
        self.regions.is_empty()
    }

    /// The side the code at `offset` is restricted to, taken from the innermost guard around it.
    pub fn side_at(&self, offset: u32) -> Option<Side> {
        self.regions
            .iter()
            .filter(|(span, _)| span.start <= offset && offset < span.end)
            .min_by_key(|(span, _)| span.end - span.start)
            .map(|(_, side)| *side)
    }

    pub fn effective(&self, offset: u32, file_side: Option<Side>) -> Option<Side> {
        self.side_at(offset).or(file_side)
    }
}

pub(crate) fn other(side: Side) -> Side {
    match side {
        Side::Client => Side::Server,
        Side::Server => Side::Client,
        Side::Shared => Side::Shared,
    }
}

fn is_duplicity_call(expr: &Expr, resolution: Option<&Resolution>) -> bool {
    match &expr.unparen().kind {
        ExprKind::Call { callee, args, .. } => {
            args.is_empty()
                && matches!(&callee.kind, ExprKind::Name(name) if name.text == "IsDuplicityVersion"
                && resolution.is_none_or(|r| matches!(r.resolve_at(name.span.start), Some(Resolved::Global(_)))))
        }
        _ => false,
    }
}

/// The side of a standard library that only one side opens, such as the server's `os`, which a
/// script tests for to tell the side it runs on.
fn library_side(name: &str) -> Option<Side> {
    builtins().get(name).filter(|global| global.library && global.side != Side::Shared).map(|global| global.side)
}

/// Tells the libraries of one side from the locals that take their names, as the `os` of
/// `local os, x, y = World3dToScreen2d(...)`. The scopes are resolved the first time such a name
/// is tested, which few files do.
struct Libraries<'a> {
    chunk: &'a Chunk,
    resolution: OnceCell<Resolution>,
}

impl Libraries<'_> {
    /// The side of the library that `name` reads, unless a local shadows it there.
    fn side(&self, name: &Name) -> Option<Side> {
        let side = library_side(&name.text)?;
        let resolution = self.resolution.get_or_init(|| scope::resolve(self.chunk));
        matches!(resolution.resolve_at(name.span.start), Some(Resolved::Global(_))).then_some(side)
    }
}

/// Whether `source` may test for such a library: it names one other than to reach a field of it.
fn tests_library(source: &str) -> bool {
    let is_name = |c: char| c.is_alphanumeric() || c == '_';
    builtins().names().filter(|(name, _)| library_side(name).is_some()).any(|(name, _)| {
        source.match_indices(name.as_str()).any(|(at, _)| {
            let rest = &source[at + name.len()..];
            !source[..at].ends_with(is_name)
                && !rest.starts_with(is_name)
                && !rest.trim_start().starts_with(['.', ':', '['])
        })
    })
}

fn context_literal(expr: &Expr) -> Option<Side> {
    match expr.unparen().as_string()?.as_str() {
        "server" => Some(Side::Server),
        "client" => Some(Side::Client),
        _ => None,
    }
}

/// Whether `expr` reads the name of the side the code runs on, `'server'` or `'client'`: from
/// `lib.context`, or from a local or a field of one that `Names` knows holds it.
fn is_context_read(expr: &Expr, names: &Names) -> bool {
    match &expr.unparen().kind {
        ExprKind::Name(name) => names.contexts.contains(&name.text),
        _ => expr
            .unparen()
            .dotted_path()
            .is_some_and(|path| path == "lib.context" || names.contexts.contains(path.as_str())),
    }
}

/// Whether `value` is the name of the side the code runs on, as `IsDuplicityVersion() and 'server'
/// or 'client'` or `lib.context` are.
fn is_context_value(value: &Expr, names: &Names) -> bool {
    if is_context_read(value, names) {
        return true;
    }
    let ExprKind::Binary { op: BinOp::Or, lhs, rhs: otherwise, .. } = &value.unparen().kind else { return false };
    let ExprKind::Binary { op: BinOp::And, lhs: cond, rhs: then, .. } = &lhs.unparen().kind else { return false };
    match (side_when_true(cond, names), context_literal(then), context_literal(otherwise)) {
        (Some((side, true)), Some(then), Some(otherwise)) => then == side && otherwise == other(side),
        _ => false,
    }
}

/// The side on which `cond` is true, and whether it is false everywhere on the other side.
fn side_when_true(cond: &Expr, names: &Names) -> Option<(Side, bool)> {
    let cond = cond.unparen();
    if is_duplicity_call(cond, names.runtime_only) {
        return Some((Side::Server, true));
    }
    if names.runtime_only.is_some()
        && !matches!(cond.kind, ExprKind::Unary { op: UnOp::Not, .. } | ExprKind::Binary { op: BinOp::And, .. })
    {
        return None;
    }
    match &cond.kind {
        ExprKind::Name(name) => {
            names.flags.get(&name.text).copied().or_else(|| names.libraries.side(name)).map(|side| (side, true))
        }
        ExprKind::Field { .. } => names.flags.get(cond.dotted_path()?.as_str()).map(|side| (*side, true)),
        ExprKind::Unary { op: UnOp::Not, expr } => {
            let (side, exact) = side_when_true(expr, names)?;
            exact.then_some((other(side), true))
        }
        ExprKind::Binary { op: op @ (BinOp::Eq | BinOp::Ne), lhs, rhs, .. } => {
            let side = match (is_context_read(lhs, names), is_context_read(rhs, names)) {
                (true, _) => context_literal(rhs)?,
                (_, true) => context_literal(lhs)?,
                _ => return None,
            };
            Some((if *op == BinOp::Eq { side } else { other(side) }, true))
        }
        ExprKind::Binary { op: BinOp::And, lhs, rhs, .. } => {
            let (side, _) = side_when_true(lhs, names).or_else(|| side_when_true(rhs, names))?;
            Some((side, false))
        }
        _ => None,
    }
}

/// The side that runs the `B` of `cond and A or B`, given its `cond and A`: the one where `cond` is
/// false, when it is false everywhere on that side and `A` is not written as `nil` or `false`.
fn fallback_side(lhs: &Expr, names: &Names) -> Option<Side> {
    if names.runtime_only.is_some() {
        return None;
    }
    let ExprKind::Binary { op: BinOp::And, lhs: cond, rhs: then, .. } = &lhs.unparen().kind else { return None };
    if matches!(then.unparen().kind, ExprKind::Nil | ExprKind::False) {
        return None;
    }
    match side_when_true(cond, names)? {
        (side, true) => Some(other(side)),
        _ => None,
    }
}

/// Names such as `local isServer = IsDuplicityVersion()`, and those that hold the name of the side,
/// as `local context = IsDuplicityVersion() and 'server' or 'client'` does.
struct Names<'a> {
    runtime_only: Option<&'a Resolution>,
    flags: FxHashMap<SmolStr, Side>,
    contexts: FxHashSet<SmolStr>,
    libraries: Libraries<'a>,
}

impl<'a> Names<'a> {
    fn new(chunk: &'a Chunk) -> Self {
        Self {
            runtime_only: None,
            flags: FxHashMap::default(),
            contexts: FxHashSet::default(),
            libraries: Libraries { chunk, resolution: OnceCell::new() },
        }
    }
}

struct Flags<'a> {
    names: Names<'a>,
}

impl Flags<'_> {
    fn record(&mut self, name: &SmolStr, value: &Expr) {
        if is_context_value(value, &self.names) {
            self.names.contexts.insert(name.clone());
        } else if let Some((side, true)) = side_when_true(value, &self.names) {
            self.names.flags.insert(name.clone(), side);
        }
    }
}

impl<'ast> Visitor<'ast> for Flags<'_> {
    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::Local { names, exprs, .. } if names.len() == 1 && exprs.len() == 1 => {
                self.record(&names[0].name.text, &exprs[0]);
                if let ExprKind::Table(fields) = &exprs[0].kind {
                    for field in fields {
                        if let TableField::Named { name, value } = field {
                            self.record(&SmolStr::new(format!("{}.{}", names[0].name.text, name.text)), value);
                        }
                    }
                }
            }
            StmtKind::Assign { targets, exprs } if targets.len() == 1 && exprs.len() == 1 => {
                if let ExprKind::Name(name) = &targets[0].kind {
                    self.record(&name.text, &exprs[0]);
                }
            }
            _ => {}
        }
        visit::walk_stmt(self, stmt);
    }
}

struct Finder<'a> {
    names: Names<'a>,
    regions: Vec<(Span, Side)>,
}

impl Finder<'_> {
    /// Puts the libraries that `cond` tests for, as the `os` of `if os then`, on the side that has
    /// them, since testing for one reads nil on the other side.
    fn tested_libraries(&mut self, cond: &Expr) {
        if self.names.runtime_only.is_some() {
            return;
        }
        match &cond.unparen().kind {
            ExprKind::Name(name) => self.regions.extend(self.names.libraries.side(name).map(|side| (name.span, side))),
            ExprKind::Unary { op: UnOp::Not, expr } => self.tested_libraries(expr),
            ExprKind::Binary { op: BinOp::And | BinOp::Or, lhs, rhs, .. } => {
                self.tested_libraries(lhs);
                self.tested_libraries(rhs);
            }
            _ => {}
        }
    }

    /// `if <not this side> then return end`: the side the rest of the block runs on.
    fn guard(&self, stmt: &Stmt) -> Option<Side> {
        let StmtKind::If { branches, else_block: None } = &stmt.kind else { return None };
        let [only] = branches.as_slice() else { return None };
        let leaves = matches!(only.block.stmts.last(), Some(Stmt { kind: StmtKind::Return(_), .. }));
        match side_when_true(&only.cond, &self.names) {
            Some((side, true)) if leaves => Some(other(side)),
            _ => None,
        }
    }
}

impl<'ast> Visitor<'ast> for Finder<'_> {
    fn visit_block(&mut self, block: &'ast Block) {
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
            if let Some(side) = self.guard(stmt) {
                self.regions.push((Span { start: stmt.span.end, end: block.span.end.max(stmt.span.end) }, side));
            }
        }
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        if let StmtKind::If { branches, else_block } = &stmt.kind {
            let mut excluded = Vec::new();
            let else_start = else_block.as_ref().map(|block| block.span.start.min(stmt.span.end));
            for (index, branch) in branches.iter().enumerate() {
                self.tested_libraries(&branch.cond);
                let Some((side, exact)) = side_when_true(&branch.cond, &self.names) else { continue };
                // Measured between the keywords so half-typed code inside the branch still counts.
                let next = branches.get(index + 1).map(|b| b.keyword_span.start);
                let end = next.or(else_start).unwrap_or(stmt.span.end);
                self.regions.push((Span { start: branch.cond.span.end, end: end.max(branch.cond.span.end) }, side));
                if exact {
                    excluded.push(side);
                }
            }
            if let (Some(start), [side]) = (else_start, excluded.as_slice()) {
                self.regions.push((Span { start, end: stmt.span.end }, other(*side)));
            }
        }
        visit::walk_stmt(self, stmt);
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        match &expr.kind {
            // The right side of `isServer and os.time()` only runs where the left side is true.
            ExprKind::Binary { op: BinOp::And, lhs, rhs, .. } => {
                self.tested_libraries(lhs);
                if let Some((side, _)) = side_when_true(lhs, &self.names) {
                    self.regions.push((rhs.span, side));
                }
            }
            ExprKind::Binary { op: BinOp::Or, lhs, rhs, .. } => {
                if let Some(side) = fallback_side(lhs, &self.names) {
                    self.regions.push((rhs.span, side));
                }
            }
            _ => {}
        }
        visit::walk_expr(self, expr);
    }
}
