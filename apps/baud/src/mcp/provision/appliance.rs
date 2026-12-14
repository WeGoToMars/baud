//! MCP helpers for inspecting local appliances (`vm_create_options`) and validating
//! `size`/`properties` (`vm_create`) without exposing password values.

use std::collections::BTreeMap;

use baud_core::{
    Appliance, ApplianceHardware, ApplianceProperty, ImageClass, NewVmOptions, Place, PropertyKind,
    PropertyValues,
};
use serde_json::{Value, json};

use super::{bad, local, read};
use crate::mcp::ToolError;
use crate::mcp::bridge::Bridge;
use crate::mcp::machines::cut;
use crate::mcp::permit::Need;
use crate::mcp::policy::Key;

/// Inspects a local appliance's sizes, hardware, and configurable properties after user approval.
pub(in crate::mcp) async fn options(
    b: &Bridge,
    o: &NewVmOptions,
    place: &Place,
    path: &str,
) -> Result<Value, ToolError> {
    let at = local(path)?;
    let need = Need {
        also: Some(format!(
            "Reads {} on this computer to say what the appliance holds; nothing is uploaded.",
            at.display()
        )),
        ..Need::vm(Key::UploadLocal, place.r#ref.clone())
    };
    b.permit(need).await?;
    let image = read(b, path, o, ImageClass::Appliance).await?;
    Ok(describe(&image.appliance.unwrap_or_default(), o))
}

fn describe(a: &Appliance, o: &NewVmOptions) -> Value {
    let hardware = |h: &ApplianceHardware| json!({"cpus": h.cpus, "memory_mib": h.memory_mib, "nics": h.nics, "disk_bytes": h.disk_bytes});
    let vms: Vec<Value> = (a.vms.iter())
        .map(|vm| {
            let mut sizes = a.sizes.iter().map(|s| Some(s.id.as_str()));
            let at = (vm.hardware.iter()).map(|h| {
                let mut out = hardware(h);
                out["size"] = sizes.next().flatten().into();
                out
            });
            json!({"name": cut(&vm.name), "os": vm.os, "hardware": at.collect::<Vec<_>>()})
        })
        .collect();
    let mut out = json!({"name": a.name.as_deref().map(cut), "vms": vms});
    if !a.sizes.is_empty() {
        let size = |s: &baud_core::ApplianceSize| json!({"id": s.id, "label": cut(&s.label), "description": s.description.as_deref().map(cut), "default": s.default});
        out["sizes"] = a.sizes.iter().map(size).collect::<Vec<_>>().into();
    }
    let settable: Vec<Value> = a.settable().map(property).collect();
    if !settable.is_empty() {
        out["properties"] = settable.into();
    }
    if !a.sizes.is_empty() || a.settable().next().is_some() {
        out["sizes_and_properties_refused"] = o.sizes_and_properties_refused.into();
    }
    out
}

/// Serializes a property schema for MCP, omitting password defaults.
fn property(p: &ApplianceProperty) -> Value {
    let mut out = json!({
        "id": p.id,
        "label": cut(&p.label),
        "description": p.description.as_deref().map(cut),
        "category": p.category,
    });
    out["type"] = match p.kind {
        PropertyKind::Text { min_len, max_len } => {
            out["min_length"] = min_len.into();
            out["max_length"] = max_len.into();
            "text"
        }
        PropertyKind::Boolean => "boolean",
        PropertyKind::Integer { min, max } => {
            out["min"] = min.into();
            out["max"] = max.into();
            "integer"
        }
        PropertyKind::Real => "real",
    }
    .into();
    if !p.choices.is_empty() {
        out["choices"] = json!(p.choices);
    }
    if p.password {
        out["password"] = true.into();
        return out;
    }
    out["default"] = p.default.clone().into();
    if !p.size_defaults.is_empty() {
        let at: BTreeMap<_, _> = p.size_defaults.iter().cloned().collect();
        out["size_defaults"] = json!(at);
    }
    out
}

/// Rejects size or properties before prompting if the platform does not support them.
pub(super) fn refused(
    o: &NewVmOptions,
    size: Option<&str>,
    properties: Option<&BTreeMap<String, String>>,
) -> Result<(), ToolError> {
    let set = size.is_some() || properties.is_some_and(|p| !p.is_empty());
    match o.sizes_and_properties_refused {
        Some(why) if set => Err(bad("source.appliance", why.trim_end_matches('.'))),
        _ => Ok(()),
    }
}

/// Validates `size` and `properties` against the parsed appliance.
pub(super) fn checked(
    a: Option<&Appliance>,
    size: Option<String>,
    properties: Option<BTreeMap<String, String>>,
) -> Result<(Option<String>, PropertyValues), ToolError> {
    let values = PropertyValues(properties.unwrap_or_default());
    let none = Appliance::default();
    let problems = a.unwrap_or(&none).problems(size.as_deref(), &values);
    match problems.is_empty() {
        true => Ok((size, values)),
        false => Err(ToolError(format!(
            "source.appliance: {}",
            problems.join(" ")
        ))),
    }
}

/// Formats the size and property count summary for the approval prompt without leaking values.
pub(super) fn card(size: Option<&str>, properties: Option<&BTreeMap<String, String>>) -> String {
    let mut out = size.map_or(String::new(), |s| format!(", at the size “{s}”"));
    match properties.map_or(0, BTreeMap::len) {
        0 => {}
        1 => out.push_str(", with 1 property set"),
        n => out.push_str(&format!(", with {n} properties set")),
    }
    out
}
