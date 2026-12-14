//! Parsing for OVF deployment sizes (`DeploymentOptionSection`) and configurable properties
//! (`ProductSection`), plus OVF environment XML generation.

use baud_core::{ApplianceProperty, ApplianceSize, PropertyKind, property_id};

use crate::xml::{Node, escape, parse_bool};

/// Parses `Configuration` entries from `DeploymentOptionSection`, marking the default (`ovf:default`
/// or the first entry).
pub(super) fn sizes(env: &Node) -> Vec<ApplianceSize> {
    let mut out: Vec<ApplianceSize> = (env.children("DeploymentOptionSection"))
        .flat_map(|s| s.children("Configuration"))
        .filter_map(|c| {
            let id = c.attr("id")?.to_owned();
            Some(ApplianceSize {
                label: text(c, "Label").unwrap_or_else(|| id.clone()),
                description: text(c, "Description"),
                default: c.attr("default").and_then(parse_bool) == Some(true),
                id,
            })
        })
        .collect();
    let first = out.iter().position(|s| s.default).unwrap_or(0);
    for (i, s) in out.iter_mut().enumerate() {
        s.default = i == first;
    }
    out
}

/// Returns true if `n` applies to `size` (has no `ovf:configuration`, or lists `size`).
pub(super) fn at_size(n: &Node, size: Option<&str>) -> bool {
    match (n.attr("configuration"), size) {
        (Some(ids), Some(size)) => ids.split_whitespace().any(|id| id == size),
        _ => true,
    }
}

/// Parses every `Property` across all `ProductSection`s in document order.
pub(super) fn properties(env: &Node) -> Vec<ApplianceProperty> {
    let mut out = Vec::new();
    for section in env.descendants().filter(|n| n.name == "ProductSection") {
        let (class, instance) = (section.attr("class"), section.attr("instance"));
        let mut category = None;
        for c in &section.children {
            match c.name.as_str() {
                "Category" => category = Some(c.text.trim().to_owned()).filter(|t| !t.is_empty()),
                "Property" => {
                    let Some(key) = c.attr("key") else { continue };
                    out.push(property(c, property_id(class, key, instance), &category));
                }
                _ => {}
            }
        }
    }
    out
}

fn property(p: &Node, id: String, category: &Option<String>) -> ApplianceProperty {
    let qualifiers: Vec<&str> = (p.attrs.iter())
        .filter(|(k, _)| k.rsplit(':').next() == Some("qualifiers"))
        .map(|(_, v)| v.as_str())
        .collect();
    let qualifiers = qualifiers.join(" ");
    let mut default = p.attr("value").unwrap_or_default().to_owned();
    let mut size_defaults = Vec::new();
    for v in p.children("Value") {
        let Some(value) = v.attr("value") else {
            continue;
        };
        match v.attr("configuration") {
            Some(ids) => {
                size_defaults.extend(ids.split_whitespace().map(|s| (s.into(), value.into())))
            }
            None => default = value.to_owned(),
        }
    }
    let key = p.attr("key").unwrap_or_default();
    ApplianceProperty {
        label: text(p, "Label").unwrap_or_else(|| key.to_owned()),
        description: text(p, "Description"),
        category: category.clone(),
        kind: kind(p.attr("type").unwrap_or("string"), &qualifiers),
        choices: value_map(&qualifiers),
        default,
        size_defaults,
        password: p.attr("password").and_then(parse_bool) == Some(true),
        configurable: p.attr("userConfigurable").and_then(parse_bool) == Some(true),
        id,
    }
}

/// A child's trimmed text, `None` when absent or blank.
fn text(n: &Node, name: &str) -> Option<String> {
    n.text_of(name).map(|t| t.trim().to_owned())
}

/// Maps `ovf:type` and qualifiers to a [`PropertyKind`]; non-standard types (e.g. `ip`,
/// `password`) fall back to text.
fn kind(ty: &str, qualifiers: &str) -> PropertyKind {
    let int = |min: i64, max: i64| {
        let low = number(qualifiers, "MinValue").map_or(min, |v| v.max(min));
        let high = number(qualifiers, "MaxValue").map_or(max, |v| v.min(max));
        PropertyKind::Integer {
            min: low,
            max: high,
        }
    };
    match ty.trim() {
        "boolean" => PropertyKind::Boolean,
        "uint8" => int(0, u8::MAX.into()),
        "sint8" => int(i8::MIN.into(), i8::MAX.into()),
        "uint16" => int(0, u16::MAX.into()),
        "sint16" => int(i16::MIN.into(), i16::MAX.into()),
        "uint32" => int(0, u32::MAX.into()),
        "sint32" | "int" => int(i32::MIN.into(), i32::MAX.into()),
        // Beyond i64 a guest gets what it's given; no field here holds more.
        "uint64" => int(0, i64::MAX),
        "sint64" => int(i64::MIN, i64::MAX),
        "real32" | "real64" => PropertyKind::Real,
        _ => PropertyKind::Text {
            min_len: number(qualifiers, "MinLen").and_then(|n| u32::try_from(n).ok()),
            max_len: number(qualifiers, "MaxLen").and_then(|n| u32::try_from(n).ok()),
        },
    }
}

/// The number in `Name(n)` among the qualifiers.
fn number(qualifiers: &str, name: &str) -> Option<i64> {
    let rest = qualifiers.split(&format!("{name}(")).nth(1)?;
    rest.split(')').next()?.trim().parse().ok()
}

/// The values of a `ValueMap{"a","b"}` qualifier, unquoted; empty without one.
fn value_map(qualifiers: &str) -> Vec<String> {
    let Some(rest) = qualifiers.split("ValueMap{").nth(1) else {
        return Vec::new();
    };
    let (mut out, mut cur, mut quoted) = (Vec::new(), String::new(), false);
    for c in rest.chars() {
        match c {
            '"' => quoted = !quoted,
            ',' if !quoted => out.push(std::mem::take(&mut cur)),
            '}' if !quoted => break,
            c if quoted => cur.push(c),
            c if !c.is_whitespace() => cur.push(c),
            _ => {}
        }
    }
    out.push(cur);
    out.retain(|v| !v.is_empty());
    out
}

/// Builds the `ovf-env.xml` document delivered to the guest (written to `guestinfo.ovfEnv` on
/// standalone ESXi). `platform` is `(kind, version)`, e.g. `("VMware ESXi", "8.0.3")`.
pub fn environment(platform: (&str, &str), values: &[(&str, &str)]) -> String {
    let mut x = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<Environment xmlns="http://schemas.dmtf.org/ovf/environment/1" xmlns:oe="http://schemas.dmtf.org/ovf/environment/1" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" oe:id="">
  <PlatformSection>
"#,
    );
    x.push_str(&format!(
        "    <Kind>{}</Kind>\n    <Version>{}</Version>\n    <Vendor>VMware, Inc.</Vendor>\n    <Locale>en</Locale>\n  </PlatformSection>\n  <PropertySection>\n",
        escape(platform.0),
        escape(platform.1)
    ));
    for (key, value) in values {
        x.push_str(&format!(
            "    <Property oe:key=\"{}\" oe:value=\"{}\"/>\n",
            escape(*key),
            escape(*value)
        ));
    }
    x.push_str("  </PropertySection>\n</Environment>\n");
    x
}
