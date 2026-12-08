//! Small, exact edits to OVF text (a package's descriptor, a VCD hardware section) before it
//! goes to a server: only the tags or text an edit changes are written anew, every other byte
//! (sections baud doesn't read, vendor extensions, comments, formatting) goes as it was.

use baud_core::tuning::OVF_DEPTH;
use baud_core::{Error, Result};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use super::STREAM_OPTIMIZED_FORMAT;
use crate::xml::escape;

const VMW_NS: &str = "http://www.vmware.com/schema/ovf";
const OVF_NS: &str = "http://schemas.dmtf.org/ovf/envelope/1";

fn bad(e: impl std::fmt::Display) -> Error {
    Error::Protocol(format!("the OVF text can't be edited: {e}"))
}

/// Each event of `doc` with its byte range.
fn events(doc: &str, mut each: impl FnMut(&Event<'_>, usize, usize)) -> Result<()> {
    let mut reader = Reader::from_str(doc);
    loop {
        let start = reader.buffer_position() as usize;
        let event = reader.read_event().map_err(bad)?;
        if matches!(event, Event::Eof) {
            return Ok(());
        }
        each(&event, start, reader.buffer_position() as usize);
    }
}

/// `doc` with each event `edit` returns new text for replaced by it.
fn rewrite(doc: &str, mut edit: impl FnMut(&Event<'_>, &str) -> Option<String>) -> Result<String> {
    let mut out = String::with_capacity(doc.len() + 256);
    events(doc, |event, start, end| {
        let raw = &doc[start..end];
        out.push_str(edit(event, raw).as_deref().unwrap_or(raw));
    })?;
    Ok(out)
}

fn local(e: &BytesStart<'_>) -> String {
    String::from_utf8_lossy(e.local_name().as_ref()).into_owned()
}

/// An attribute's value by local name, whatever its prefix.
fn attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    e.attributes()
        .flatten()
        .find(|a| a.key.local_name().as_ref() == name.as_bytes())
        .and_then(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|v| v.into_owned())
}

/// The start tag written again with `changes` (local name → value, `None` to drop it). An
/// attribute it lacks is added with the prefix of its `like` attribute (`ovf:id` → `ovf:`).
fn tag(e: &BytesStart<'_>, empty: bool, like: &str, changes: &[(&str, Option<&str>)]) -> String {
    let mut out = format!("<{}", String::from_utf8_lossy(e.name().as_ref()));
    let mut todo = changes.to_vec();
    let mut prefix = String::new();
    for a in e.attributes().flatten() {
        let key = String::from_utf8_lossy(a.key.as_ref());
        let local = a.key.local_name();
        if let Some(p) = a.key.prefix().filter(|_| local.as_ref() == like.as_bytes()) {
            prefix = format!("{}:", String::from_utf8_lossy(p.as_ref()));
        }
        match todo
            .iter()
            .position(|(k, _)| k.as_bytes() == local.as_ref())
        {
            Some(i) => {
                if let (_, Some(v)) = todo.remove(i) {
                    out.push_str(&format!(" {key}=\"{}\"", escape(v)));
                }
            }
            None => {
                // As written: still escaped for its own quotes.
                let raw = String::from_utf8_lossy(&a.value);
                let q = if raw.contains('"') { '\'' } else { '"' };
                out.push_str(&format!(" {key}={q}{raw}{q}"));
            }
        }
    }
    for (k, v) in todo {
        if let Some(v) = v {
            out.push_str(&format!(" {prefix}{k}=\"{}\"", escape(v)));
        }
    }
    out.push_str(if empty { "/>" } else { ">" });
    out
}

/// Points the `File` with id `file_id` at an uncompressed file of `size` bytes (no
/// `compression` or `chunkSize`), and the `Disk`s it backs at the stream-optimized format. The
/// file keeps its `href`, so names stay as unique as the package made them.
pub fn retarget_file(doc: &str, file_id: &str, size: u64) -> Result<String> {
    let size = size.to_string();
    rewrite(doc, |event, _| {
        let (Event::Start(e) | Event::Empty(e)) = event else {
            return None;
        };
        let empty = matches!(event, Event::Empty(_));
        match local(e).as_str() {
            "File" if attr(e, "id").as_deref() == Some(file_id) => Some(tag(
                e,
                empty,
                "id",
                &[
                    ("size", Some(&size)),
                    ("compression", None),
                    ("chunkSize", None),
                ],
            )),
            "Disk" if attr(e, "fileRef").as_deref() == Some(file_id) => Some(tag(
                e,
                empty,
                "fileRef",
                &[("format", Some(STREAM_OPTIMIZED_FORMAT))],
            )),
            _ => None,
        }
    })
}

/// Replaces every `VirtualSystemType` that names no `vmx-` version (VirtualBox writes
/// `virtualbox-2.2`) with `hardware` (`vmx-21`): VCD refuses other families.
pub fn vmware_system_type(doc: &str, hardware: &str) -> Result<String> {
    let mut inside = false;
    rewrite(doc, |event, raw| match event {
        Event::Start(e) => {
            inside = local(e) == "VirtualSystemType";
            None
        }
        Event::Text(t) if inside => {
            inside = false;
            let value = t.decode().ok()?;
            // Several families may be listed ("vmx-13 vmx-21"); one VMware one is enough.
            let vmware = value.split_whitespace().any(|v| v.starts_with("vmx-"));
            (!vmware).then(|| hardware.to_owned())
        }
        Event::End(_) if inside => {
            inside = false;
            Some(format!("{hardware}{raw}"))
        }
        _ => None,
    })
}

/// The value of the VMware `ExtraConfig` entry `key`.
pub fn extra_config(doc: &str, key: &str) -> Option<String> {
    let root = crate::xml::parse(doc, OVF_DEPTH).ok()?;
    let entry = root
        .descendants()
        .find(|n| n.name == "ExtraConfig" && n.attr("key") == Some(key));
    Some(entry?.attr("value")?.to_owned())
}

/// Sets the VMware `ExtraConfig` entry `key` to `value` in a VCD `VirtualHardwareSection`:
/// the entry's value if it has one, else a new entry after the last `Item`, where OVF puts
/// extension elements.
pub fn set_extra_config(doc: &str, key: &str, value: &str) -> Result<String> {
    if extra_config(doc, key).is_some() {
        return rewrite(doc, |event, _| match event {
            Event::Start(e) | Event::Empty(e)
                if local(e) == "ExtraConfig" && attr(e, "key").as_deref() == Some(key) =>
            {
                Some(tag(
                    e,
                    matches!(event, Event::Empty(_)),
                    "key",
                    &[("value", Some(value))],
                ))
            }
            _ => None,
        });
    }
    let (mut vmw, mut ovf, mut after_items) = (None, None, None);
    events(doc, |event, _, end| match event {
        Event::Start(e) | Event::Empty(e) => {
            for a in e.attributes().flatten() {
                let ns = a.normalized_value(XmlVersion::Implicit1_0);
                let (Some(p), Ok(ns)) = (a.key.prefix(), ns) else {
                    continue;
                };
                let prefix = String::from_utf8_lossy(a.key.local_name().as_ref()).into_owned();
                match ns.as_ref() {
                    VMW_NS if p.as_ref() == b"xmlns" => vmw = Some(prefix),
                    OVF_NS if p.as_ref() == b"xmlns" => ovf = Some(prefix),
                    _ => {}
                }
            }
        }
        Event::End(e) if e.local_name().as_ref() == b"Item" => after_items = Some(end),
        _ => {}
    })?;
    let missing =
        |why: &str| Error::Protocol(format!("can't add {key} to the hardware section: {why}"));
    let vmw = vmw.ok_or_else(|| missing("no VMware OVF namespace"))?;
    let ovf = ovf.ok_or_else(|| missing("no OVF namespace"))?;
    let at = after_items.ok_or_else(|| missing("it has no items"))?;
    let entry = format!(
        "\n    <{vmw}:ExtraConfig {ovf}:required=\"false\" {vmw}:key=\"{}\" {vmw}:value=\"{}\"/>",
        escape(key),
        escape(value)
    );
    Ok(format!("{}{entry}{}", &doc[..at], &doc[at..]))
}
