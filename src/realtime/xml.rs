//! A minimal XML element tree for the NDOV parsers.
//!
//! The producers disagree on namespace prefixes (a default namespace,
//! `tmi8:`, `ns2:`, …), so prefixes are stripped and elements are matched by
//! local name. The documents are small, so a whole tree is simpler to query
//! than a stream of events.

use quick_xml::{
    Reader,
    events::{BytesStart, Event},
};

use super::ParseError;

/// An element with its attributes, namespace prefixes stripped.
#[derive(Debug, Default)]
pub(super) struct Element {
    pub name: String,
    /// Namespace declarations are left out.
    pub attrs: Vec<(String, String)>,
    pub text: String,
    pub children: Vec<Element>,
}

impl Element {
    /// Parses the document into a tree, returning its root element.
    pub fn parse(xml: &[u8]) -> Result<Self, ParseError> {
        let mut reader = Reader::from_reader(xml);
        let mut stack: Vec<Self> = Vec::new();
        let mut root = None;
        let mut buffer = Vec::new();
        loop {
            let event = reader
                .read_event_into(&mut buffer)
                .map_err(|error| ParseError(error.to_string()))?;
            match event {
                Event::Start(start) => stack.push(Self::open(&start)),
                Event::Empty(start) => close(Self::open(&start), &mut stack, &mut root),
                Event::End(_) => {
                    let element = stack
                        .pop()
                        .ok_or_else(|| ParseError("unbalanced end tag".into()))?;
                    close(element, &mut stack, &mut root);
                }
                Event::Text(text) => {
                    if let Some(element) = stack.last_mut() {
                        let text = text
                            .decode()
                            .map_err(|error| ParseError(error.to_string()))?;
                        element.text.push_str(&text);
                    }
                }
                Event::CData(data) => {
                    if let Some(element) = stack.last_mut() {
                        element.text.push_str(&String::from_utf8_lossy(&data));
                    }
                }
                Event::Eof => break,
                _ => {}
            }
            buffer.clear();
        }
        if !stack.is_empty() {
            return Err(ParseError("unexpected end of document".into()));
        }
        root.ok_or_else(|| ParseError("empty document".into()))
    }

    /// An element without children or text yet, from its start tag.
    fn open(start: &BytesStart<'_>) -> Self {
        let attrs = start
            .attributes()
            .flatten()
            .filter_map(|attr| {
                let key = local_name(attr.key.as_ref());
                if key == "xmlns" || attr.key.as_ref().starts_with(b"xmlns:") {
                    return None;
                }
                Some((key, attr.unescape_value().ok()?.into_owned()))
            })
            .collect();
        Self {
            name: local_name(start.name().as_ref()),
            attrs,
            ..Self::default()
        }
    }

    /// The trimmed text, `None` when there is none: producers write absent
    /// values as empty elements as often as they leave them out.
    pub fn value(&self) -> Option<&str> {
        let text = self.text.trim();
        (!text.is_empty()).then_some(text)
    }

    /// The trimmed, non-empty text of the first child with this name.
    pub fn field(&self, name: &str) -> Option<&str> {
        self.child(name)?.value()
    }

    /// The first child with this name.
    pub fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    /// Every child with this name, in document order.
    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    /// The value of the attribute with this local name.
    pub fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// Every descendant (not `self`) with this name, outermost first, not
    /// descending into matches.
    pub fn all(&self, name: &str) -> Vec<&Self> {
        let mut found = Vec::new();
        self.collect_all(name, &mut found);
        found
    }

    fn collect_all<'a>(&'a self, name: &str, found: &mut Vec<&'a Self>) {
        for child in &self.children {
            if child.name == name {
                found.push(child);
            } else {
                child.collect_all(name, found);
            }
        }
    }
}

/// Attaches a finished element to its parent, or makes it the root.
fn close(element: Element, stack: &mut [Element], root: &mut Option<Element>) {
    match stack.last_mut() {
        Some(parent) => parent.children.push(element),
        None => *root = Some(element),
    }
}

/// The name without its namespace prefix.
fn local_name(raw: &[u8]) -> String {
    let local = raw.rsplit(|&byte| byte == b':').next().unwrap_or(raw);
    String::from_utf8_lossy(local).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_prefixes_and_namespace_declarations() {
        let root = Element::parse(
            br#"<a:root xmlns:a="x" xmlns="y" a:Status="Actueel"><a:item> 1 </a:item><item/><other><item>deep</item></other></a:root>"#,
        )
        .unwrap();
        assert_eq!(root.name, "root");
        assert_eq!(root.attrs, [("Status".to_owned(), "Actueel".to_owned())]);
        assert_eq!(root.field("item"), Some("1"));
        assert_eq!(root.children_named("item").count(), 2);
        assert_eq!(root.children_named("item").nth(1).unwrap().value(), None);
        assert_eq!(root.all("item").len(), 3);
    }

    #[test]
    fn broken_documents_are_errors() {
        assert!(Element::parse(b"<a><b></a>").is_err());
        assert!(Element::parse(b"<a>").is_err());
        assert!(Element::parse(b"").is_err());
    }
}
