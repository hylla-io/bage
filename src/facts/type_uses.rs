//! Type names share the scope arena with values, not their bindings.
use super::{Resolution, Scope, ScopeKind, TsNode, ntext};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// The declaration site whose type mentions a name, independent of qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TypePosition {
    /// Named field or property.
    Field,
    /// Positional field of a Rust struct/variant or TS tuple alias.
    TupleField,
    /// Parameter, including an explicitly typed closure parameter.
    Parameter,
    /// Explicit return type.
    Result,
}

/// A written type name, not a claim about its definition in another file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeOccurrence {
    /// Final name without qualification or type arguments.
    pub name: String,
    /// Index in the accompanying scope arena.
    pub scope: usize,
    /// Inclusive byte offset of the name alone.
    pub start_byte: usize,
    /// Exclusive byte offset of the name alone.
    pub end_byte: usize,
    /// One-based source line of the name.
    pub line: usize,
    /// Qualified tails stay undecidable: a bare binding cannot resolve them.
    pub resolution: Resolution,
    /// Site to which this occurrence contributes.
    pub position: TypePosition,
    /// Whole written prefix, e.g. `a::b` in `a::b::T` or `a.b` in `a.b.T`.
    pub qualifier: Option<String>,
}

#[derive(Default)]
pub(super) struct TypeUses {
    pub(super) occurrences: Vec<TypeOccurrence>,
    declarations: HashMap<usize, HashSet<String>>,
}

impl TypeUses {
    pub(super) fn visit(&mut self, node: TsNode, scope: usize, src: &[u8], ancestors: &[TsNode]) {
        match node.kind() {
            "struct_item"
            | "enum_item"
            | "union_item"
            | "trait_item"
            | "type_item"
            | "class_declaration"
            | "abstract_class_declaration"
            | "interface_declaration"
            | "type_alias_declaration"
            | "enum_declaration" => {
                if let Some(name) = node.child_by_field_name("name") {
                    self.declarations
                        .entry(scope)
                        .or_default()
                        .insert(ntext(name, src));
                }
                return;
            }
            "type_identifier" => (),
            _ => return,
        }
        let Some(position) = position(node, ancestors) else {
            return;
        };
        let name = ntext(node, src);
        if name.is_empty() || name == "Self" || name == "_" {
            return;
        }
        let qualifier = ancestors.last().and_then(|parent| {
            let separator = match parent.kind() {
                "scoped_type_identifier" => "::",
                "nested_type_identifier" => ".",
                _ => return None,
            };
            let prefix = String::from_utf8_lossy(&src[parent.start_byte()..node.start_byte()]);
            Some(
                prefix
                    .trim_end()
                    .trim_end_matches(separator)
                    .trim_end()
                    .to_owned(),
            )
        });
        if qualifier.is_none() && generic(&name, ancestors, src) {
            return;
        }
        self.occurrences.push(TypeOccurrence {
            name,
            scope,
            start_byte: node.start_byte(),
            end_byte: node.end_byte(),
            line: node.start_position().row + 1,
            resolution: Resolution::Undecidable,
            position,
            qualifier,
        });
    }

    pub(super) fn resolve(&mut self, scopes: &[Scope]) {
        for site in &mut self.occurrences {
            if site.qualifier.is_some() {
                continue;
            }
            let mut current = Some(site.scope);
            while let Some(id) = current {
                if self
                    .declarations
                    .get(&id)
                    .is_some_and(|names| names.contains(&site.name))
                {
                    site.resolution = Resolution::LocalBinding { scope: id };
                    break;
                }
                if scopes[id].import_bindings.contains(&site.name) {
                    site.resolution = Resolution::ImportedName;
                    break;
                }
                if scopes[id].kind == ScopeKind::Module {
                    break;
                }
                current = scopes[id].parent;
            }
        }
    }
}

// Follow only the annotation edge into a site, never a default value or body.
fn position<'t>(mut child: TsNode<'t>, ancestors: &[TsNode<'t>]) -> Option<TypePosition> {
    use TypePosition::*;
    for &parent in ancestors.iter().rev() {
        let holds = |field| parent.child_by_field_name(field) == Some(child);
        match parent.kind() {
            "field_declaration" | "property_signature" | "public_field_definition" => {
                return holds("type").then_some(Field);
            }
            "ordered_field_declaration_list" => return Some(TupleField),
            "type_alias_declaration" if child.kind() == "tuple_type" => return Some(TupleField),
            "parameter" | "required_parameter" | "optional_parameter" => {
                if !holds("type") {
                    return None;
                }
                // TS labelled tuple elements also use parameter nodes.
                child = parent;
                continue;
            }
            "parameters" | "closure_parameters" | "formal_parameters" => return Some(Parameter),
            "type_parameters" | "type_parameter" | "block" | "statement_block" => return None,
            _ if holds("return_type") => return Some(Result),
            _ => (),
        }
        child = parent;
    }
    None
}

// Interfaces, aliases and required methods need not introduce a value scope.
// Their type parameters still bind throughout that owner, never its siblings.
fn generic(name: &str, ancestors: &[TsNode], src: &[u8]) -> bool {
    let mut owners = ancestors.iter().rev().peekable();
    while let Some(owner) = owners.next() {
        if let Some(params) = owner.child_by_field_name("type_parameters")
            && params.named_children(&mut params.walk()).any(|p| {
                p.kind() == "type_parameter"
                    && p.child_by_field_name("name")
                        .is_some_and(|id| &src[id.byte_range()] == name.as_bytes())
            })
        {
            return true;
        }
        // Rust nested items cannot capture outer generics. Methods can see
        // their impl/trait parameters, and closures can see their function's.
        if matches!(
            owner.kind(),
            "struct_item" | "enum_item" | "union_item" | "trait_item" | "impl_item" | "mod_item"
        ) {
            break;
        }
        if owner.kind() == "function_item" && owners.peek().is_some_and(|p| p.kind() == "block") {
            break;
        }
    }
    false
}
