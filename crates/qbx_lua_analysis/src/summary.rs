use std::sync::Arc;

use qbx_fivem_data::Side;
use qbx_lua_syntax::ast::*;
use qbx_lua_syntax::visit::{self, Visitor};
use qbx_lua_syntax::{Comment, SmolStr, Span};
use qbx_luacats::types::{FunType, Type};

use crate::env::is_meta_file;
use rustc_hash::FxHashMap;

use crate::scope::{GlobalRefKind, LocalId, Resolution, Resolved, MAIN_CHUNK};
use crate::side_guard::SideRegions;
use crate::signature::{defined, doc_aliases, doc_extensions, global_aliases, global_key, member_path, undocumented};

#[derive(Clone, Debug)]
pub struct GlobalDef {
    pub name: SmolStr,
    pub span: Span,
    pub is_function: bool,
    pub at_file_scope: bool,
}

/// A value assigned to a global or to a field of a global table.
#[derive(Clone, Debug)]
pub struct FunctionDef {
    /// Dotted path of the global or field, e.g. `Notify` or `Utils.round`.
    pub path: SmolStr,
    /// `None` when the value is not a function. A function whose doc comment says nothing about its
    /// parameters has them without types.
    pub signature: Option<Arc<FunType>>,
    /// The side a guard such as `if IsDuplicityVersion() then` restricts the definition to, whatever
    /// side the file runs on.
    pub side: Option<Side>,
}

/// What a file contributes to the shared global environment of its resource.
#[derive(Clone, Debug, Default)]
pub struct FileSummary {
    pub global_defs: Vec<GlobalDef>,
    /// `(table, field)` pairs assigned on global tables, e.g. `function table.contains() end`.
    pub global_field_defs: Vec<(SmolStr, SmolStr)>,
    /// Files of other resources loaded at runtime, as `@resource/path.lua` import patterns:
    /// `lib.load('@qbx_core.modules.lib')` or `require '@ox_lib.imports.callback.client'`.
    pub module_imports: Vec<SmolStr>,
    /// Every assignment to a global or a field of a global table, with the signature of functions.
    pub functions: Vec<FunctionDef>,
    /// `@alias` declarations, which decide whether a parameter of that type may be left out.
    pub aliases: Vec<(SmolStr, Type)>,
    /// The signatures `---@extend` lines add to the functions of the globals and global table fields
    /// at their dotted paths. They count beside the definitions of a function, never instead of them.
    pub extensions: Vec<(SmolStr, Arc<FunType>)>,
    /// Whether a `---@meta` line marks it as a definition file, which declares what other code defines.
    pub meta: bool,
}

/// The `@resource/file.lua` import a `lib.load`/`require` module name refers to.
pub fn module_import_pattern(module: &str) -> Option<SmolStr> {
    let rest = module.strip_prefix('@')?;
    if rest.is_empty() || rest.starts_with(['.', '/']) {
        return None;
    }
    let mut path = if rest.contains('/') { rest.to_string() } else { rest.replace('.', "/") };
    if !path.ends_with(".lua") {
        path.push_str(".lua");
    }
    Some(SmolStr::new(format!("@{path}")))
}

pub fn summarize(source: &str, chunk: &Chunk, resolution: &Resolution) -> FileSummary {
    let global_defs = resolution
        .globals
        .iter()
        .filter(|g| g.is_definition())
        .map(|g| GlobalDef {
            name: g.name.clone(),
            span: g.span,
            is_function: g.kind == GlobalRefKind::FunctionDecl,
            at_file_scope: g.func == MAIN_CHUNK,
        })
        .collect();
    let mut collector = FieldDefs {
        source,
        comments: &chunk.comments,
        resolution,
        out: Vec::new(),
        env_defs: Vec::new(),
        module_imports: Vec::new(),
        functions: Vec::new(),
        aliases: FxHashMap::default(),
        regions: SideRegions::of(source, chunk),
        depth: 0,
    };
    collector.visit_block(&chunk.block);
    let mut global_defs: Vec<GlobalDef> = global_defs;
    global_defs.extend(collector.env_defs);
    FileSummary {
        global_defs,
        global_field_defs: collector.out,
        module_imports: collector.module_imports,
        functions: collector.functions,
        aliases: doc_aliases(source, &chunk.comments),
        extensions: doc_extensions(source, &chunk.comments),
        meta: is_meta_file(source, chunk),
    }
}

struct FieldDefs<'a> {
    source: &'a str,
    comments: &'a [Comment],
    resolution: &'a Resolution,
    out: Vec<(SmolStr, SmolStr)>,
    env_defs: Vec<GlobalDef>,
    module_imports: Vec<SmolStr>,
    functions: Vec<FunctionDef>,
    /// Locals that stand for a global table, as `F` of `local F = PropertyFurniture`.
    aliases: FxHashMap<LocalId, SmolStr>,
    regions: SideRegions,
    depth: u32,
}

impl FieldDefs<'_> {
    fn is_global(&self, name: &Name) -> bool {
        matches!(self.resolution.resolve_at(name.span.start), Some(Resolved::Global(_)))
    }

    /// The dotted path of the global or global table field that `root.fields` assigns, through a
    /// local that stands for a global table too.
    fn global_path(&self, root: &Name, fields: &[&str]) -> Option<SmolStr> {
        match self.resolution.resolve_at(root.span.start)? {
            Resolved::Global(_) => global_key(&root.text, fields),
            Resolved::Local(id) if !fields.is_empty() => global_key(self.aliases.get(&id)?, fields),
            Resolved::Local(_) => None,
        }
    }

    fn push_function(&mut self, path: SmolStr, signature: Option<Arc<FunType>>, at: u32) {
        let side = self.regions.side_at(at);
        self.functions.push(FunctionDef { path, signature, side });
    }

    fn assigned_field(&mut self, target: &Expr) {
        let (base, field, span) = match &target.kind {
            ExprKind::Field { base, name, .. } => (base, &name.text, name.span),
            ExprKind::Index { base, index, .. } => {
                let Some(key) = index.as_string() else { return };
                (base, key, index.span)
            }
            _ => return,
        };
        let ExprKind::Name(base) = &base.unparen().kind else { return };
        if !self.is_global(base) {
            return;
        }
        if matches!(base.text.as_str(), "_ENV" | "_G") {
            self.env_defs.push(GlobalDef {
                name: field.clone(),
                span,
                is_function: false,
                at_file_scope: self.depth == 0,
            });
        } else {
            self.out.push((base.text.clone(), field.clone()));
        }
    }
}

impl<'ast> Visitor<'ast> for FieldDefs<'_> {
    fn visit_func_body(&mut self, func: &'ast FuncBody) {
        self.depth += 1;
        visit::walk_func_body(self, func);
        self.depth -= 1;
    }

    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let ExprKind::Call { callee, args, .. } = &expr.kind {
            let loader = matches!(callee.dotted_path().as_deref(), Some("lib.load" | "lib.require" | "require"));
            if let (true, Some(module)) = (loader, args.first().and_then(Expr::as_string)) {
                if let Some(pattern) = module_import_pattern(module) {
                    if !self.module_imports.contains(&pattern) {
                        self.module_imports.push(pattern);
                    }
                }
            }
        }
        visit::walk_expr(self, expr);
    }

    fn visit_stmt(&mut self, stmt: &'ast Stmt) {
        match &stmt.kind {
            StmtKind::Local { .. } => self.aliases.extend(global_aliases(self.resolution, &stmt.kind)),
            StmtKind::Function { name, func } => {
                if let Some(member) = name.path.first().or(name.method.as_ref()).filter(|_| self.is_global(&name.base))
                {
                    self.out.push((name.base.text.clone(), member.text.clone()));
                }
                let fields: Vec<&str> = name.path.iter().chain(&name.method).map(|n| n.text.as_str()).collect();
                if let Some(path) = self.global_path(&name.base, &fields) {
                    let signature =
                        Some(defined(self.source, self.comments, stmt.span.start, func, name.method.is_some()));
                    self.push_function(path, signature, stmt.span.start);
                }
            }
            StmtKind::Assign { targets, exprs } => {
                for (index, target) in targets.iter().enumerate() {
                    let Some((root, fields)) = member_path(target) else { continue };
                    let Some(path) = self.global_path(root, &fields) else { continue };
                    // A doc comment above `a, b = ...` does not say which value it describes.
                    let signature = match exprs.get(index).map(|e| &e.kind) {
                        Some(ExprKind::Function(func)) if targets.len() == 1 => {
                            Some(defined(self.source, self.comments, stmt.span.start, func, false))
                        }
                        Some(ExprKind::Function(func)) => Some(undocumented(func, false)),
                        _ => None,
                    };
                    self.push_function(path, signature, stmt.span.start);
                }
                for target in targets {
                    self.assigned_field(target);
                }
            }
            StmtKind::CompoundAssign { target, .. } => self.assigned_field(target),
            _ => {}
        }
        visit::walk_stmt(self, stmt);
    }
}
