//! KV17cvlinfo parser.

use super::{
    JourneyChange, Kv17Mutation, ParseError,
    kv6::{Node, parse_journey, parse_timestamp, parse_tree},
};

/// Parses one decompressed KV17cvlinfo document (`VV_TM_PUSH`).
///
/// Malformed records are skipped; only an unparseable document is an error.
pub fn parse(xml: &[u8]) -> Result<Vec<Kv17Mutation>, ParseError> {
    let root = parse_tree(xml)?;
    let mut mutations = Vec::new();
    for info in root.children.iter().filter(|c| c.name == "KV17cvlinfo") {
        let Some((journey, reinforcement)) = info.child("KV17JOURNEY").and_then(parse_journey)
        else {
            tracing::debug!("skipping KV17 record without a valid journey");
            continue;
        };
        for mutate in &info.children {
            let stop_level = match mutate.name.as_str() {
                "KV17MUTATEJOURNEY" => false,
                "KV17MUTATEJOURNEYSTOP" => true,
                _ => continue,
            };
            let Some(timestamp) = mutate.field("timestamp").and_then(parse_timestamp) else {
                tracing::debug!("skipping KV17 mutation without a valid timestamp");
                continue;
            };
            let user_stop_code = if stop_level {
                mutate.field("userstopcode").map(str::to_owned)
            } else {
                None
            };
            // Every child that is not one of the identifying fields is a change.
            let changes = mutate
                .children
                .iter()
                .filter(|child| !is_header_field(child))
                .map(|child| change_of(child, stop_level));
            for change in changes {
                mutations.push(Kv17Mutation {
                    journey: journey.clone(),
                    reinforcement,
                    timestamp,
                    change,
                    user_stop_code: user_stop_code.clone(),
                });
            }
        }
    }
    Ok(mutations)
}

fn is_header_field(node: &Node) -> bool {
    matches!(
        node.name.as_str(),
        "timestamp" | "userstopcode" | "passagesequencenumber"
    )
}

fn change_of(node: &Node, stop_level: bool) -> JourneyChange {
    match (node.name.as_str(), stop_level) {
        ("CANCEL", false) => JourneyChange::Cancel,
        ("RECOVER", false) => JourneyChange::Recover,
        (name, _) => JourneyChange::Other(name.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CANCEL: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv17-rig-cancel.xml");

    #[test]
    fn journey_cancel() {
        let mutations = parse(CANCEL).unwrap();
        assert_eq!(mutations.len(), 1);
        let mutation = &mutations[0];
        assert_eq!(mutation.change, JourneyChange::Cancel);
        assert_eq!(mutation.journey.realtime_id(), "HTM:34:340033");
        assert_eq!(mutation.journey.operating_day.to_string(), "2026-12-04");
        assert_eq!(mutation.reinforcement, 0);
        assert_eq!(mutation.timestamp.to_string(), "2026-12-04T10:27:38.661Z");
        assert_eq!(mutation.user_stop_code, None);
    }

    #[test]
    fn mixed_mutations_default_namespace() {
        let xml = br#"<VV_TM_PUSH xmlns="http://bison.connekt.nl/tmi8/kv17/msg"><KV17cvlinfo>
<KV17JOURNEY><dataownercode>X</dataownercode><lineplanningnumber>L1</lineplanningnumber><operatingday>2026-12-04</operatingday><journeynumber>12</journeynumber><reinforcementnumber>1</reinforcementnumber></KV17JOURNEY>
<KV17MUTATEJOURNEY><timestamp>2026-12-04T12:00:00</timestamp><RECOVER/></KV17MUTATEJOURNEY>
<KV17MUTATEJOURNEY><timestamp>2026-12-04T12:00:00+01:00</timestamp><CHANGEDESTINATION><destinationcode>1</destinationcode></CHANGEDESTINATION></KV17MUTATEJOURNEY>
<KV17MUTATEJOURNEYSTOP><timestamp>2026-12-04T12:01:00+01:00</timestamp><userstopcode>S9</userstopcode><passagesequencenumber>0</passagesequencenumber><CANCEL/></KV17MUTATEJOURNEYSTOP>
<KV17MUTATEJOURNEYSTOP><timestamp>bad</timestamp><userstopcode>S9</userstopcode><SHORTEN/></KV17MUTATEJOURNEYSTOP>
</KV17cvlinfo>
<KV17cvlinfo><KV17JOURNEY><dataownercode>X</dataownercode></KV17JOURNEY><KV17MUTATEJOURNEY><timestamp>2026-12-04T12:00:00Z</timestamp><CANCEL/></KV17MUTATEJOURNEY></KV17cvlinfo>
</VV_TM_PUSH>"#;
        let mutations = parse(xml).unwrap();
        assert_eq!(mutations.len(), 3);
        assert_eq!(mutations[0].change, JourneyChange::Recover);
        assert_eq!(mutations[0].reinforcement, 1);
        // Zone-less timestamps are Amsterdam local time.
        assert_eq!(mutations[0].timestamp.to_string(), "2026-12-04T11:00:00Z");
        assert_eq!(
            mutations[1].change,
            JourneyChange::Other("CHANGEDESTINATION".into())
        );
        assert_eq!(mutations[2].change, JourneyChange::Other("CANCEL".into()));
        assert_eq!(mutations[2].user_stop_code.as_deref(), Some("S9"));
    }

    #[test]
    fn broken_document_is_an_error() {
        assert!(parse(b"<a>").is_err());
    }
}
