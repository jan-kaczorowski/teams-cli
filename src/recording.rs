//! Meeting recordings announced in a chat. Teams posts one message per
//! recording. The desktop cache keeps its body, a `URIObject` listing the
//! recording and its transcript; Microsoft Graph replaces the body with an
//! `eventDetail` that carries the recording link only.

use std::future::Future;

use serde::Serialize;
use serde_json::{Value, json};

use crate::error::AppError;
use crate::graph::Page;

/// The most pages of messages one call reads.
pub const MAX_PAGES: u16 = 20;

/// Rendered rows carry the visible text of a message, which holds neither form.
pub fn rendered_rows_unsupported() -> AppError {
    AppError::Unsupported(
        "messages recordings needs the recording links inside a message, which the rendered rows of a dedicated browser profile do not contain; use a Graph profile or a desktop profile that reads the Teams cache"
            .into(),
    )
}

/// Recording messages that produced no row.
#[derive(Debug, Default, PartialEq, Eq, Serialize)]
pub struct Skipped {
    /// The message has no link: the recording is still being processed, or
    /// it failed.
    pub without_link: usize,
    /// The message holds a URL, but no link where this parser reads one.
    pub unreadable: usize,
}

/// The recordings found in one or more pages of a chat's messages.
#[derive(Debug, Serialize)]
pub struct Scan {
    /// The recordings of every page read, newest first, with the continuation
    /// of the last page read.
    #[serde(flatten)]
    pub page: Page,
    pub pages_read: u16,
    pub skipped: Skipped,
    /// Why reading ended before the pages asked for were read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<Interrupted>,
}

/// The failure of a page after the first, in the terms of the error envelope.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Interrupted {
    pub kind: &'static str,
    pub message: String,
    pub retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after_seconds: Option<u64>,
}

/// Read pages of messages, newest first, starting at `cursor`. Reading stops
/// after `pages` pages, at the oldest message, or once `stop_after`
/// recordings are found. When a page after the first fails in a way a later
/// call can get past (throttling, a service or transport error), the pages
/// read so far are returned with the failure and the cursor of the failed
/// page. Any other failure fails the scan.
pub async fn scan<F, Fut>(
    mut fetch: F,
    cursor: Option<String>,
    pages: u16,
    stop_after: Option<usize>,
) -> Result<Scan, AppError>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: Future<Output = Result<Page, AppError>>,
{
    let mut page = fetch(cursor).await?;
    let mut items = Vec::new();
    let mut skipped = Skipped::default();
    let mut pages_read = 1;
    let mut interrupted = None;
    loop {
        project(&page.items, &mut items, &mut skipped);
        let enough = stop_after.is_some_and(|wanted| items.len() >= wanted);
        if pages_read >= pages || enough || page.next_cursor.is_none() {
            break;
        }
        match fetch(page.next_cursor.clone()).await {
            Ok(next) => page = next,
            Err(error) => {
                if !matches!(
                    error,
                    AppError::RateLimit(_)
                        | AppError::Api(_)
                        | AppError::Io(_)
                        | AppError::Unexpected(_)
                ) {
                    return Err(error);
                }
                let contract = error.contract();
                interrupted = Some(Interrupted {
                    kind: contract.kind,
                    message: error.to_string(),
                    retryable: contract.retryable,
                    retry_after_seconds: match error {
                        AppError::RateLimit(seconds) => seconds,
                        _ => None,
                    },
                });
                break;
            }
        }
        pages_read += 1;
    }
    page.items = items;
    Ok(Scan {
        page,
        pages_read,
        skipped,
        interrupted,
    })
}

/// Append a row for each recording message, reduced to the fields a caller
/// needs to fetch the recording or its transcript, and count the recording
/// messages that give none.
fn project(messages: &[Value], rows: &mut Vec<Value>, skipped: &mut Skipped) {
    for message in messages {
        let found = match from_body(message) {
            Found::Other => from_event_detail(message),
            found => found,
        };
        match found {
            Found::Recording(found) => rows.push(json!({
                "message_id": message["id"],
                "created": message["createdDateTime"],
                "title": found.title,
                "duration_seconds": found.duration_seconds,
                "recording_url": found.recording_url,
                "transcript_url": found.transcript_url,
                "transcript_id": found.transcript_id,
            })),
            Found::WithoutLink => skipped.without_link += 1,
            Found::Unreadable => skipped.unreadable += 1,
            Found::Other => {}
        }
    }
}

enum Found {
    Recording(Recording),
    WithoutLink,
    Unreadable,
    /// Not a recording message.
    Other,
}

#[derive(Default)]
struct Recording {
    title: Option<String>,
    duration_seconds: Option<u64>,
    recording_url: Option<String>,
    transcript_url: Option<String>,
    transcript_id: Option<String>,
}

fn from_body(message: &Value) -> Found {
    let Some(body) = message["body"]["content"]
        .as_str()
        .filter(|body| body.contains("Video.2/CallRecording"))
    else {
        return Found::Other;
    };
    let link = |kind: &str| {
        let tag = tag_after(body, &format!("<item type=\"{kind}\""))?;
        let uri = attr(tag, "uri").filter(|uri| !uri.is_empty())?;
        Some((uri, attr(tag, "id").filter(|id| !id.is_empty())))
    };
    let video = link("onedriveForBusinessVideo");
    let transcript = link("onedriveForBusinessTranscript");
    if video.is_none() && transcript.is_none() {
        // Teams also posts start and progress messages that carry no links
        // yet. A body that does hold a URL keeps it somewhere else.
        return if body.contains("https://") {
            Found::Unreadable
        } else {
            Found::WithoutLink
        };
    }
    let (transcript_url, transcript_id) = transcript.unzip();
    Found::Recording(Recording {
        title: between(body, "<Title>", "</Title>")
            .map(unescape)
            .filter(|title| !title.is_empty()),
        duration_seconds: tag_after(body, "<RecordingContent")
            .and_then(|tag| attr(tag, "duration"))
            .and_then(|text| clock_seconds(&text)),
        recording_url: video.map(|(uri, _)| uri),
        transcript_url,
        transcript_id: transcript_id.flatten(),
    })
}

fn from_event_detail(message: &Value) -> Found {
    let detail = &message["eventDetail"];
    if !detail["@odata.type"]
        .as_str()
        .is_some_and(|kind| kind.ends_with(".callRecordingEventMessageDetail"))
    {
        return Found::Other;
    }
    let text = |key: &str| detail[key].as_str().filter(|text| !text.is_empty());
    let Some(recording_url) = text("callRecordingUrl") else {
        // A recording that is still being processed, or failed, has no link;
        // a finished one always does.
        return if text("callRecordingStatus") == Some("success") {
            Found::Unreadable
        } else {
            Found::WithoutLink
        };
    };
    Found::Recording(Recording {
        title: text("callRecordingDisplayName").map(String::from),
        duration_seconds: text("callRecordingDuration").and_then(iso_seconds),
        recording_url: Some(recording_url.to_owned()),
        ..Recording::default()
    })
}

/// The text of the tag that starts with `prefix`, up to its closing `>`.
fn tag_after<'a>(body: &'a str, prefix: &str) -> Option<&'a str> {
    let start = body.find(prefix)?;
    let rest = &body[start..];
    Some(&rest[..rest.find('>')?])
}

fn attr(tag: &str, name: &str) -> Option<String> {
    let needle = format!(" {name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')?;
    Some(unescape(&tag[start..start + end]))
}

fn between<'a>(text: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = text.find(open)? + open.len();
    let end = text[start..].find(close)?;
    Some(&text[start..start + end])
}

fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Whole seconds of a `[d.]h:mm:ss[.fraction]` duration.
fn clock_seconds(text: &str) -> Option<u64> {
    let mut parts = text.split(':');
    let (head, minutes, seconds) = (parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() {
        return None;
    }
    let (days, hours) = match head.split_once('.') {
        Some((days, hours)) => (days.parse::<u64>().ok()?, hours),
        None => (0, head),
    };
    let whole = seconds.split_once('.').map_or(seconds, |(whole, _)| whole);
    let (hours, minutes, whole): (u64, u64, u64) = (
        hours.parse().ok()?,
        minutes.parse().ok()?,
        whole.parse().ok()?,
    );
    if minutes >= 60 || whole >= 60 {
        return None;
    }
    days.checked_mul(24)?
        .checked_add(hours)?
        .checked_mul(3600)?
        .checked_add(minutes * 60 + whole)
}

/// Whole seconds of an ISO 8601 duration of days, hours, minutes and seconds,
/// such as `PT1H2M3.5S`.
fn iso_seconds(text: &str) -> Option<u64> {
    let rest = text.strip_prefix('P')?;
    let (date, time) = rest.split_once('T').unwrap_or((rest, ""));
    if date.is_empty() && time.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for (part, units) in [
        (date, &[('D', 86_400)][..]),
        (time, &[('H', 3_600), ('M', 60), ('S', 1)]),
    ] {
        let mut rest = part;
        for &(unit, seconds) in units {
            if let Some((number, tail)) = rest.split_once(unit) {
                let whole = match (unit, number.split_once('.')) {
                    ('S', Some((whole, _))) => whole,
                    _ => number,
                };
                total = whole
                    .parse::<u64>()
                    .ok()?
                    .checked_mul(seconds)
                    .and_then(|part| total.checked_add(part))?;
                rest = tail;
            }
        }
        if !rest.is_empty() {
            return None;
        }
    }
    Some(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &str = r#"<URIObject type="Video.2/CallRecording.1" uri=""><Title>Review &amp; Plan</Title><a href="https://contoso-my.sharepoint.com/:v:/g/personal/alex/tok">Play</a><RecordingContent contentTypes="Recording+Transcript" timestamp="2026-12-04T10:02:28Z" duration="0:38:50.34"><item type="video" uri="" /><item type="amsTranscript" uri="https://ams.example/transcript" /><item type="onedriveForBusinessVideo" uri="https://contoso-my.sharepoint.com/:v:/g/personal/alex/tok" driveId="b!d" driveItemId="01A" /><item type="onedriveForBusinessTranscript" uri="https://contoso-my.sharepoint.com/personal/alex/_api/v2.1/drives/b!d/items/01A/versions/current/media/transcripts/t-1/content" id="t-1" driveId="b!d" driveItemId="01A" /></RecordingContent></URIObject>"#;

    fn message(id: &str, content: &str) -> Value {
        json!({"id": id, "createdDateTime": "2026-12-04T10:44:44Z", "body": {"content": content}})
    }

    /// Rows and skip counts of one page of messages.
    fn projected(messages: &[Value]) -> (Vec<Value>, Skipped) {
        let (mut rows, mut skipped) = (Vec::new(), Skipped::default());
        project(messages, &mut rows, &mut skipped);
        (rows, skipped)
    }

    fn rows(messages: &[Value]) -> Vec<Value> {
        projected(messages).0
    }

    fn event(detail: Value) -> Value {
        json!({
            "id": "9",
            "createdDateTime": "2026-12-04T10:44:44Z",
            "messageType": "systemEventMessage",
            "body": {"contentType": "html", "content": "<systemEventMessage/>"},
            "eventDetail": detail,
        })
    }

    #[test]
    fn extracts_links_and_metadata_from_a_cached_recording_message() {
        let rows = rows(&[message("1", BODY)]);
        assert_eq!(
            rows,
            [json!({
                "message_id": "1",
                "created": "2026-12-04T10:44:44Z",
                "title": "Review & Plan",
                "duration_seconds": 2330,
                "recording_url": "https://contoso-my.sharepoint.com/:v:/g/personal/alex/tok",
                "transcript_url": "https://contoso-my.sharepoint.com/personal/alex/_api/v2.1/drives/b!d/items/01A/versions/current/media/transcripts/t-1/content",
                "transcript_id": "t-1",
            })]
        );
    }

    #[test]
    fn extracts_the_recording_link_from_a_graph_event() {
        let rows = rows(&[event(json!({
            "@odata.type": "#microsoft.graph.callRecordingEventMessageDetail",
            "callRecordingStatus": "success",
            "callRecordingDisplayName": "Review & Plan",
            "callRecordingUrl": "https://contoso-my.sharepoint.com/:v:/g/personal/alex/tok",
            "callRecordingDuration": "PT38M50S",
        }))]);
        assert_eq!(
            rows,
            [json!({
                "message_id": "9",
                "created": "2026-12-04T10:44:44Z",
                "title": "Review & Plan",
                "duration_seconds": 2330,
                "recording_url": "https://contoso-my.sharepoint.com/:v:/g/personal/alex/tok",
                "transcript_url": null,
                "transcript_id": null,
            })]
        );
    }

    #[test]
    fn skips_graph_events_that_are_not_a_finished_recording() {
        let pending = event(json!({
            "@odata.type": "#microsoft.graph.callRecordingEventMessageDetail",
            "callRecordingStatus": "initial",
            "callRecordingUrl": null,
        }));
        let other = event(json!({
            "@odata.type": "#microsoft.graph.callEndedEventMessageDetail",
            "callRecordingUrl": "https://contoso-my.sharepoint.com/:v:/g/personal/alex/tok",
        }));
        let (rows, skipped) = projected(&[pending, other]);
        assert!(rows.is_empty());
        assert_eq!(
            skipped,
            Skipped {
                without_link: 1,
                unreadable: 0
            }
        );
    }

    #[test]
    fn skips_ordinary_messages() {
        let (rows, skipped) = projected(&[
            message("1", "hello"),
            message("2", "<p>see https://example.com</p>"),
        ]);
        assert!(rows.is_empty());
        assert_eq!(skipped, Skipped::default());
    }

    #[test]
    fn skips_recording_messages_without_any_link() {
        let body = r#"<URIObject type="Video.2/CallRecording.1"><RecordingContent duration="0:00:00"><item type="video" uri="" /><item type="onedriveForBusinessVideo" uri="" /><item type="onedriveForBusinessTranscript" uri="" id="t-1" /></RecordingContent></URIObject>"#;
        let (rows, skipped) = projected(&[message("1", body)]);
        assert!(rows.is_empty());
        assert_eq!(
            skipped,
            Skipped {
                without_link: 1,
                unreadable: 0
            }
        );
    }

    #[test]
    fn counts_recording_messages_whose_link_is_not_where_it_is_read() {
        let renamed = BODY
            .replace("onedriveForBusinessVideo", "sharePointVideo")
            .replace("onedriveForBusinessTranscript", "sharePointTranscript");
        let finished_without_url = event(json!({
            "@odata.type": "#microsoft.graph.callRecordingEventMessageDetail",
            "callRecordingStatus": "success",
            "callRecordingUrl": null,
        }));
        let (rows, skipped) = projected(&[message("1", &renamed), finished_without_url]);
        assert!(rows.is_empty());
        assert_eq!(
            skipped,
            Skipped {
                without_link: 0,
                unreadable: 2
            }
        );
    }

    fn page(items: Vec<Value>, next_cursor: Option<&str>) -> Page {
        Page {
            items,
            next_cursor: next_cursor.map(String::from),
            next_offset: None,
            truncated: next_cursor.is_some(),
            source: Some("desktop_cache"),
            partial: None,
            viewer: None,
        }
    }

    /// Scan a chat of three pages: a recording on the first and third, and a
    /// recording without a link on the second. Returns the cursors asked for.
    async fn scan_chat(
        cursor: Option<&str>,
        pages: u16,
        stop_after: Option<usize>,
    ) -> (Scan, Vec<Option<String>>) {
        let pending =
            r#"<URIObject type="Video.2/CallRecording.1"><RecordingContent /></URIObject>"#;
        let asked = std::cell::RefCell::new(Vec::new());
        let scan = scan(
            |cursor| {
                asked.borrow_mut().push(cursor.clone());
                let page = match cursor.as_deref() {
                    None => page(vec![message("1", BODY), message("2", "hello")], Some("c1")),
                    Some("c1") => page(vec![message("3", pending)], Some("c2")),
                    Some("c2") => page(vec![message("4", BODY)], None),
                    other => panic!("unexpected cursor {other:?}"),
                };
                async move { Ok(page) }
            },
            cursor.map(String::from),
            pages,
            stop_after,
        )
        .await
        .unwrap();
        (scan, asked.into_inner())
    }

    fn ids(scan: &Scan) -> Vec<&str> {
        scan.page
            .items
            .iter()
            .map(|row| row["message_id"].as_str().unwrap())
            .collect()
    }

    #[tokio::test]
    async fn one_page_is_read_unless_more_are_asked_for() {
        let (scan, asked) = scan_chat(None, 1, None).await;
        assert_eq!(asked, [None]);
        assert_eq!(ids(&scan), ["1"]);
        assert_eq!(scan.pages_read, 1);
        assert_eq!(scan.page.next_cursor.as_deref(), Some("c1"));
        assert!(scan.page.truncated);
    }

    #[tokio::test]
    async fn pages_are_followed_up_to_the_page_limit() {
        let (scan, asked) = scan_chat(None, 2, None).await;
        assert_eq!(asked, [None, Some("c1".into())]);
        assert_eq!(ids(&scan), ["1"]);
        assert_eq!(scan.pages_read, 2);
        assert_eq!(scan.skipped.without_link, 1);
        assert_eq!(scan.page.next_cursor.as_deref(), Some("c2"));
        assert!(scan.page.truncated);
    }

    #[tokio::test]
    async fn reading_ends_at_the_oldest_message() {
        let (scan, asked) = scan_chat(None, MAX_PAGES, None).await;
        assert_eq!(asked.len(), 3);
        assert_eq!(ids(&scan), ["1", "4"]);
        assert_eq!(scan.pages_read, 3);
        assert_eq!(scan.page.next_cursor, None);
        assert!(!scan.page.truncated);
        assert_eq!(scan.page.source, Some("desktop_cache"));
    }

    #[tokio::test]
    async fn reading_stops_once_enough_recordings_are_found() {
        let (scan, asked) = scan_chat(None, MAX_PAGES, Some(1)).await;
        assert_eq!(asked, [None]);
        assert_eq!(ids(&scan), ["1"]);
        assert_eq!(scan.page.next_cursor.as_deref(), Some("c1"));

        let (scan, asked) = scan_chat(Some("c1"), MAX_PAGES, Some(1)).await;
        assert_eq!(asked, [Some("c1".into()), Some("c2".into())]);
        assert_eq!(ids(&scan), ["4"]);
        assert_eq!(scan.pages_read, 2);
    }

    #[tokio::test]
    async fn a_failed_first_page_fails_the_scan() {
        let result = scan(
            |_| async { Err(AppError::Api("gone".into())) },
            None,
            2,
            None,
        )
        .await;
        assert!(matches!(result, Err(AppError::Api(_))));
    }

    #[tokio::test]
    async fn a_later_failure_that_resuming_cannot_fix_fails_the_scan() {
        for failure in [
            || AppError::Auth("expired".into()),
            || AppError::Permission("denied".into()),
            || AppError::NotFound("gone".into()),
            || AppError::InvalidInput("bad cursor".into()),
            || AppError::Desktop("signed out".into()),
        ] {
            let expected = failure().contract().kind;
            let result = scan(
                |cursor| async move {
                    match cursor {
                        None => Ok(page(vec![message("1", BODY)], Some("c1"))),
                        Some(_) => Err(failure()),
                    }
                },
                None,
                2,
                None,
            )
            .await;
            assert_eq!(result.unwrap_err().contract().kind, expected);
        }
    }

    #[tokio::test]
    async fn a_service_or_transport_failure_on_a_later_page_is_resumable() {
        for failure in [
            || AppError::Api("bad gateway".into()),
            || AppError::Unexpected("unreachable".into()),
        ] {
            let scan = scan(
                |cursor| async move {
                    match cursor {
                        None => Ok(page(vec![message("1", BODY)], Some("c1"))),
                        Some(_) => Err(failure()),
                    }
                },
                None,
                2,
                None,
            )
            .await
            .unwrap();
            assert_eq!(ids(&scan), ["1"]);
            assert_eq!(scan.page.next_cursor.as_deref(), Some("c1"));
            assert_eq!(scan.interrupted.unwrap().kind, failure().contract().kind);
        }
    }

    #[tokio::test]
    async fn a_failed_later_page_keeps_what_was_read_and_where_to_resume() {
        let scan = scan(
            |cursor| async move {
                match cursor.as_deref() {
                    None => Ok(page(vec![message("1", BODY)], Some("c1"))),
                    Some("c1") => Ok(page(vec![message("2", BODY)], Some("c2"))),
                    Some(_) => Err(AppError::RateLimit(Some(30))),
                }
            },
            None,
            MAX_PAGES,
            None,
        )
        .await
        .unwrap();
        assert_eq!(ids(&scan), ["1", "2"]);
        assert_eq!(scan.pages_read, 2);
        assert_eq!(scan.page.next_cursor.as_deref(), Some("c2"));
        assert!(scan.page.truncated);
        assert_eq!(
            scan.interrupted,
            Some(Interrupted {
                kind: "rate_limit",
                message: "Microsoft Graph throttled the request".into(),
                retryable: true,
                retry_after_seconds: Some(30),
            })
        );
        assert_eq!(
            serde_json::to_value(&scan).unwrap()["interrupted"],
            json!({
                "kind": "rate_limit",
                "message": "Microsoft Graph throttled the request",
                "retryable": true,
                "retry_after_seconds": 30,
            })
        );
    }

    #[test]
    fn a_scan_serializes_as_a_page_with_its_counts() {
        let scan = Scan {
            page: page(Vec::new(), Some("c1")),
            pages_read: 2,
            skipped: Skipped {
                without_link: 1,
                unreadable: 0,
            },
            interrupted: None,
        };
        assert_eq!(
            serde_json::to_value(&scan).unwrap(),
            json!({
                "items": [],
                "next_cursor": "c1",
                "truncated": true,
                "source": "desktop_cache",
                "pages_read": 2,
                "skipped": {"without_link": 1, "unreadable": 0},
            })
        );
    }

    #[test]
    fn a_recording_without_a_transcript_has_null_transcript_fields() {
        for body in [
            BODY.replace("onedriveForBusinessTranscript", "other"),
            BODY.replace(
                r#"uri="https://contoso-my.sharepoint.com/personal/alex/_api/v2.1/drives/b!d/items/01A/versions/current/media/transcripts/t-1/content""#,
                r#"uri="""#,
            ),
        ] {
            let rows = rows(&[message("1", &body)]);
            assert_eq!(rows.len(), 1, "{body}");
            assert!(rows[0]["recording_url"].is_string());
            assert!(rows[0]["transcript_url"].is_null(), "{body}");
            assert!(rows[0]["transcript_id"].is_null(), "{body}");
        }
    }

    #[test]
    fn durations_are_whole_seconds_and_unreadable_ones_are_absent() {
        assert_eq!(clock_seconds("0:38:50.34"), Some(2330));
        assert_eq!(clock_seconds("1.02:00:01"), Some(93_601));
        assert_eq!(clock_seconds("38:50"), None);
        assert_eq!(clock_seconds("0:61:00"), None);
        assert_eq!(iso_seconds("PT1H2M3.5S"), Some(3723));
        assert_eq!(iso_seconds("P1DT1S"), Some(86_401));
        assert_eq!(iso_seconds("PT0S"), Some(0));
        assert_eq!(iso_seconds("P"), None);
        assert_eq!(iso_seconds("PT5X"), None);
        assert_eq!(iso_seconds("P1M"), None);
        assert_eq!(clock_seconds("18446744073709551615:00:00"), None);
        assert_eq!(iso_seconds("PT18446744073709551615H"), None);
    }
}
