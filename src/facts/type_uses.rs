//! Type names share the scope arena with values, not their bindings.
use super::{Resolution, Scope, ScopeKind, TsNode, ntext};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// The declaration site whose type mentions a name, independent of qualification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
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
    frames: Vec<Frame>,
}

// Parallel to the walk's ancestors, excluding the file root. A type owner
// need not open a value scope (e.g. an interface or required method).
#[derive(Default)]
struct Frame {
    position: Option<TypePosition>,
    locals: HashSet<String>,
    barrier: bool,
    inferred: HashSet<String>,
}

impl TypeUses {
    pub(super) fn leave(&mut self) {
        self.frames.pop();
    }

    pub(super) fn visit(&mut self, node: TsNode, scope: usize, src: &[u8], ancestors: &[TsNode]) {
        let parent = *ancestors.last().unwrap();
        let inherited = self.frames.last().and_then(|f| f.position);
        let position = position(parent, node, inherited);
        let mut frame = Frame {
            position,
            // Nested Rust items cannot capture outer generics. Methods and
            // closures still see the parameters of their enclosing owner.
            barrier: matches!(
                node.kind(),
                "struct_item"
                    | "enum_item"
                    | "union_item"
                    | "trait_item"
                    | "impl_item"
                    | "mod_item"
            ) || (node.kind() == "function_item" && parent.kind() == "block"),
            ..Frame::default()
        };
        if parent.kind() == "conditional_type"
            && parent.child_by_field_name("consequence") == Some(node)
        {
            frame.locals = std::mem::take(&mut self.frames.last_mut().unwrap().inferred);
        }
        if node.kind() == "type_parameters"
            && let Some(owner) = self.frames.last_mut()
        {
            for param in node.named_children(&mut node.walk()) {
                if param.kind() == "type_parameter"
                    && let Some(id) = param.child_by_field_name("name")
                {
                    owner.locals.insert(ntext(id, src));
                }
            }
        }
        if node.kind() == "mapped_type_clause"
            && let Some(id) = node.child_by_field_name("name")
            && let Some(owner) = self.frames.last_mut()
        {
            owner.locals.insert(ntext(id, src));
        }
        self.frames.push(frame);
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
        if parent.kind() == "infer_type" && parent.named_child(0) == Some(node) {
            if let Some((_, owner)) = ancestors
                .iter()
                .skip(1)
                .zip(&mut self.frames)
                .rev()
                .find(|(n, _)| n.kind() == "conditional_type")
            {
                owner.inferred.insert(ntext(node, src));
            }
            return;
        }
        let Some(position) = position else {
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
        let head = qualifier
            .as_deref()
            .unwrap_or(&name)
            .split([':', '.', '<'])
            .next()
            .unwrap()
            .trim();
        if head == "Self" {
            return;
        }
        for frame in self.frames.iter().rev() {
            if frame.locals.contains(head) {
                return;
            }
            if frame.barrier {
                break;
            }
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

// Inspect only fixed-arity annotation owners, never search the children of
// a file, interface, parameter list or other wide container for each name.
fn position(
    parent: TsNode,
    child: TsNode,
    inherited: Option<TypePosition>,
) -> Option<TypePosition> {
    use TypePosition::*;
    let holds = |field| parent.child_by_field_name(field) == Some(child);
    match parent.kind() {
        "field_declaration" | "property_signature" | "public_field_definition" => {
            holds("type").then_some(Field)
        }
        "ordered_field_declaration_list" => Some(TupleField),
        "type_alias_declaration" if child.kind() == "tuple_type" => Some(TupleField),
        "parameter" | "required_parameter" | "optional_parameter" => {
            if holds("type") {
                inherited
            } else {
                None
            }
        }
        "type_parameters" | "type_parameter" | "block" | "statement_block" => None,
        "function_item"
        | "function_signature_item"
        | "closure_expression"
        | "function_declaration"
        | "function_signature"
        | "function_expression"
        | "generator_function"
        | "generator_function_declaration"
        | "arrow_function"
        | "method_definition"
        | "method_signature"
        | "abstract_method_signature"
        | "call_signature" => match child.kind() {
            "parameters" | "formal_parameters" | "closure_parameters" => Some(Parameter),
            _ => holds("return_type").then_some(Result),
        },
        "closure_parameters" if child.kind() != "parameter" => None,
        _ => inherited,
    }
}
