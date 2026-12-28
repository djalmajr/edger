//! The directives with which an app publishes and subscribes to events.

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use edger_orchestrator::sse_directive::{
    parse_publish, parse_subscribe, SSE_PUBLISH_HEADER, SSE_SUBSCRIBE_HEADER,
};
use tear_pbt::prelude::*;

/// Text with what would end a line, a field or an event in the stream.
fn text() -> Gen<String> {
    let characters = vec![
        'a', 'Z', '0', '.', '_', ':', '-', ',', ' ', '\r', '\n', '\0', 'é', '"',
    ];
    gens::string_of(gens::constant_from(characters), 0..=6)
}

fn topic() -> Gen<String> {
    gens::string_of(
        gens::constant_from(vec!['a', 'Z', '0', '.', '_', ':', '-']),
        1..=4,
    )
}

fn ends_a_line(text: &str) -> bool {
    text.contains(['\r', '\n', '\0'])
}

/// An event is delivered as it was published or refused as a whole: never cut,
/// never changed, never with a field that could write another line of the stream.
#[tear_pbt::test(runs = 5_000)]
fn an_event_is_delivered_as_published_or_not_at_all() {
    let field = gens::one_of([topic(), text()]);
    let topics = gens::frequency([(4, topic()), (1, text())]);
    let event = gens::tuple((
        topics,
        text(),
        gens::option(field.clone()),
        gens::option(field),
    ));
    property(gens::vec(event, 1..=3), |cx, events| {
        let headers: Vec<_> = events
            .iter()
            .map(|(topic, data, event, id)| {
                let body =
                    serde_json::json!({"topic": topic, "data": data, "event": event, "id": id});
                (
                    SSE_PUBLISH_HEADER.to_string(),
                    URL_SAFE_NO_PAD.encode(body.to_string()),
                )
            })
            .collect();
        let read = parse_publish(&headers);
        cx.collect(if read.is_ok() { "delivered" } else { "refused" });
        let Ok(read) = read else { return };
        prop_assert_eq!(read.len(), events.len());
        for (read, (topic, data, event, id)) in read.iter().zip(&events) {
            prop_assert_eq!(&read.topic, topic);
            prop_assert_eq!(&read.data, data);
            prop_assert_eq!(&read.event, event);
            prop_assert_eq!(&read.id, id);
            prop_assert!(!ends_a_line(&read.topic) && !read.data.contains('\0'));
            prop_assert!(!read.event.as_deref().is_some_and(ends_a_line));
            prop_assert!(!read.id.as_deref().is_some_and(ends_a_line));
        }
    })
    .cover("delivered", 5.0)
    .cover("refused", 5.0)
    .check();
}

/// Whoever subscribes gets the topics that the app wrote, each one a topic that
/// an app can publish to.
#[tear_pbt::test(runs = 2_000)]
fn a_topic_that_is_subscribed_can_be_published() {
    let topics = gens::vec(gens::frequency([(6, topic()), (1, text())]), 0..=9);
    property(topics, |cx, topics| {
        let header = (SSE_SUBSCRIBE_HEADER.to_string(), topics.join(","));
        let read = parse_subscribe(&[header]);
        cx.collect(if read.is_ok() { "accepted" } else { "refused" });
        let Ok(read) = read else { return };
        let read = read.unwrap_or_default();
        prop_assert!(!read.is_empty());
        for topic in read {
            let body = serde_json::json!({"topic": topic, "data": ""}).to_string();
            let header = (SSE_PUBLISH_HEADER.to_string(), URL_SAFE_NO_PAD.encode(body));
            prop_assert!(parse_publish(&[header]).is_ok());
        }
    })
    .cover("accepted", 10.0)
    .cover("refused", 10.0)
    .check();
}
