use std::collections::HashMap;

use lsp_types::{
    DocumentHighlight, DocumentHighlightKind, Location, Position, PrepareRenameResponse, Range, TextEdit, Url,
    WorkspaceEdit,
};
use qbx_lua_analysis::project::read_source;
use qbx_lua_analysis::scope::{resolve, GlobalRefKind, LocalId, Resolved};
use qbx_lua_syntax::{parse, LineIndex, Span};

use super::assistant::{InspectionBudget, InspectionPositions};
use super::definition::event_references;
use super::member_refs::{in_document, is_renamable, member_occurrences, member_target, MemberTarget};
use crate::document::Document;
use crate::index::{FileId, FileOrigin};
use crate::indexer::span_to_range;
use crate::server::Documents;
use crate::workspace::Workspace;

struct Occurrence {
    span: Span,
    write: bool,
}

fn local_occurrences(doc: &Document, offset: u32) -> Option<Vec<Occurrence>> {
    let (Resolved::Local(id), _) = doc.resolution.resolved_at_offset(offset)? else { return None };
    let local = doc.resolution.local(id);
    let mut out = Vec::new();
    if !local.decl.is_empty() {
        out.push(Occurrence { span: local.decl, write: true });
    }
    out.extend(local.refs.iter().map(|r| Occurrence { span: r.span, write: r.write }));
    Some(out)
}

fn global_name_at(doc: &Document, offset: u32) -> Option<&str> {
    match doc.resolution.resolved_at_offset(offset)? {
        (Resolved::Global(index), _) => Some(doc.resolution.globals[index as usize].name.as_str()),
        _ => None,
    }
}

/// Every occurrence of a global across the files that can see it. Closed files are parsed on demand
/// instead of keeping their reference lists in memory.
fn global_occurrences(
    ws: &Workspace,
    docs: &Documents,
    doc: &Document,
    name: &str,
) -> Vec<(Url, lsp_types::Range, bool)> {
    global_occurrences_inner(ws, docs, doc, name, None)
}

fn global_occurrences_inner(
    ws: &Workspace,
    docs: &Documents,
    doc: &Document,
    name: &str,
    mut budget: Option<&mut InspectionBudget>,
) -> Vec<(Url, lsp_types::Range, bool)> {
    let mut out = Vec::new();
    for (id, entry) in ws.index.files() {
        if entry.origin == FileOrigin::Stub || !ws.index.is_related(doc.file, id) {
            continue;
        }
        let mentions = |text: &str| text.contains(name);
        if budget.is_some() && out.len() >= 20_000 {
            budget.as_deref_mut().unwrap().result_limit = true;
            break;
        }
        if let Some(open) = (id == doc.file).then_some(doc).or_else(|| docs.by_path(&entry.path)) {
            if budget.as_deref_mut().is_some_and(|budget| !budget.claim(&entry.path, open.text.len())) {
                continue;
            }
            let positions = budget.as_ref().map(|_| InspectionPositions::new(&open.text));
            for global in open.resolution.globals.iter().filter(|g| g.name == name) {
                if budget.is_some() && out.len() >= 20_000 {
                    budget.as_deref_mut().unwrap().result_limit = true;
                    break;
                }
                let range = positions
                    .as_ref()
                    .map_or_else(|| open.range(global.span), |positions| positions.range(global.span));
                out.push((open.uri.clone(), range, global.kind != GlobalRefKind::Read));
            }
            continue;
        }
        let source = match budget.as_deref_mut() {
            Some(budget) => budget.read(&entry.path),
            None => read_source(&entry.path).ok(),
        };
        let Some(source) = source else { continue };
        if !mentions(&source) {
            continue;
        }
        let resolution = resolve(&parse(&source));
        let lines = LineIndex::new(&source);
        let positions = budget.as_ref().map(|_| InspectionPositions::new(&source));
        for global in resolution.globals.iter().filter(|g| g.name == name) {
            if budget.is_some() && out.len() >= 20_000 {
                budget.as_deref_mut().unwrap().result_limit = true;
                break;
            }
            out.push((
                entry.uri.clone(),
                positions.as_ref().map_or_else(
                    || span_to_range(&source, &lines, global.span),
                    |positions| positions.range(global.span),
                ),
                global.kind != GlobalRefKind::Read,
            ));
        }
    }
    out
}

/// Agent-only variant: all related closed files share the request's source/result budget.
pub(crate) fn references_bounded(
    ws: &Workspace,
    docs: &Documents,
    doc: &Document,
    position: Position,
    include_declaration: bool,
    budget: &mut InspectionBudget,
) -> Vec<Location> {
    let offset = doc.offset(position);
    if let Some((Resolved::Local(id), _)) = doc.resolution.resolved_at_offset(offset) {
        let local = doc.resolution.local(id);
        let mut out = Vec::new();
        let positions = InspectionPositions::new(&doc.text);
        if include_declaration && !local.decl.is_empty() {
            out.push(Location::new(doc.uri.clone(), positions.range(local.decl)));
        }
        for reference in &local.refs {
            if out.len() >= 20_000 {
                budget.result_limit = true;
                break;
            }
            out.push(Location::new(doc.uri.clone(), positions.range(reference.span)));
        }
        return out;
    }
    let Some(name) = global_name_at(doc, offset) else {
        let Some(target) = member_target(ws, doc, offset) else {
            return event_references(ws, doc, offset, include_declaration).unwrap_or_default();
        };
        return super::member_refs::member_occurrences_bounded(ws, docs, doc, &target, budget)
            .into_iter()
            .map(|(uri, range)| Location::new(uri, range))
            .collect();
    };
    global_occurrences_inner(ws, docs, doc, name, Some(budget))
        .into_iter()
        .filter(|(_, _, declaration)| include_declaration || !declaration)
        .map(|(uri, range, _)| Location::new(uri, range))
        .collect()
}

pub fn references(
    ws: &Workspace,
    docs: &Documents,
    doc: &Document,
    position: Position,
    include_declaration: bool,
) -> Vec<Location> {
    let offset = doc.offset(position);
    if let Some(occurrences) = local_occurrences(doc, offset) {
        let decl = doc.resolution.resolved_at_offset(offset).and_then(|(r, _)| match r {
            Resolved::Local(id) => Some(doc.resolution.local(id).decl),
            Resolved::Global(_) => None,
        });
        return occurrences
            .into_iter()
            .filter(|o| include_declaration || Some(o.span) != decl)
            .map(|o| Location::new(doc.uri.clone(), doc.range(o.span)))
            .collect();
    }
    let Some(name) = global_name_at(doc, offset) else {
        let Some(target) = member_target(ws, doc, offset) else {
            return event_references(ws, doc, offset, include_declaration).unwrap_or_default();
        };
        return member_occurrences(ws, docs, doc, &target)
            .unwrap_or_default()
            .into_iter()
            .map(|(uri, range)| Location::new(uri, range))
            .collect();
    };
    global_occurrences(ws, docs, doc, name)
        .into_iter()
        .filter(|(_, _, is_definition)| include_declaration || !is_definition)
        .map(|(uri, range, _)| Location::new(uri, range))
        .collect()
}

pub fn highlights(ws: &Workspace, doc: &Document, position: Position) -> Vec<DocumentHighlight> {
    let offset = doc.offset(position);
    let kind = |write: bool| Some(if write { DocumentHighlightKind::WRITE } else { DocumentHighlightKind::READ });
    if let Some(occurrences) = local_occurrences(doc, offset) {
        return occurrences
            .into_iter()
            .map(|o| DocumentHighlight { range: doc.range(o.span), kind: kind(o.write) })
            .collect();
    }
    let Some(name) = global_name_at(doc, offset) else {
        let Some(target) = member_target(ws, doc, offset) else { return Vec::new() };
        return in_document(ws, doc, &target)
            .into_iter()
            .map(|range| DocumentHighlight { range, kind: Some(DocumentHighlightKind::TEXT) })
            .collect();
    };
    doc.resolution
        .globals
        .iter()
        .filter(|g| g.name == name)
        .map(|g| DocumentHighlight { range: doc.range(g.span), kind: kind(g.kind != GlobalRefKind::Read) })
        .collect()
}

enum RenameTarget<'a> {
    Local(LocalId),
    Global { name: &'a str, owner: FileId, closed: Option<Box<Document>> },
    Member(MemberTarget),
}

fn runtime_name(name: &str) -> bool {
    name == "_ENV" || qbx_lua_analysis::env::builtins().get(name).is_some() || qbx_fivem_data::native(name).is_some()
}

/// Both rename requests must enforce the same restrictions. A client can skip preparation.
fn rename_target<'a>(
    ws: &Workspace,
    docs: &Documents,
    doc: &'a Document,
    position: Position,
) -> Option<(RenameTarget<'a>, Range)> {
    let offset = doc.offset(position);
    let Some((resolved, span)) = doc.resolution.resolved_at_offset(offset) else {
        if ws.index.file(doc.file)?.origin != FileOrigin::Workspace {
            return None;
        }
        let target = member_target(ws, doc, offset).filter(|t| is_renamable(ws, t))?;
        let here = in_document(ws, doc, &target).into_iter().find(|r| r.start <= position && position <= r.end)?;
        return Some((RenameTarget::Member(target), here));
    };
    let target = match resolved {
        Resolved::Local(id) => {
            let local = doc.resolution.local(id);
            if local.decl.is_empty() || local.in_unpack || local.name == "_ENV" {
                return None;
            }
            RenameTarget::Local(id)
        }
        Resolved::Global(index) => {
            let name = doc.resolution.globals[index as usize].name.as_str();
            let definitions = ws.index.globals_named(name, doc.file);
            let owner = definitions.first()?.0;
            let entry = ws.index.file(owner)?;
            if runtime_name(name)
                || entry.origin != FileOrigin::Workspace
                || ws.index.file(doc.file)?.origin != FileOrigin::Workspace
                || definitions.iter().any(|(file, _)| *file != owner)
            {
                return None;
            }
            // A closed declaration can change before its watch event arrives. Check the same
            // snapshot we will edit. A field such as _G.name also defines a global in the index
            // but has no corresponding identifier in the list of global references.
            let open = docs.by_path(&entry.path);
            let closed = if open.is_none() {
                Some(Box::new(Document::new(entry.uri.clone(), entry.path.clone(), 0, read_source(&entry.path).ok()?)))
            } else {
                None
            };
            let source = open.or(closed.as_deref())?;
            for (_, symbol) in definitions {
                let Resolved::Global(index) = source.resolution.resolve_at(source.offset(symbol.range.start))? else {
                    return None;
                };
                let reference = &source.resolution.globals[index as usize];
                if !reference.is_definition() || reference.name != name || source.range(reference.span) != symbol.range
                {
                    return None;
                }
            }
            RenameTarget::Global { name, owner, closed }
        }
    };
    Some((target, doc.range(span)))
}

pub fn prepare_rename(
    ws: &Workspace,
    docs: &Documents,
    doc: &Document,
    position: Position,
) -> Option<PrepareRenameResponse> {
    let (_, range) = rename_target(ws, docs, doc, position)?;
    Some(PrepareRenameResponse::Range(range))
}

/// Re-resolve the candidate to catch capture in either direction, including inside closures.
/// Replacing identifiers preserves declaration order, so the local IDs must stay the same.
fn rename_local(doc: &Document, id: LocalId, new_name: &str) -> Option<Vec<TextEdit>> {
    if new_name == "_ENV" {
        return None;
    }
    let local = doc.resolution.local(id);
    let mut spans = vec![local.decl];
    spans.extend(local.refs.iter().map(|reference| reference.span));
    spans.sort_unstable_by_key(|span| span.start);
    spans.dedup();
    let mut candidate = String::with_capacity(doc.text.len());
    let mut offsets = Vec::with_capacity(spans.len());
    let mut previous = 0;
    for span in &spans {
        candidate.push_str(&doc.text[previous..span.start as usize]);
        offsets.push(candidate.len() as u32);
        candidate.push_str(new_name);
        previous = span.end as usize;
    }
    candidate.push_str(&doc.text[previous..]);
    let chunk = parse(&candidate);
    if !chunk.errors.is_empty() {
        return None;
    }
    let after = resolve(&chunk);
    if offsets.into_iter().any(|start| after.resolve_at(start) != Some(Resolved::Local(id)))
        || after.local(id).refs.len() != local.refs.len()
    {
        return None;
    }
    Some(spans.into_iter().map(|span| TextEdit::new(doc.range(span), new_name.to_owned())).collect())
}

/// A shared declaration can reach both sides. A client-only declaration must never rename a
/// same-spelled server global. Abort if any use could refer to more than one declaration.
fn rename_global(
    ws: &Workspace,
    docs: &Documents,
    owner: FileId,
    closed_owner: Option<&Document>,
    name: &str,
    new_name: &str,
) -> Option<HashMap<Url, Vec<TextEdit>>> {
    if runtime_name(new_name) {
        return None;
    }
    let mut changes = HashMap::new();
    for (id, entry) in ws.index.files() {
        if entry.origin != FileOrigin::Workspace || !ws.index.is_visible(id, owner) {
            continue;
        }
        let closed;
        let doc = if let Some(open) = docs.by_path(&entry.path).or_else(|| closed_owner.filter(|_| id == owner)) {
            open
        } else {
            let source = read_source(&entry.path).ok()?;
            if !source.contains(name) && !source.contains(new_name) {
                continue;
            }
            closed = Document::new(entry.uri.clone(), entry.path.clone(), 0, source);
            &closed
        };
        let globals = &doc.resolution.globals;
        let definitions = ws.index.globals_named(name, id);
        if !definitions.iter().any(|(file, _)| *file == owner) {
            continue;
        }
        if name != new_name && globals.iter().any(|g| g.name == new_name) {
            return None;
        }
        let mut edits = Vec::new();
        for global in globals.iter().filter(|g| g.name == name) {
            if definitions.iter().any(|(file, _)| *file != owner)
                || doc.resolution.lookup_local_at(new_name, global.span.start).is_some()
            {
                return None;
            }
            edits.push(TextEdit::new(doc.range(global.span), new_name.to_owned()));
        }
        if !edits.is_empty() {
            changes.insert(doc.uri.clone(), edits);
        }
    }
    (!changes.is_empty()).then_some(changes)
}

pub fn rename(
    ws: &Workspace,
    docs: &Documents,
    doc: &Document,
    position: Position,
    new_name: &str,
) -> Option<WorkspaceEdit> {
    let valid = new_name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && new_name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && qbx_lua_syntax::lexer::keyword(new_name).is_none();
    if !valid {
        return None;
    }
    let (target, _) = rename_target(ws, docs, doc, position)?;
    let changes = match target {
        RenameTarget::Local(id) => HashMap::from([(doc.uri.clone(), rename_local(doc, id, new_name)?)]),
        RenameTarget::Global { name, owner, closed } => {
            rename_global(ws, docs, owner, closed.as_deref(), name, new_name)?
        }
        RenameTarget::Member(target) => {
            let mut changes: HashMap<Url, Vec<TextEdit>> = HashMap::new();
            for (uri, range) in member_occurrences(ws, docs, doc, &target)? {
                let file = ws.index.file_id(&uri.to_file_path().ok()?)?;
                if ws.index.file(file)?.origin != FileOrigin::Workspace {
                    return None;
                }
                changes.entry(uri).or_default().push(TextEdit::new(range, new_name.to_string()));
            }
            changes
        }
    };
    Some(docs.edit(changes))
}
