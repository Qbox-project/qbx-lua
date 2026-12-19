use std::collections::HashMap;

use lsp_types::{
    CodeAction, CodeActionKind, CodeActionOrCommand, Diagnostic, NumberOrString, Position, Range, TextEdit,
};

use super::diagnostics::{ActionData, SOURCE};
use crate::document::Document;
use crate::server::Documents;

pub fn code_actions(docs: &Documents, doc: &Document, diagnostics: &[Diagnostic]) -> Vec<CodeActionOrCommand> {
    let edit_for = |edits| docs.edit(HashMap::from([(doc.uri.clone(), edits)]));
    let mut actions = Vec::new();
    let ours = diagnostics.iter().filter(|d| d.source.as_deref() == Some(SOURCE));
    for diagnostic in ours {
        let Some(NumberOrString::String(code)) = &diagnostic.code else { continue };
        let Some(data) = diagnostic.data.clone() else { continue };
        let Ok(data) = serde_json::from_value::<ActionData>(data) else { continue };
        if data.version != doc.version {
            continue;
        }
        if let Some(fix) = data.fix {
            let edits = fix.edits.into_iter().map(|(range, text)| TextEdit::new(range, text)).collect();
            actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                title: fix.title,
                kind: Some(CodeActionKind::QUICKFIX),
                diagnostics: Some(vec![diagnostic.clone()]),
                edit: Some(edit_for(edits)),
                is_preferred: Some(!fix.suggestion),
                ..CodeAction::default()
            }));
        }
        if code == "syntax-error" {
            continue;
        }
        let line = diagnostic.range.start.line;
        let line_text = doc.lines.line_span(line).text(&doc.text);
        let indent: String = line_text.chars().take_while(|c| c.is_whitespace() && *c != '\n' && *c != '\r').collect();
        let at = Position::new(line, 0);
        actions.push(CodeActionOrCommand::CodeAction(CodeAction {
            title: format!("Disable {code} for this line"),
            kind: Some(CodeActionKind::QUICKFIX),
            diagnostics: Some(vec![diagnostic.clone()]),
            edit: Some(edit_for(vec![TextEdit::new(
                Range::new(at, at),
                format!("{indent}-- qbx-lint: disable-next-line {code}\n"),
            )])),
            ..CodeAction::default()
        }));
    }
    actions
}
