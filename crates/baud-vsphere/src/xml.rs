//! SOAP replies as the shared XML tree, plus escaping and writing for requests. VIM answers are
//! polymorphic (`xsi:type`) and almost every field is optional, which serde models poorly;
//! walking a tree keeps the conversions short and lets unknown fields pass silently.

use std::fmt::Write as _;

pub use baud_image::xml::{Node, escape as esc, parse_bool};

/// Deeper replies are refused: snapshot and delta-disk chains nest, but not this far.
const MAX_DEPTH: usize = 256;

/// Parses a whole reply into a synthetic root whose children are the top-level elements.
pub fn parse(xml: &str) -> Result<Node, String> {
    baud_image::xml::parse(xml, MAX_DEPTH)
}

/// A managed entity's name as typed. The API escapes `/`, `\` and `%` in it as `%2f`, `%5c` and
/// `%25`, and every other `%` starts one of those, so they can be undone one after another.
pub fn entity_name(raw: &str) -> String {
    let name = raw.replace("%2f", "/").replace("%2F", "/");
    let name = name.replace("%5c", "\\").replace("%5C", "\\");
    name.replace("%25", "%")
}

/// The unprefixed `type` attribute: the managed object type of a MoRef, not its `xsi:type`.
pub fn moref_type(node: &Node) -> Option<&str> {
    node.attrs
        .iter()
        .find(|(k, _)| k == "type")
        .map(|(_, v)| v.as_str())
}

/// Writes `node` back out as `<tag …>`, for sending a server's own structure back to it (an
/// import spec, a device). `xsi:type` comes out under the envelope's `xsi` prefix, whatever
/// prefix the server used; other prefixed attributes are dropped, since request bodies sit in
/// the default `urn:vim25` namespace.
pub fn write(node: &Node, tag: &str, out: &mut String) {
    out.push('<');
    out.push_str(tag);
    for (k, v) in &node.attrs {
        let key = match k.split_once(':') {
            Some((_, "type")) => "xsi:type",
            Some(_) => continue,
            None => k.as_str(),
        };
        let _ = write!(out, " {key}=\"{}\"", esc(v));
    }
    if node.children.is_empty() && node.text.is_empty() {
        out.push_str("/>");
        return;
    }
    out.push('>');
    if node.children.is_empty() {
        out.push_str(&esc(&node.text));
    }
    for c in &node.children {
        write(c, &c.name, out);
    }
    let _ = write!(out, "</{tag}>");
}

/// [`write`] under its own name.
#[cfg(test)]
pub fn to_xml(node: &Node) -> String {
    let mut out = String::new();
    write(node, &node.name, &mut out);
    out
}

/// The `<soapenv:Body>` of a reply.
#[cfg(test)]
pub(crate) fn body(xml: &str) -> Node {
    let doc = parse(xml).unwrap();
    doc.path(&["Envelope", "Body"]).unwrap().clone()
}

/// The method response element inside the `<soapenv:Body>`.
#[cfg(test)]
pub(crate) fn response(xml: &str) -> Node {
    body(xml).children.into_iter().next().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Snapshot and delta-disk chains nest deep, but not past 256 levels.
    #[test]
    fn replies_nest_up_to_256_levels() {
        let nest = |depth: usize| format!("{}{}", "<a>".repeat(depth), "</a>".repeat(depth));
        assert!(parse(&nest(256)).is_ok());
        assert!(parse(&nest(257)).is_err_and(|e| e.contains("nested")));
    }

    #[test]
    fn writes_replies_back_with_the_envelopes_xsi_prefix() {
        let doc = parse(
            r#"<r xmlns:XMLSchema-instance="http://www.w3.org/2001/XMLSchema-instance"><spec XMLSchema-instance:type="VirtualMachineImportSpec"><name>a&amp;b</name><pool type="ResourcePool">resgroup-1</pool><summary></summary></spec></r>"#,
        )
        .unwrap();
        let spec = doc.path(&["r", "spec"]).unwrap();
        assert_eq!(
            to_xml(spec),
            "<spec xsi:type=\"VirtualMachineImportSpec\"><name>a&amp;b</name><pool type=\"ResourcePool\">resgroup-1</pool><summary/></spec>"
        );
        assert_eq!(
            parse(&to_xml(spec)).unwrap().children[0]
                .child("name")
                .unwrap()
                .text,
            "a&b"
        );
    }
}
