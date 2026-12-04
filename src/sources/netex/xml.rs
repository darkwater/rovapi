//! A streaming scanner that hands out selected XML records as small trees.
//!
//! NeTEx files are hundreds of megabytes, so the document is never held in
//! memory: only one record (a `Line`, a `ServiceJourney`, ...) is built at a
//! time, passed to the callback and dropped.

use std::io::BufRead;

use quick_xml::{Reader, events::Event};

use super::ParseError;

/// One element with its relevant attributes, text and children.
#[derive(Debug, Default)]
pub(super) struct Node {
    /// The local name, without namespace prefix.
    pub name: String,
    /// The `id` attribute (not `gml:id`).
    pub id: String,
    /// The `ref` attribute.
    pub reference: String,
    /// The `type` attribute.
    pub kind: String,
    /// The `order` attribute.
    pub order: String,
    /// The text content, trimmed, for elements without children.
    pub text: String,
    pub children: Vec<Node>,
}

impl Node {
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    pub fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> {
        self.children.iter().filter(move |c| c.name == name)
    }

    /// The text of the first child with this name, if it is not empty.
    pub fn text_of(&self, name: &str) -> Option<&str> {
        self.child(name)
            .map(|c| c.text.as_str())
            .filter(|t| !t.is_empty())
    }

    /// The `ref` of the first child with this name, if it is not empty.
    pub fn ref_of(&self, name: &str) -> Option<&str> {
        self.child(name)
            .map(|c| c.reference.as_str())
            .filter(|t| !t.is_empty())
    }

    /// Follows a chain of child names.
    pub fn path(&self, names: &[&str]) -> Option<&Node> {
        let mut node = self;
        for name in names {
            node = node.child(name)?;
        }
        Some(node)
    }
}

/// Whether the scan should keep going.
pub(super) enum Flow {
    Continue,
    Stop,
}

fn is_record(name: &[u8]) -> bool {
    matches!(
        name,
        b"PublicationTimestamp"
            | b"ValidBetween"
            | b"Operator"
            | b"Branding"
            | b"Line"
            | b"ScheduledStopPoint"
            | b"PassengerStopAssignment"
            | b"DestinationDisplay"
            | b"Route"
            | b"RouteLink"
            | b"RoutePoint"
            | b"ServiceJourneyPattern"
            | b"TimeDemandType"
            | b"AvailabilityCondition"
            | b"DayType"
            | b"DayTypeAssignment"
            | b"ServiceJourney"
            | b"Block"
            | b"VehicleType"
    )
}

fn make_node(e: &quick_xml::events::BytesStart<'_>) -> Node {
    let mut node = Node {
        name: String::from_utf8_lossy(e.local_name().as_ref()).into_owned(),
        ..Node::default()
    };
    for attr in e.attributes().with_checks(false).flatten() {
        let target = match attr.key.as_ref() {
            b"id" => &mut node.id,
            b"ref" => &mut node.reference,
            b"type" => &mut node.kind,
            b"order" => &mut node.order,
            _ => continue,
        };
        if let Ok(value) = attr.unescape_value() {
            *target = value.into_owned();
        }
    }
    node
}

/// Reads the document and calls `on_record` for every record element that is
/// not nested inside another record.
pub(super) fn scan(
    reader: impl BufRead,
    mut on_record: impl FnMut(Node) -> Flow,
) -> Result<(), ParseError> {
    let mut reader = Reader::from_reader(reader);
    let mut buf = Vec::new();
    let mut stack: Vec<Node> = Vec::new();
    loop {
        buf.clear();
        let event = reader.read_event_into(&mut buf).map_err(|e| {
            ParseError(format!(
                "XML error at byte {}: {e}",
                reader.error_position()
            ))
        })?;
        match event {
            Event::Start(e) if !stack.is_empty() || is_record(e.local_name().as_ref()) => {
                stack.push(make_node(&e));
            }
            Event::Empty(e) => {
                if !stack.is_empty() {
                    let node = make_node(&e);
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    }
                } else if is_record(e.local_name().as_ref())
                    && matches!(on_record(make_node(&e)), Flow::Stop)
                {
                    return Ok(());
                }
            }
            Event::End(_) => {
                if let Some(mut node) = stack.pop() {
                    node.text = node.text.trim().to_string();
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(node),
                        None => {
                            if matches!(on_record(node), Flow::Stop) {
                                return Ok(());
                            }
                        }
                    }
                }
            }
            Event::Text(t) => {
                if let Some(node) = stack.last_mut()
                    && let Ok(text) = t.decode()
                {
                    node.text.push_str(&text);
                }
            }
            Event::CData(t) => {
                if let Some(node) = stack.last_mut()
                    && let Ok(text) = t.decode()
                {
                    node.text.push_str(&text);
                }
            }
            Event::GeneralRef(r) => {
                if let Some(node) = stack.last_mut() {
                    if let Ok(Some(c)) = r.resolve_char_ref() {
                        node.text.push(c);
                    } else if let Ok(name) = r.decode()
                        && let Some(s) = quick_xml::escape::resolve_predefined_entity(&name)
                    {
                        node.text.push_str(s);
                    }
                }
            }
            Event::Eof => return Ok(()),
            _ => {}
        }
    }
}
