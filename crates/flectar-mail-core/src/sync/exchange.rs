//! Exchange accounts: mail sync over Exchange Web Services.
//!
//! One session signs in to the account's EWS endpoint (NTLM, then the
//! server's session cookie), lists the folder hierarchy, and syncs each mail
//! folder's items incrementally. New messages are stored through the shared
//! importer, and the server's sync state is kept so the next sync only asks
//! for changes.

use super::engine::{
    PriorityFetchCmd, RestoreRequest, SyncCmd, SyncCtx, caught_up, check_interval, set_state,
    set_state_error, wait_for_turn,
};
use super::ingest::{self, Delivery, Importer};
use super::pacing::{self, Backoff};
use crate::accounts::credentials::{self, Slot};
use crate::db::repo;
use crate::error::{CoreError, Result};
use crate::events::CoreEvent;
use crate::exchange::client::{EwsClient, ews_url};
use crate::models::{AccountConfig, AccountSettings, now_ms, roles};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ews::sync_folder_hierarchy::Change as FolderChange;
use ews::sync_folder_hierarchy::SyncFolderHierarchy;
use ews::get_item::GetItem;
use ews::sync_folder_items::Change as ItemChange;
use ews::sync_folder_items::SyncFolderItems;
use ews::{
    BaseFolderId, BaseItemId, BaseShape, Folder, FolderShape, ItemShape, OperationResponse,
    RealItem, ResponseClass,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

/// The most item changes one sync handles before it leaves the rest for the
/// next check.
const CHANGES_PER_SYNC: usize = 400;
/// The most item changes one SyncFolderItems request asks for.
const CHANGES_PER_REQUEST: u16 = 100;
/// The most messages one folder sync fetches in one session.
const MESSAGES_PER_SYNC: usize = 100;

/// Everything an Exchange account worker listens to.
pub(crate) struct Inputs {
    pub commands: mpsc::Receiver<SyncCmd>,
    pub reads: mpsc::Receiver<PriorityFetchCmd>,
    pub restores: mpsc::Receiver<RestoreRequest>,
    pub settings: watch::Receiver<AccountSettings>,
}

pub(crate) async fn run(ctx: SyncCtx, mut config: AccountConfig, mut inputs: Inputs) {
    let account_id = config.id;
    let mut waiters: Vec<oneshot::Sender<std::result::Result<(), String>>> = Vec::new();
    let mut next_sync = Some(Instant::now());
    let mut backoff = Backoff::default();
    // Accounts that start together take turns.
    if !wait_for_turn(&ctx, account_id, &mut inputs.commands, &mut waiters).await {
        return;
    }
    loop {
        if next_sync.is_some_and(|at| at <= Instant::now()) {
            let started = now_ms();
            // The next check as the account's settings say, varied a little
            // so accounts don't check together.
            let interval = check_interval(&ctx.db, &config.settings).await;
            next_sync = match sync(&ctx, &config).await {
                Ok(()) => {
                    backoff.reset();
                    set_state(&ctx, account_id, "idle").await;
                    caught_up(&ctx, account_id, started).await;
                    finish(&mut waiters, Ok(()));
                    interval.map(|interval| Instant::now() + pacing::varied(interval))
                }
                Err(error) => {
                    tracing::warn!(account_id, %error, "EWS sync failed");
                    let message = error.to_string();
                    set_state_error(&ctx, account_id, "offline", &message).await;
                    finish(&mut waiters, Err(message));
                    Some(Instant::now() + backoff.after(&error).duration)
                }
            };
        }
        let wake = async {
            match next_sync {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            command = inputs.commands.recv() => match command {
                None | Some(SyncCmd::Shutdown) => return,
                Some(SyncCmd::SyncNow { complete }) => {
                    waiters.extend(complete);
                    next_sync = Some(Instant::now());
                }
                // The mail's bodies are stored with each message.
                Some(SyncCmd::FetchBody { .. }) => {}
                Some(SyncCmd::RunActions) => {
                    if let Err(error) = run_actions(&ctx, &config).await {
                        tracing::warn!(account_id, %error, "Exchange actions failed");
                    }
                }
            },
            read = inputs.reads.recv() => match read {
                None => return,
                Some(PriorityFetchCmd::Body(_)) => {}
                Some(PriorityFetchCmd::Attachment { complete, .. }) => {
                    let _ = complete.send(Err(
                        "attachments of Exchange mail are read from the stored message".into(),
                    ));
                }
                Some(PriorityFetchCmd::Search { complete, .. }) => {
                    let _ = complete.send(Err("Exchange servers can't search yet".into()));
                }
            },
            request = inputs.restores.recv() => match request {
                None => return,
                Some(request) => {
                    let _ = request
                        .complete
                        .send(Err("restoring Exchange mail is not supported yet".into()));
                }
            },
            changed = inputs.settings.changed() => {
                if changed.is_err() {
                    return;
                }
                config.settings = inputs.settings.borrow_and_update().clone();
                next_sync = Some(Instant::now());
            },
            () = wake => {}
        }
    }
}

fn finish(
    waiters: &mut Vec<oneshot::Sender<std::result::Result<(), String>>>,
    result: std::result::Result<(), String>,
) {
    for waiter in waiters.drain(..) {
        let _ = waiter.send(result.clone());
    }
}

/// Signs in and runs the account's due actions.
async fn run_actions(ctx: &SyncCtx, config: &AccountConfig) -> Result<()> {
    let password =
        credentials::load_async(ctx.credentials.clone(), config.id, Slot::Password).await?;
    let client = EwsClient::connect(&ews_url(&config.incoming_host), &config.username, &password)
        .await?;
    crate::exchange::actions::run_due_actions(ctx, config, &client).await
}

/// One sync of the account: sign in, folder hierarchy, then folders' mail.
async fn sync(ctx: &SyncCtx, config: &AccountConfig) -> Result<()> {
    let password = credentials::load_async(ctx.credentials.clone(), config.id, Slot::Password)
        .await?;
    let client = EwsClient::connect(&ews_url(&config.incoming_host), &config.username, &password)
        .await?;
    // Queued actions first, so their server-side changes are what the pull
    // below sees.
    if let Err(error) = crate::exchange::actions::run_due_actions(ctx, config, &client).await {
        tracing::warn!(account_id = config.id, %error, "Exchange actions failed");
    }
    sync_folder_hierarchy(ctx, config, &client).await?;
    let folders = ctx
        .db
        .read({
            let account_id = config.id;
            move |conn| repo::folders::list(conn, Some(account_id))
        })
        .await?;
    for folder in folders {
        if !folder.selectable {
            continue;
        }
        if let Err(error) = sync_folder_items(ctx, config, &client, &folder).await {
            tracing::warn!(folder = %folder.path, %error, "syncing an Exchange folder failed");
        }
    }
    Ok(())
}

/// Lists folders created, updated or deleted on the server since the last
/// sync and keeps the local folder list in step.
async fn sync_folder_hierarchy(
    ctx: &SyncCtx,
    config: &AccountConfig,
    client: &EwsClient,
) -> Result<()> {
    let account_id = config.id;
    let mut state: Option<String> = ctx
        .db
        .read(move |conn| repo::ews::hierarchy_state(conn, account_id))
        .await?;
    let mut changes = Vec::new();
    loop {
        let message = client
            .call(SyncFolderHierarchy {
                folder_shape: FolderShape {
                    base_shape: BaseShape::Default,
                },
                sync_folder_id: Some(BaseFolderId::DistinguishedFolderId {
                    id: "msgfolderroot".to_string(),
                    change_key: None,
                    mailbox: None,
                }),
                sync_state: state.clone(),
            })
            .await?;
        for change in message.changes.inner {
            changes.push(change);
        }
        state = Some(message.sync_state);
        if message.includes_last_folder_in_range {
            break;
        }
    }
    let state = state;
    ctx.db
        .write(move |conn| {
            let tx = conn.transaction()?;
            for change in changes {
                match change {
                    FolderChange::Create { folder } | FolderChange::Update { folder } => {
                        upsert_folder(&tx, account_id, &folder)?;
                    }
                    FolderChange::Delete { folder_id } => {
                        repo::ews::drop_folder(&tx, account_id, &folder_id.id)?;
                    }
                }
            }
            if let Some(state) = state {
                repo::ews::set_hierarchy_state(&tx, account_id, &state)?;
            }
            tx.commit()?;
            Ok(())
        })
        .await
}

/// Adds or updates the local folder standing for one EWS folder. Only mail
/// folders are listed; calendar, contacts, tasks and other non-mail folders
/// stay out.
fn upsert_folder(conn: &rusqlite::Connection, account_id: i64, folder: &Folder) -> Result<()> {
    let Folder::Folder {
        folder_id,
        display_name,
        ..
    } = folder
    else {
        return Ok(());
    };
    let Some(folder_id) = folder_id.as_ref() else {
        return Ok(());
    };
    let Some(name) = display_name.as_deref().map(str::trim).filter(|n| !n.is_empty()) else {
        return Ok(());
    };
    let role = role_for_name(name);
    let folder = repo::folders::upsert_discovered(
        conn,
        account_id,
        name,
        Some("/"),
        role,
        true,
        repo::folders::FolderPermissions::FULL,
    )?;
    repo::ews::set_folder(conn, account_id, &folder_id.id, folder)?;
    Ok(())
}

/// The role a well-known Exchange folder name stands for.
fn role_for_name(name: &str) -> Option<&'static str> {
    match name.to_ascii_lowercase().as_str() {
        "inbox" => Some(roles::INBOX),
        "sent items" | "sent" => Some(roles::SENT),
        "drafts" => Some(roles::DRAFTS),
        "deleted items" | "trash" => Some(roles::TRASH),
        "junk email" | "junk e-mail" | "spam" => Some(roles::SPAM),
        "archive" | "archive mailbox" => Some(roles::ARCHIVE),
        _ => None,
    }
}

/// Syncs one folder's items: creates are fetched and stored, flag changes
/// applied, and deletions removed.
async fn sync_folder_items(
    ctx: &SyncCtx,
    config: &AccountConfig,
    client: &EwsClient,
    folder: &repo::folders::Folder,
) -> Result<()> {
    let account_id = config.id;
    let Some(ews_id) = ctx
        .db
        .read({
            let account_id = account_id;
            let folder_id = folder.id;
            move |conn| repo::ews::folder_id(conn, account_id, folder_id)
        })
        .await?
    else {
        return Ok(());
    };
    let mut state: Option<String> = ctx
        .db
        .read({
            let account_id = account_id;
            let folder_id = folder.id;
            move |conn| repo::ews::folder_state(conn, account_id, folder_id)
        })
        .await?;
    let mut handled = 0;
    let mut stored = 0;
    loop {
        let message = client
            .call(SyncFolderItems {
                item_shape: ItemShape {
                    base_shape: BaseShape::IdOnly,
                    include_mime_content: Some(false),
                    additional_properties: None,
                },
                sync_folder_id: BaseFolderId::FolderId {
                    id: ews_id.clone(),
                    change_key: None,
                },
                sync_state: state.clone(),
                ignore: None,
                max_changes_returned: CHANGES_PER_REQUEST,
                sync_scope: None,
            })
            .await?;
        let mut pending: Vec<RealItem> = Vec::new();
        for change in message.changes.inner {
            handled += 1;
            match change {
                ItemChange::Create { item } => pending.push(item),
                ItemChange::Update { item } => pending.push(item),
                ItemChange::ReadFlagChange { item_id, is_read } => {
                    let item_id = item_id.id;
                    ctx.db
                        .write({
                            let account_id = account_id;
                            let folder_id = folder.id;
                            move |conn| {
                                repo::ews::set_item_read(
                                    conn, account_id, folder_id, &item_id, is_read,
                                )
                            }
                        })
                        .await?;
                }
                ItemChange::Delete { item_id } => {
                    let item_id = item_id.id;
                    ctx.db
                        .write({
                            let account_id = account_id;
                            let folder_id = folder.id;
                            move |conn| {
                                repo::ews::delete_item(conn, account_id, folder_id, &item_id)
                            }
                        })
                        .await?;
                }
            }
        }
        let mut incomplete = false;
        for item in pending {
            if stored >= MESSAGES_PER_SYNC {
                // The rest of this batch is fetched on the next sync, from
                // the state before it.
                incomplete = true;
                break;
            }
            let RealItem::Message(message) = item else {
                // Calendar items and the like are not mail.
                continue;
            };
            let Some(item_id) = message.item_id else {
                continue;
            };
            if fetch_message(
                ctx,
                config,
                client,
                folder,
                &item_id.id,
                item_id.change_key.as_deref(),
            )
            .await?
            {
                stored += 1;
            }
        }
        let last = message.includes_last_item_in_range;
        if incomplete {
            break;
        }
        let next = message.sync_state;
        let folder_id = folder.id;
        let saved = next.clone();
        ctx.db
            .write(move |conn| repo::ews::set_folder_state(conn, account_id, folder_id, &saved))
            .await?;
        state = Some(next);
        if last || handled >= CHANGES_PER_SYNC {
            break;
        }
    }
    Ok(())
}

/// Fetches one message's MIME content and stores it. Returns whether it was
/// stored as a new message.
async fn fetch_message(
    ctx: &SyncCtx,
    config: &AccountConfig,
    client: &EwsClient,
    folder: &repo::folders::Folder,
    item_id: &str,
    change_key: Option<&str>,
) -> Result<bool> {
    let response = client
        .call_raw(GetItem {
            item_shape: ItemShape {
                base_shape: BaseShape::IdOnly,
                include_mime_content: Some(true),
                additional_properties: None,
            },
            item_ids: vec![BaseItemId::ItemId {
                id: item_id.to_owned(),
                change_key: None,
            }],
        })
        .await?;
    let mut messages = response.into_response_messages();
    let Some(ResponseClass::Success(message)) = messages.pop() else {
        return Ok(false);
    };
    for item in message.items.inner {
        let RealItem::Message(message) = item else {
            continue;
        };
        let Some(mime) = message.mime_content else {
            continue;
        };
        let raw = BASE64_STANDARD
            .decode(mime.content.trim())
            .map_err(|error| CoreError::Ews(format!("message content: {error}")))?;
        let received_ms = message
            .date_time_received
            .map(|time| time.0.unix_timestamp() * 1000);
        let seen = message.is_read.unwrap_or(false);
        let draft = message.is_draft.unwrap_or(false);
        let has_attachments = message.has_attachments.unwrap_or(false);
        let size = message.size.and_then(|size| i64::try_from(size).ok());
        return store(
            ctx,
            config,
            folder,
            item_id,
            change_key,
            raw,
            DeliveryFields {
                received_ms,
                seen,
                draft,
                has_attachments,
                size,
            },
        )
        .await;
    }
    Ok(false)
}

/// What the server said about a message besides its content.
struct DeliveryFields {
    received_ms: Option<i64>,
    seen: bool,
    draft: bool,
    has_attachments: bool,
    size: Option<i64>,
}

/// Keep a fetched message: its original on stable storage first, then one
/// durable transaction that makes it part of the account.
async fn store(
    ctx: &SyncCtx,
    config: &AccountConfig,
    folder: &repo::folders::Folder,
    item_id: &str,
    change_key: Option<&str>,
    raw: Vec<u8>,
    fields: DeliveryFields,
) -> Result<bool> {
    let account_id = config.id;
    let (parsed, raw) = tokio::task::spawn_blocking(move || (ingest::parse_or_text(&raw), raw))
        .await
        .map_err(|error| CoreError::Other(error.to_string()))?;
    let path = new_original_path(ctx, account_id);
    crate::file_io::write_durable(&path, &raw, "Exchange message").await?;
    let header_fields = crate::mime::header_fields(&raw);
    drop(raw);
    let calendar_events = ingest::calendar_parts(&parsed);
    let path_string = path.to_string_lossy().into_owned();
    let folder_id = folder.id;
    let folder_role = folder.role.clone();
    let item_id = item_id.to_owned();
    let change_key = change_key.map(str::to_owned);
    let committed = ctx
        .db
        .write_durable(move |tx| {
            // A message the account already has stays where it is.
            if let Some(message_id) = parsed.headers.message_id.as_deref()
                && let Some(existing) = repo::messages::by_message_id(tx, account_id, message_id)?
            {
                repo::ews::record_item(
                    tx,
                    account_id,
                    folder_id,
                    &item_id,
                    change_key.as_deref(),
                    Some(existing.id),
                )?;
                return Ok(None);
            }
            let mut importer = Importer::new(tx, account_id)?;
            let imported = importer.insert(
                tx,
                &parsed.headers,
                &Delivery {
                    folder_id,
                    folder_role: folder_role.as_deref(),
                    uid: None,
                    received_ms: fields.received_ms,
                    seen: fields.seen,
                    flagged: false,
                    draft: fields.draft,
                    has_attachments: fields.has_attachments,
                    size: fields.size,
                    // The device records the answer.
                    receipt_handled: false,
                },
            )?;
            let receipt_threads =
                ingest::store_body(tx, imported.message_id, &path_string, &parsed)?;
            repo::threads::recompute(tx, imported.thread_id)?;
            if !crate::turn_away(tx, imported.message_id)? {
                let sorted = crate::rules::Sorter::load(tx, account_id)?.arrived(
                    tx,
                    imported.message_id,
                    crate::rules::Arrival {
                        headers: Some(header_fields),
                        text: parsed.text.clone(),
                        attachments_known: true,
                    },
                )?;
                if !sorted.unwanted {
                    importer.learn_contacts(tx, &parsed.headers, &imported)?;
                }
                importer.announce(tx, &imported, !sorted.silent())?;
            }
            let message_id = imported.message_id;
            let (mut thread_ids, fresh) = importer.finish(tx)?;
            for thread_id in receipt_threads {
                if !thread_ids.contains(&thread_id) {
                    thread_ids.push(thread_id);
                }
            }
            repo::ews::record_item(
                tx,
                account_id,
                folder_id,
                &item_id,
                change_key.as_deref(),
                Some(message_id),
            )?;
            Ok(Some((message_id, thread_ids, fresh)))
        })
        .await;
    let (message_id, thread_ids, fresh) = match committed {
        Ok(Some(inserted)) => inserted,
        Ok(None) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Ok(false);
        }
        Err(error) => {
            let _ = tokio::fs::remove_file(&path).await;
            return Err(error);
        }
    };
    if let Err(error) = ingest::store_calendar_events(
        ctx,
        account_id,
        vec![(message_id, calendar_events)],
        ingest::Arrival::Received,
    )
    .await
    {
        tracing::warn!(account_id, message_id, %error, "could not record an Exchange message's invitations");
    }
    ctx.bus.emit(CoreEvent::MailUpdated { thread_ids });
    if !fresh.is_empty() {
        ctx.bus.emit(CoreEvent::MailNew {
            account_id,
            thread_ids: fresh,
        });
    }
    Ok(true)
}

fn new_original_path(ctx: &SyncCtx, account_id: i64) -> std::path::PathBuf {
    const ORIGINAL_SUFFIX: &str = ".eml";
    ctx.paths
        .mail_dir(account_id)
        .join(format!("{:032x}{ORIGINAL_SUFFIX}", rand::random::<u128>()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn well_known_folder_names_have_roles() {
        assert_eq!(role_for_name("Inbox"), Some(roles::INBOX));
        assert_eq!(role_for_name("Sent Items"), Some(roles::SENT));
        assert_eq!(role_for_name("Deleted Items"), Some(roles::TRASH));
        assert_eq!(role_for_name("Junk Email"), Some(roles::SPAM));
        assert_eq!(role_for_name("AI"), None);
    }
}
