// SPDX-License-Identifier: MIT
//
// Compile-time source introspection over `viewport-ipc`'s Request, Event, and
// Geometry definitions, shared by protocol consistency tests across crates.

/// One serde field of a message payload, with its declared Rust type string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredField {
    pub name: String,
    pub ty: String,
}

/// Wire name, enum variant identifier, and declared payload fields for one
/// variant of an internally-tagged enum (`Request` or `Event`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantSchema {
    pub wire_name: &'static str,
    pub ident: &'static str,
    pub fields: Vec<DeclaredField>,
}

/// All `Request` variants and their declared fields.
pub fn request_variants() -> Vec<VariantSchema> {
    enum_variants(
        include_str!("request.rs"),
        "Request",
        &[include_str!("request.rs"), include_str!("geometry.rs")],
    )
}

/// All `Event` variants and their declared fields.
pub fn event_variants() -> Vec<VariantSchema> {
    enum_variants(
        include_str!("event.rs"),
        "Event",
        &[
            include_str!("event.rs"),
            include_str!("event/config.rs"),
            include_str!("event/snapshots.rs"),
        ],
    )
}

/// Every variant of one internally-tagged enum, with the serde fields it
/// serialises or deserialises.
///
/// `struct_sources` are searched for the struct behind a newtype variant and
/// for a `#[serde(flatten)]` field; `event.rs` splits its payloads across
/// `event/config.rs` and `event/snapshots.rs`, while `request.rs` needs
/// `geometry.rs` for `PartialBox`.
pub fn enum_variants(
    source: &'static str,
    enum_name: &str,
    struct_sources: &[&'static str],
) -> Vec<VariantSchema> {
    let header = format!("pub enum {enum_name} {{");
    let mut variants = Vec::new();
    let mut lines = source.lines().peekable();
    let mut inside = false;
    while let Some(line) = lines.next() {
        let line = line.trim();
        if !inside {
            inside = line == header;
            continue;
        }
        if line == "}" {
            break;
        }
        let Some(rest) = line.strip_prefix("#[serde(rename = \"") else {
            continue;
        };
        let Some(wire_name) = rest.split('"').next() else {
            continue;
        };
        // The declaration follows the doc comment and attributes.
        let mut decl = "";
        for next in lines.by_ref() {
            let next = next.trim();
            if next.is_empty()
                || next.starts_with("///")
                || next.starts_with("//")
                || next.starts_with("#[")
            {
                continue;
            }
            decl = next;
            break;
        }
        let ident = decl
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next()
            .unwrap_or_default();
        if !ident.starts_with(|c: char| c.is_ascii_uppercase()) {
            continue;
        }
        let fields = declaration_field_names(decl, struct_sources, &mut lines);
        variants.push(VariantSchema {
            wire_name,
            ident,
            fields,
        });
    }
    variants
}

/// The serde fields of one struct declaration, with the type of each.
///
/// `#[serde(flatten)]` splices the flattened struct's fields in: its own name
/// never reaches the wire, `ViewLayout`'s `box_` is the one here.
fn struct_fields(sources: &[&str], name: &str) -> Vec<DeclaredField> {
    let header = format!("pub struct {name} {{");
    for source in sources {
        let mut lines = source.lines();
        while let Some(line) = lines.next() {
            if line.trim() != header {
                continue;
            }
            let mut fields = Vec::new();
            let mut flatten = false;
            for line in lines.by_ref() {
                let line = line.trim();
                if line == "}" {
                    break;
                }
                if line == "#[serde(flatten)]" {
                    flatten = true;
                    continue;
                }
                if line.is_empty() || line.starts_with("///") || line.starts_with("#[") {
                    continue;
                }
                let Some(rest) = line.strip_prefix("pub ") else {
                    continue;
                };
                let Some((field, ty)) = rest.split_once(':') else {
                    continue;
                };
                let ty = ty.trim().trim_end_matches(',');
                if flatten {
                    fields.extend(struct_fields(sources, ty));
                    flatten = false;
                } else {
                    fields.push(DeclaredField {
                        name: field.trim().to_owned(),
                        ty: ty.to_owned(),
                    });
                }
            }
            return fields;
        }
    }
    Vec::new()
}

/// The fields of one variant declaration, consuming its body when it is
/// written across lines.
fn declaration_field_names<'a>(
    decl: &str,
    struct_sources: &[&str],
    lines: &mut impl Iterator<Item = &'a str>,
) -> Vec<DeclaredField> {
    let Some(open) = decl.find(['{', '(', ',']) else {
        return Vec::new();
    };
    let rest = &decl[open..];
    if let Some(inner) = rest.strip_prefix('(') {
        let name = inner.split(')').next().unwrap_or_default().trim();
        let name = name
            .strip_prefix("Box<")
            .and_then(|name| name.strip_suffix('>'))
            .unwrap_or(name);
        return struct_fields(struct_sources, name);
    }
    if rest.starts_with(',') {
        return Vec::new();
    }
    let mut text = rest.trim_start_matches('{').to_owned();
    let mut done = false;
    if let Some(end) = text.find('}') {
        text.truncate(end);
        done = true;
    }
    let mut fields = Vec::new();
    let mut flatten = false;
    // Lines inside a multi-line `#[serde(...)]` attribute are not fields:
    // `skip_serializing_if = "Option::is_none",` alone would read as a field
    // named `skip_serializing_if = "Option`. Track the attribute until its
    // closing `)]` so its continuation lines are skipped like its opening line.
    let mut in_attribute = false;
    loop {
        // An attribute is a whole line: splitting one on its own commas would
        // read the `::` in `Option::is_none` as a field boundary.
        let whole = text.trim();
        if whole == "#[serde(flatten)]" {
            flatten = true;
        } else if in_attribute {
            if whole.ends_with(")]") {
                in_attribute = false;
            }
        } else if whole.starts_with("#[") {
            if whole != "#[serde(flatten)]" && whole.contains('(') && !whole.ends_with(")]") {
                in_attribute = true;
            }
        } else if !(whole.starts_with("///") || whole.starts_with("//")) {
            for part in text.split(',') {
                let part = part.trim();
                if part.is_empty() || part.starts_with("///") || part.starts_with("//") {
                    continue;
                }
                if part == "#[serde(flatten)]" {
                    flatten = true;
                    continue;
                }
                if part.starts_with("#[") {
                    continue;
                }
                let Some((field, ty)) = part.split_once(':') else {
                    continue;
                };
                let ty = ty.trim();
                if flatten {
                    fields.extend(struct_fields(struct_sources, ty));
                    flatten = false;
                } else {
                    fields.push(DeclaredField {
                        name: field.trim().to_owned(),
                        ty: ty.to_owned(),
                    });
                }
            }
        }
        if done {
            break;
        }
        let Some(next) = lines.next() else {
            break;
        };
        let next = next.trim();
        if next == "}" || next == "}," {
            break;
        }
        text = next.to_owned();
    }
    fields
}
