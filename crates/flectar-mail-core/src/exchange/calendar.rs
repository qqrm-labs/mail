//! Exchange calendars over Exchange Web Services.
//!
//! Each Calendar folder the Exchange mailbox has becomes a calendar row of
//! the account's EWS connection, its EWS folder id as the calendar's url.
//! Items are pulled incrementally with SyncFolderItems, whose sync state is
//! the calendar's sync token, and each calendar item is turned into an
//! iCalendar event so the rest of the app reads it like any server event.

use super::client::EwsClient;
use crate::caldav::sync::Synced;
use crate::calendar::{escape, fmt_utc, parse_ics, push_prop};
use crate::db::{Db, repo};
use crate::error::Result;
use crate::events::NewEventInfo;
use crate::models::now_ms;
use ews::sync_folder_hierarchy::{Change as FolderChange, SyncFolderHierarchy};
use ews::sync_folder_items::{Change as ItemChange, SyncFolderItems};
use ews::{BaseFolderId, BaseShape, Folder, FolderShape, ItemShape, Message, RealItem};

/// The most changes one SyncFolderItems request asks for.
const CHANGES_PER_REQUEST: u16 = 100;
/// The most batches one calendar sync handles in one cycle.
const BATCHES_PER_SYNC: usize = 20;

/// One EWS calendar connection's cycle: list the Exchange calendars, then
/// pull each enabled one's changes.
pub(crate) async fn sync_connection(
    db: &Db,
    client: &EwsClient,
    cfg: &repo::caldav::ConnectionConfig,
) -> Result<Synced> {
    let account_id = cfg.account_id;
    // The hierarchy comes in pages: read them all before any calendar is
    // judged missing.
    let mut folders = Vec::new();
    let mut state = None;
    loop {
        let hierarchy = client
            .call(SyncFolderHierarchy {
                folder_shape: FolderShape {
                    base_shape: BaseShape::Default,
                    additional_properties: None,
                },
                sync_folder_id: Some(BaseFolderId::DistinguishedFolderId {
                    id: "msgfolderroot".to_string(),
                    change_key: None,
                    mailbox: None,
                }),
                sync_state: state.clone(),
            })
            .await?;
        for change in hierarchy.changes.inner {
            if let FolderChange::Create { folder } | FolderChange::Update { folder } = change
                && let Folder::CalendarFolder {
                    folder_id: Some(id),
                    display_name,
                    ..
                } = folder
            {
                folders.push((id.id, display_name.unwrap_or_else(|| "Calendar".into())));
            }
        }
        state = Some(hierarchy.sync_state);
        if hierarchy.includes_last_folder_in_range {
            break;
        }
    }
    let mut calendar_ids = Vec::new();
    let mut listed = std::collections::HashSet::new();
    for (ews_id, name) in folders {
        listed.insert(ews_id.clone());
        let connection = cfg.clone();
        let calendar_id = db
            .write(move |conn| {
                repo::caldav::upsert_calendar(conn, &connection, &ews_id, Some(&name), None, false)
            })
            .await?;
        calendar_ids.push(calendar_id);
    }
    // A calendar the server no longer lists is let go of, with its events,
    // instead of being synced against a dead folder every cycle.
    let connection_id = cfg.id;
    db.write(move |conn| repo::caldav::retain_calendars(conn, connection_id, &listed))
        .await?;
    let mut synced = Synced {
        changed: false,
        new_events: Vec::new(),
        calendar_error: None,
    };
    for calendar_id in calendar_ids {
        match sync_calendar(db, client, account_id, calendar_id).await {
            Ok((changed, new_events)) => {
                synced.changed |= changed;
                synced.add_new_events(new_events);
            }
            Err(error) => {
                synced
                    .calendar_error
                    .get_or_insert_with(|| format!("calendar {calendar_id}: {error}"));
            }
        }
    }
    Ok(synced)
}

/// Pulls one calendar's changes. Returns whether anything changed and the
/// events the incremental pull newly found.
async fn sync_calendar(
    db: &Db,
    client: &EwsClient,
    account_id: i64,
    calendar_id: i64,
) -> Result<(bool, Vec<NewEventInfo>)> {
    let (url, sync_token) = db
        .read(move |conn| {
            let calendar = repo::caldav::get_calendar(conn, calendar_id)?.ok_or_else(|| {
                crate::error::CoreError::NotFound(format!("calendar {calendar_id}"))
            })?;
            let (_, sync_token) = repo::caldav::sync_state(conn, calendar_id)?;
            Ok((calendar.url, sync_token))
        })
        .await?;
    let mut incremental = sync_token.is_some();
    let mut state = sync_token;
    let mut new_events = Vec::new();
    let mut changed = false;
    let mut batches = 0;
    let mut restarted = false;
    loop {
        let message = match client
            .call(SyncFolderItems {
                item_shape: ItemShape {
                    base_shape: BaseShape::Default,
                    // The item's own calendar carries the series (RRULE,
                    // exceptions) that the flat fields lose.
                    include_mime_content: Some(true),
                    additional_properties: None,
                },
                sync_folder_id: BaseFolderId::FolderId {
                    id: url.clone(),
                    change_key: None,
                },
                sync_state: state.clone(),
                ignore: None,
                max_changes_returned: CHANGES_PER_REQUEST,
                sync_scope: None,
            })
            .await
        {
            Ok(message) => message,
            // The stored token may have expired on the server: list the
            // calendar from the start once, as the mail sync does.
            Err(crate::error::CoreError::Ews(error))
                if state.is_some() && !restarted && error.is_invalid_sync_state() =>
            {
                db.write(move |conn| {
                    repo::caldav::set_sync_state(conn, calendar_id, None, None, now_ms())
                })
                .await?;
                state = None;
                restarted = true;
                // The listing starts over, so its events are not new ones.
                incremental = false;
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut added = Vec::new();
        let mut updated = Vec::new();
        let mut removed = Vec::new();
        for change in message.changes.inner {
            match change {
                ItemChange::Create { item } => added.push(item),
                ItemChange::Update { item } => updated.push(item),
                ItemChange::Delete { item_id } => removed.push(item_id.id),
                ItemChange::ReadFlagChange { .. } => {}
            }
        }
        let last = message.includes_last_item_in_range;
        let next = message.sync_state;
        if !added.is_empty() || !updated.is_empty() || !removed.is_empty() {
            changed = true;
            let fresh = db
                .write(move |conn| {
                    let tx = conn.transaction()?;
                    let mut fresh = Vec::new();
                    for item in added.iter().chain(&updated) {
                        let Some(message) = item.inner_message() else {
                            continue;
                        };
                        let Some(ics) = ics_of(message) else {
                            continue;
                        };
                        let Some(href) = message.item_id.as_ref().map(|id| id.id.as_str()) else {
                            continue;
                        };
                        let etag = message
                            .item_id
                            .as_ref()
                            .and_then(|id| id.change_key.as_deref())
                            .unwrap_or_default()
                            .to_owned();
                        // An occurrence or exception of a series keeps the
                        // series' UID: storing it would overwrite the master
                        // row the local expander reads. Nothing needs
                        // merging either: the server keeps the master's
                        // calendar whole. Measured on grommunio: a modified
                        // occurrence puts a RECURRENCE-ID VEVENT and an
                        // EXDATE into it, and deleting the exception removes
                        // them again (MS-OXWSCAL's series item).
                        if message.recurrence_id.is_some() {
                            continue;
                        }
                        let events = parse_ics(&ics);
                        let Some(master) = events
                            .iter()
                            .find(|event| event.recurrence_id_ms.is_none())
                            .or_else(|| events.first())
                        else {
                            continue;
                        };
                        // The same guard from the calendar itself, for a
                        // server that leaves the EWS field out.
                        if master.recurrence_id_ms.is_some() {
                            continue;
                        }
                        let inserted = repo::calendar::upsert_remote(
                            &tx,
                            account_id,
                            calendar_id,
                            href,
                            &etag,
                            &ics,
                            master,
                        )?;
                        if inserted {
                            fresh.push(NewEventInfo {
                                summary: master.summary.clone(),
                                starts_at: master.starts_at_ms,
                                all_day: master.all_day,
                            });
                        }
                    }
                    for href in &removed {
                        repo::calendar::delete_by_href(&tx, calendar_id, href)?;
                    }
                    tx.commit()?;
                    Ok(fresh)
                })
                .await?;
            if incremental {
                new_events.extend(fresh);
            }
        }
        let saved = next.clone();
        db.write(move |conn| {
            repo::caldav::set_sync_state(conn, calendar_id, None, Some(&saved), now_ms())
        })
        .await?;
        state = Some(next);
        batches += 1;
        if last || batches >= BATCHES_PER_SYNC {
            break;
        }
    }
    Ok((changed, new_events))
}

/// The iCalendar of one Exchange calendar item: the item's own MIME
/// calendar when the server sends it (a series keeps its RRULE and
/// exceptions there), else what its flat fields describe.
fn ics_of(message: &Message) -> Option<String> {
    if let Some(mime) = &message.mime_content
        && let Some(raw) = crate::mime::decode_base64_transfer(mime.content.as_bytes())
    {
        // A calendar item's MIME content is the iCalendar stream itself; a
        // mail item's is an RFC 822 message that carries it as a part.
        if crate::mime::decoded_looks_like_calendar(&raw) {
            return Some(String::from_utf8_lossy(&raw).into_owned());
        }
        let parsed = crate::sync::ingest::parse_or_text(&raw);
        if let Some(ics) = crate::sync::ingest::calendar_parts(&parsed)
            .into_iter()
            .find(|part| part.to_ascii_uppercase().contains("BEGIN:VEVENT"))
        {
            return Some(ics);
        }
        tracing::warn!("Exchange calendar item MIME content held no calendar part");
    }
    ics_for(message)
}

/// One Exchange calendar item as an iCalendar event, as much as EWS tells.
fn ics_for(item: &Message) -> Option<String> {
    let start = item.start.clone()?;
    let end = item.end.clone();
    let start_ms = start.0.unix_timestamp() * 1000;
    let all_day = item.is_all_day_event.unwrap_or(false);
    let uid = item
        .uid
        .clone()
        .filter(|uid| !uid.trim().is_empty())
        .unwrap_or_else(|| {
            format!(
                "ews-{}@better-mail",
                item.item_id
                    .as_ref()
                    .map(|id| id.id.as_str())
                    .unwrap_or("item")
            )
        });
    let mut ics = String::from(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//Better Mail//Exchange//EN\r\nBEGIN:VEVENT\r\n",
    );
    // A server value can hold anything: UID is TEXT and is escaped.
    push_prop(&mut ics, "UID", &escape(&uid));
    push_prop(&mut ics, "DTSTAMP", &fmt_utc(now_ms()));
    if all_day {
        // An all-day event is a civil date: take the date the server's own
        // offset names, not its UTC instant, which can be the day before.
        push_prop(&mut ics, "DTSTART;VALUE=DATE", &date_of(start));
        if let Some(end) = end {
            push_prop(&mut ics, "DTEND;VALUE=DATE", &date_of(end));
        }
    } else {
        push_prop(&mut ics, "DTSTART", &fmt_utc(start_ms));
        if let Some(end) = end {
            push_prop(&mut ics, "DTEND", &fmt_utc(end.0.unix_timestamp() * 1000));
        }
    }
    if let Some(subject) = &item.subject {
        push_prop(&mut ics, "SUMMARY", &escape(subject));
    }
    if let Some(location) = item.location.as_deref().filter(|l| !l.trim().is_empty()) {
        push_prop(&mut ics, "LOCATION", &escape(location));
    }
    if let Some(organizer) = item.organizer.as_ref()
        && let Some(email) = organizer.mailbox.email_address.as_deref()
    {
        let value = format!("mailto:{email}");
        match organizer.mailbox.name.as_deref() {
            Some(name) if !name.trim().is_empty() => {
                push_prop(&mut ics, &format!("ORGANIZER;CN={}", escape(name)), &value)
            }
            _ => push_prop(&mut ics, "ORGANIZER", &value),
        }
    }
    for attendees in [&item.required_attendees, &item.optional_attendees]
        .into_iter()
        .flatten()
    {
        for attendee in attendees.iter() {
            if let Some(email) = attendee.mailbox.email_address.as_deref() {
                push_prop(&mut ics, "ATTENDEE", &format!("mailto:{email}"));
            }
        }
    }
    if item.is_cancelled == Some(true) {
        push_prop(&mut ics, "STATUS", "CANCELLED");
    }
    ics.push_str("END:VEVENT\r\nEND:VCALENDAR\r\n");
    Some(ics)
}

/// The civil date of a time, as an all-day event writes it.
fn date_of(time: ews::DateTime) -> String {
    let (year, month, day) = time.0.date().to_calendar_date();
    format!("{year:04}{:02}{day:02}", u8::from(month))
}

/// Answers a meeting request on the Exchange server: accepts, tentatively
/// accepts or declines it, and lets Exchange tell the organizer. `reference`
/// is the EWS id of the item the response refers to.
pub(crate) async fn answer(
    client: &EwsClient,
    reference: &str,
    partstat: &str,
    _comment: Option<&str>,
) -> Result<()> {
    let reference_item_id = ews::ReferenceItemId {
        id: reference.to_owned(),
        change_key: None,
    };
    let item = match partstat {
        "ACCEPTED" => RealItem::AcceptItem { reference_item_id },
        "TENTATIVE" => RealItem::TentativeItem { reference_item_id },
        "DECLINED" => RealItem::DeclineItem { reference_item_id },
        other => {
            return Err(crate::error::CoreError::Other(format!(
                "invalid RSVP response {other:?}"
            )));
        }
    };
    client
        .call(ews::create_item::CreateItem {
            message_disposition: Some(ews::MessageDisposition::SendAndSaveCopy),
            saved_item_folder_id: None,
            items: vec![item],
        })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use base64::prelude::BASE64_STANDARD;

    #[test]
    fn a_calendar_item_becomes_an_ics_event() {
        let item: Message = quick_xml::de::from_str(
            r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
                 <t:ItemId Id="AAA" ChangeKey="BBB"/>
                 <t:Subject>Weekly sync</t:Subject>
                 <t:Start>2026-12-08T12:00:00Z</t:Start>
                 <t:End>2026-12-08T13:00:00Z</t:End>
                 <t:Location>Room 1</t:Location>
                 <t:Organizer>
                   <t:Mailbox>
                     <t:Name>Ana</t:Name>
                     <t:EmailAddress>ana@example.com</t:EmailAddress>
                   </t:Mailbox>
                 </t:Organizer>
               </t:CalendarItem>"#,
        )
        .unwrap();
        let ics = ics_for(&item).unwrap();
        let events = parse_ics(&ics);
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.summary.as_deref(), Some("Weekly sync"));
        assert_eq!(event.location.as_deref(), Some("Room 1"));
        assert_eq!(event.organizer.as_deref(), Some("ana@example.com"));
        assert_eq!(event.uid, "ews-AAA@better-mail");
    }

    #[test]
    fn a_series_with_an_exception_keeps_both_events() {
        // Taken from grommunio after exchangelib changed one occurrence and
        // deleted another: the master carries RRULE and EXDATE, and the
        // exception its RECURRENCE-ID.
        let calendar = "BEGIN:VCALENDAR\r\nMETHOD:PUBLISH\r\nPRODID:gromox-oxcical\r\nVERSION:2.0\r\n\
BEGIN:VTIMEZONE\r\nTZID:UTC\r\nBEGIN:STANDARD\r\nDTSTART:16010101T000000\r\n\
TZOFFSETFROM:+0000\r\nTZOFFSETTO:+0000\r\nEND:STANDARD\r\nEND:VTIMEZONE\r\n\
BEGIN:VEVENT\r\nRRULE:FREQ=WEEKLY;INTERVAL=1;BYDAY=MO;COUNT=3;WKST=MO\r\n\
EXDATE;TZID=UTC:20270222T100000\r\nUID:series@test.local\r\n\
SUMMARY:exchangelib exception probe\r\nDTSTART;TZID=UTC:20270208T100000\r\n\
DTEND;TZID=UTC:20270208T110000\r\nX-MICROSOFT-CDO-INSTTYPE:1\r\nEND:VEVENT\r\n\
BEGIN:VEVENT\r\nUID:series@test.local\r\n\
RECURRENCE-ID;TZID=UTC:20270215T100000\r\n\
SUMMARY:exchangelib modified occurrence\r\nDTSTART;TZID=UTC:20270215T120000\r\n\
DTEND;TZID=UTC:20270215T130000\r\nX-MICROSOFT-CDO-INSTTYPE:3\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";

        let events = parse_ics(calendar);
        assert_eq!(events.len(), 2);
        let master = events
            .iter()
            .find(|event| event.recurrence_id_ms.is_none())
            .expect("the master");
        assert!(
            master
                .rrule
                .as_deref()
                .is_some_and(|rule| rule.contains("FREQ=WEEKLY"))
        );
        let exception = events
            .iter()
            .find(|event| event.recurrence_id_ms.is_some())
            .expect("the exception");
        assert_eq!(
            exception.summary.as_deref(),
            Some("exchangelib modified occurrence")
        );
        // The deleted occurrence stays an EXDATE for the expander.
        let (_, left_out) = crate::calendar::repetition(calendar);
        assert_eq!(left_out.len(), 1);
    }

    #[test]
    fn an_all_day_event_keeps_the_servers_date() {
        let item: Message = quick_xml::de::from_str(
            r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
                 <t:ItemId Id="AAA" ChangeKey="BBB"/>
                 <t:Subject>Holiday</t:Subject>
                 <t:Start>2026-12-15T00:00:00+05:00</t:Start>
                 <t:End>2026-12-16T00:00:00+05:00</t:End>
                 <t:IsAllDayEvent>true</t:IsAllDayEvent>
               </t:CalendarItem>"#,
        )
        .unwrap();
        let ics = ics_for(&item).unwrap();
        // The date the server names, not its UTC instant (the day before).
        assert!(ics.contains("DTSTART;VALUE=DATE:20261215"), "{ics}");
        assert!(ics.contains("DTEND;VALUE=DATE:20261216"), "{ics}");
    }

    #[test]
    fn an_exception_item_is_told_by_its_recurrence_id() {
        let item: Message = quick_xml::de::from_str(
            r#"<t:CalendarItem xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types">
                 <t:ItemId Id="AAA" ChangeKey="BBB"/>
                 <t:Subject>Weekly sync</t:Subject>
                 <t:Start>2026-12-15T12:00:00Z</t:Start>
                 <t:End>2026-12-15T13:00:00Z</t:End>
                 <t:RecurrenceId>2026-12-08T12:00:00Z</t:RecurrenceId>
               </t:CalendarItem>"#,
        )
        .unwrap();
        assert!(item.recurrence_id.is_some());
    }

    #[test]
    fn a_series_keeps_its_rrule_from_the_item_mime() {
        // A recurring meeting's flat fields carry only one start; the
        // series itself lives in the calendar part.
        let calendar = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
                        UID:series@example.com\r\nDTSTART:20261208T120000Z\r\n\
                        DTEND:20261208T130000Z\r\nRRULE:FREQ=WEEKLY;COUNT=4\r\n\
                        SUMMARY:Weekly sync\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let raw = format!(
            "From: Ana <ana@example.com>\r\nTo: me@example.com\r\n\
             Subject: Weekly sync\r\nMIME-Version: 1.0\r\n\
             Content-Type: text/calendar; method=REQUEST; charset=UTF-8\r\n\
             Content-Transfer-Encoding: 7bit\r\n\r\n{calendar}"
        );
        let message = Message {
            mime_content: Some(ews::MimeContent {
                character_set: None,
                content: BASE64_STANDARD.encode(raw),
            }),
            ..Message::default()
        };
        let ics = ics_of(&message).unwrap();
        assert!(ics.contains("RRULE:FREQ=WEEKLY"));
        assert!(ics.contains("UID:series@example.com"));
    }

    #[test]
    fn a_bare_calendar_mime_content_keeps_its_rrule() {
        // A calendar item's MIME content is the iCalendar stream itself, not
        // an RFC 822 message that carries it.
        let calendar = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\n\
                        UID:series@example.com\r\nDTSTART:20261208T120000Z\r\n\
                        RRULE:FREQ=WEEKLY;COUNT=4\r\nSUMMARY:Weekly sync\r\n\
                        END:VEVENT\r\nEND:VCALENDAR\r\n";
        let message = Message {
            mime_content: Some(ews::MimeContent {
                character_set: None,
                content: BASE64_STANDARD.encode(calendar),
            }),
            ..Message::default()
        };
        let ics = ics_of(&message).unwrap();
        assert!(ics.contains("RRULE:FREQ=WEEKLY"));
    }
}
