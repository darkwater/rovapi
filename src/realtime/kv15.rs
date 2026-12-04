//! KV15messages parser: free-text messages for travellers at stops.

use jiff::Timestamp;

use super::{
    ParseError,
    kv6::{Node, parse_timestamp, parse_tree},
};

/// Identifies a stop message: operator, issue date and number.
#[derive(
    Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct MessageKey {
    pub data_owner: String,
    pub date: String,
    pub number: u32,
}

impl MessageKey {
    pub fn id(&self) -> String {
        format!("{}:{}:{}", self.data_owner, self.date, self.number)
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StopMessage {
    pub key: MessageKey,
    /// Operator stop codes the message is shown at.
    pub user_stop_codes: Vec<String>,
    /// Line planning numbers it concerns; empty for all lines.
    pub lines: Vec<String>,
    /// `CALAMITY`, `PTPROCESS`, `COMMERCIAL` or `MISC`.
    pub priority: String,
    /// `GENERAL`, `ADDITIONAL`, `OVERRULE`, `BOTTOMLINE`, …
    pub kind: String,
    pub starts_at: Option<Timestamp>,
    /// Absent for messages that stay until deleted.
    pub ends_at: Option<Timestamp>,
    pub text: String,
    pub reason: Option<String>,
    pub effect: Option<String>,
    pub measure: Option<String>,
    pub advice: Option<String>,
    pub published_at: Option<Timestamp>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kv15Change {
    Publish(Box<StopMessage>),
    Delete(MessageKey),
}

/// Parses one decompressed KV15messages document (`VV_TM_PUSH`).
pub fn parse(xml: &[u8]) -> Result<Vec<Kv15Change>, ParseError> {
    let root = parse_tree(xml)?;
    let mut changes = Vec::new();
    for messages in root
        .children
        .iter()
        .filter(|child| child.name == "KV15messages")
    {
        for record in &messages.children {
            let Some(key) = message_key(record) else {
                tracing::debug!(record = record.name, "skipping KV15 record without a key");
                continue;
            };
            match record.name.as_str() {
                "STOPMESSAGE" => {
                    changes.push(Kv15Change::Publish(Box::new(stop_message(record, key))));
                }
                "DELETEMESSAGE" => changes.push(Kv15Change::Delete(key)),
                _ => {}
            }
        }
    }
    Ok(changes)
}

fn message_key(record: &Node) -> Option<MessageKey> {
    Some(MessageKey {
        data_owner: record.field("dataownercode")?.to_owned(),
        date: record.field("messagecodedate")?.to_owned(),
        number: record.field("messagecodenumber")?.parse().ok()?,
    })
}

fn stop_message(record: &Node, key: MessageKey) -> StopMessage {
    let list = |container: &str, item: &str| -> Vec<String> {
        record
            .children
            .iter()
            .filter(|child| child.name == container)
            .flat_map(|child| child.children.iter())
            .filter(|child| child.name == item && !child.text.trim().is_empty())
            .map(|child| child.text.trim().to_owned())
            .collect()
    };
    let text = |name: &str| {
        record
            .field(name)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    StopMessage {
        user_stop_codes: list("userstopcodes", "userstopcode"),
        lines: list("lineplanningnumbers", "lineplanningnumber"),
        priority: text("messagepriority").unwrap_or_default(),
        kind: text("messagetype").unwrap_or_default(),
        starts_at: record.field("messagestarttime").and_then(parse_timestamp),
        ends_at: record.field("messageendtime").and_then(parse_timestamp),
        text: text("messagecontent").unwrap_or_default(),
        reason: text("reasoncontent"),
        effect: text("effectcontent"),
        measure: text("measurecontent"),
        advice: text("advicecontent"),
        published_at: record.field("messagetimestamp").and_then(parse_timestamp),
        key,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MESSAGE: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv15-ret-stopmessage.xml");
    const DELETE: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv15-arr-delete.xml");

    #[test]
    fn stop_message() {
        let changes = parse(MESSAGE).unwrap();
        assert_eq!(changes.len(), 1);
        let Kv15Change::Publish(message) = &changes[0] else {
            panic!("expected a message");
        };
        assert_eq!(message.key.id(), "RET:2026-12-04:26");
        assert_eq!(message.user_stop_codes.len(), 19);
        assert_eq!(message.user_stop_codes[0], "HA1039");
        assert!(message.lines.is_empty());
        assert_eq!(message.priority, "CALAMITY");
        assert_eq!(message.ends_at, None);
        assert!(message.text.starts_with("Door een defecte tram"));
        assert_eq!(message.reason, None);
        assert_eq!(
            message.starts_at,
            Some("2026-12-04T11:24:34Z".parse().unwrap())
        );
    }

    #[test]
    fn delete_message_with_prefixed_namespace() {
        let changes = parse(DELETE).unwrap();
        assert_eq!(
            changes,
            [Kv15Change::Delete(MessageKey {
                data_owner: "ARR".to_owned(),
                date: "2026-09-28".to_owned(),
                number: 5,
            })]
        );
    }
}
