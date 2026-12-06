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
            for child in mutate
                .children
                .iter()
                .filter(|child| !is_header_field(child))
            {
                // The stop is named inside the change element; older
                // producers put it beside it.
                let user_stop_code = stop_level
                    .then(|| {
                        child
                            .field("userstopcode")
                            .or_else(|| mutate.field("userstopcode"))
                    })
                    .flatten()
                    .map(str::to_owned);
                if stop_level && user_stop_code.is_none() {
                    tracing::debug!(
                        change = child.name,
                        "skipping KV17 stop mutation without a stop"
                    );
                    continue;
                }
                let passage_sequence = child
                    .field("passagesequencenumber")
                    .or_else(|| mutate.field("passagesequencenumber"))
                    .and_then(|value| value.parse().ok())
                    .unwrap_or(0);
                mutations.push(Kv17Mutation {
                    journey: journey.clone(),
                    reinforcement,
                    timestamp,
                    change: change_of(child, stop_level),
                    user_stop_code,
                    passage_sequence,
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
        ("CANCEL", false) | ("SHORTEN", true) => JourneyChange::Cancel,
        ("RECOVER", _) => JourneyChange::Recover,
        ("MUTATIONMESSAGE", _) => node
            .field("reasoncontent")
            .or_else(|| node.field("advicecontent"))
            .filter(|text| !text.is_empty())
            .map_or_else(
                || JourneyChange::Other("MUTATIONMESSAGE".to_owned()),
                |text| JourneyChange::Message(text.to_owned()),
            ),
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
        assert_eq!(mutation.journey.realtime_id().to_string(), "HTM:34:340033");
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

    const SHORTEN: &[u8] = include_bytes!("../../tests/fixtures/ndov/kv17-arr-shorten.xml");

    #[test]
    fn skipped_stop_with_its_explanation() {
        let mutations = parse(SHORTEN).unwrap();
        assert_eq!(mutations.len(), 2);
        assert_eq!(mutations[0].change, JourneyChange::Cancel);
        assert_eq!(mutations[0].user_stop_code.as_deref(), Some("66210420"));
        assert_eq!(mutations[0].passage_sequence, 0);
        assert_eq!(
            mutations[0].journey.realtime_id().to_string(),
            "ARR:26201:1086"
        );
        let JourneyChange::Message(text) = &mutations[1].change else {
            panic!("expected a message, got {:?}", mutations[1].change);
        };
        assert!(text.starts_with("Deze halte vervalt tijdelijk"));
        assert_eq!(mutations[1].user_stop_code.as_deref(), Some("66210420"));
    }

    #[test]
    fn broken_document_is_an_error() {
        assert!(parse(b"<a>").is_err());
    }
}
