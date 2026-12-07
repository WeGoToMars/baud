//! A small owned XML tree, for OVF descriptors and vSphere's SOAP replies. Elements go by local
//! name (namespace prefixes dropped); attributes keep their written keys (`ovf:id`), and are
//! looked up by local name. Namespace declarations are left out.
//!
//! The depth limit is the caller's: dropping, walking and writing a tree recurse once per
//! level, so a hostile document must not get deep enough to overflow a thread's stack.

use std::str::FromStr;

use quick_xml::escape::resolve_xml_entity;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

pub use quick_xml::escape::escape;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Node {
    /// Local name, without a namespace prefix.
    pub name: String,
    /// `(key as written, unescaped value)`.
    pub attrs: Vec<(String, String)>,
    /// The text inside; left empty when it is only whitespace between child elements.
    pub text: String,
    pub children: Vec<Node>,
}

impl Node {
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn child_mut(&mut self, name: &str) -> Option<&mut Node> {
        self.children.iter_mut().find(|c| c.name == name)
    }

    pub fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// Every element below this one, depth first.
    pub fn descendants(&self) -> impl Iterator<Item = &Node> {
        let mut todo: Vec<&Node> = self.children.iter().rev().collect();
        std::iter::from_fn(move || {
            let n = todo.pop()?;
            todo.extend(n.children.iter().rev());
            Some(n)
        })
    }

    /// Follows child names; `None` as soon as one is missing.
    pub fn path(&self, names: &[&str]) -> Option<&Node> {
        names.iter().try_fold(self, |n, name| n.child(name))
    }

    /// A child's text, `None` when the child is absent or blank.
    pub fn text_of(&self, name: &str) -> Option<&str> {
        self.child(name)
            .map(|c| c.text.as_str())
            .filter(|t| !t.trim().is_empty())
    }

    pub fn parse_of<T: FromStr>(&self, name: &str) -> Option<T> {
        self.text_of(name)?.trim().parse().ok()
    }

    pub fn bool_of(&self, name: &str) -> Option<bool> {
        parse_bool(self.text_of(name)?)
    }

    /// An attribute by local name, whatever its prefix.
    pub fn attr(&self, local: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.rsplit(':').next() == Some(local))
            .map(|(_, v)| v.as_str())
    }

    /// The `xsi:type`, under whatever prefix the document bound to the XSI namespace (vCenter
    /// uses `xsi`, vcsim `_XMLSchema-instance`). A prefix on the value is dropped.
    pub fn xsi_type(&self) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k.split_once(':').is_some_and(|(_, local)| local == "type"))
            .map(|(_, v)| v.rsplit(':').next().unwrap_or(v))
    }

    /// A text-only element.
    pub fn leaf(name: &str, text: &str) -> Node {
        Node {
            name: name.into(),
            text: text.into(),
            ..Default::default()
        }
    }
}

/// An `xsd:boolean`.
pub fn parse_bool(s: &str) -> Option<bool> {
    match s.trim() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn start(e: &BytesStart<'_>) -> Result<Node, String> {
    let name = String::from_utf8_lossy(e.local_name().as_ref()).into_owned();
    let mut attrs = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(|e| e.to_string())?;
        if a.key.as_ref() == b"xmlns" || a.key.prefix().is_some_and(|p| p.as_ref() == b"xmlns") {
            continue;
        }
        let key = String::from_utf8_lossy(a.key.as_ref()).into_owned();
        let value = a
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|e| e.to_string())?
            .into_owned();
        attrs.push((key, value));
    }
    Ok(Node {
        name,
        attrs,
        ..Default::default()
    })
}

/// Parses a whole document into a synthetic root whose children are the top-level elements.
/// Elements nested deeper than `max_depth` make it an error.
pub fn parse(xml: &str, max_depth: usize) -> Result<Node, String> {
    let mut reader = Reader::from_str(xml);
    let mut stack = vec![Node::default()];
    loop {
        match reader
            .read_event()
            .map_err(|e| format!("at byte {}: {e}", reader.buffer_position()))?
        {
            Event::Start(_) if stack.len() > max_depth => {
                return Err("it's too deeply nested".into());
            }
            Event::Start(e) => stack.push(start(&e)?),
            Event::Empty(e) => {
                let node = start(&e)?;
                stack.last_mut().expect("root").children.push(node);
            }
            Event::End(_) => {
                let mut node = stack.pop().expect("balanced");
                if !node.children.is_empty() && node.text.trim().is_empty() {
                    node.text.clear();
                }
                stack
                    .last_mut()
                    .ok_or("unbalanced end tag")?
                    .children
                    .push(node);
            }
            Event::Text(t) => {
                let s = t.decode().map_err(|e| e.to_string())?;
                stack.last_mut().expect("root").text.push_str(&s);
            }
            Event::CData(t) => {
                let s = t.decode().map_err(|e| e.to_string())?;
                stack.last_mut().expect("root").text.push_str(&s);
            }
            Event::GeneralRef(r) => {
                let cur = &mut stack.last_mut().expect("root").text;
                if let Some(c) = r.resolve_char_ref().map_err(|e| e.to_string())? {
                    cur.push(c);
                } else {
                    let name = r.decode().map_err(|e| e.to_string())?;
                    cur.push_str(
                        resolve_xml_entity(&name)
                            .ok_or_else(|| format!("unknown entity &{name};"))?,
                    );
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if stack.len() != 1 {
        return Err("the document ends early".into());
    }
    Ok(stack.pop().expect("root"))
}
