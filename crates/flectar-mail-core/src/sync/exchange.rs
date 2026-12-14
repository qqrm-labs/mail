//! Exchange accounts: mail sync over Exchange Web Services.
//!
//! Each connection answers the EWS endpoint's NTLM challenge (see
//! [`crate::exchange::http`]), the folder hierarchy is listed, and each mail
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
use crate::error::{CoreError, EwsError, Result};
use crate::events::CoreEvent;
use crate::exchange::client::{EwsClient, ews_url};
use crate::models::{AccountConfig, AccountSettings, now_ms, roles};
use ews::get_folder::GetFolder;
use ews::get_item::GetItem;
use ews::sync_folder_hierarchy::Change as FolderChange;
use ews::sync_folder_hierarchy::SyncFolderHierarchy;
use ews::sync_folder_items::Change as ItemChange;
use ews::sync_folder_items::SyncFolderItems;
use ews::{
    BaseFolderId, BaseItemId, BaseShape, Folder, FolderShape, ItemShape, OperationResponse,
    PathToElement, RealItem, ResponseClass,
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
    let client = EwsClient::connect(
        crate::net::proxy::Owner::Account(config.id),
        &ews_url(&config.incoming_host),
        &config.username,
        &password,
        &config.settings.connection.trusted_certificate_pem,
    )
    .await?;
    crate::exchange::actions::run_due_actions(ctx, config, &client).await
}

/// One sync of the account: sign in, folder hierarchy, then folders' mail.
async fn sync(ctx: &SyncCtx, config: &AccountConfig) -> Result<()> {
    let password =
        credentials::load_async(ctx.credentials.clone(), config.id, Slot::Password).await?;
    let client = EwsClient::connect(
        crate::net::proxy::Owner::Account(config.id),
        &ews_url(&config.incoming_host),
        &config.username,
        &password,
        &config.settings.connection.trusted_certificate_pem,
    )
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
    // Without a state the server lists every folder again, and folders it no
    // longer has (or that hold no mail) can be let go of.
    let mut full_sync = state.is_none();
    let mut restarted = false;
    let mut changes = Vec::new();
    loop {
        let message = match client
            .call(SyncFolderHierarchy {
                folder_shape: FolderShape {
                    base_shape: BaseShape::Default,
                    // The default shape leaves the parent out, and the local
                    // folder tree is built from it. The class tells mail
                    // folders from the calendar, contacts and the rest.
                    additional_properties: Some(vec![
                        PathToElement::FieldURI {
                            field_URI: "folder:ParentFolderId".to_string(),
                        },
                        PathToElement::FieldURI {
                            field_URI: "folder:FolderClass".to_string(),
                        },
                    ]),
                },
                sync_folder_id: Some(BaseFolderId::DistinguishedFolderId {
                    id: "msgfolderroot".to_string(),
                    change_key: None,
                    mailbox: None,
                }),
                sync_state: state.clone(),
            })
            .await
        {
            Ok(message) => message,
            // Exchange forgets sync states (they expire): start the listing
            // over once instead of never syncing the account again.
            Err(CoreError::Ews(error))
                if state.is_some() && !restarted && error.is_invalid_sync_state() =>
            {
                let account_id = config.id;
                ctx.db
                    .write(move |conn| repo::ews::clear_hierarchy_state(conn, account_id))
                    .await?;
                state = None;
                full_sync = true;
                restarted = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        for change in message.changes.inner {
            changes.push(change);
        }
        state = Some(message.sync_state);
        if message.includes_last_folder_in_range {
            break;
        }
    }
    // Top-level folders name the mailbox root as their parent, and the root
    // is not itself one of the folders being synced. Its id is read here so
    // those folders are placed at the top instead of waiting for a parent
    // that never comes.
    // A folder change is the only reason to ask for the root and the roles.
    let places_folders = changes.iter().any(|change| {
        matches!(
            change,
            FolderChange::Create { .. } | FolderChange::Update { .. }
        )
    });
    let root_id = if places_folders {
        mailbox_root_id(client).await?
    } else {
        None
    };
    let roles_by_id = if places_folders {
        well_known_roles(client).await?
    } else {
        Default::default()
    };
    let state = state;
    let threads = ctx
        .db
        .write(move |conn| {
            let tx = conn.transaction()?;
            let mut pending = Vec::new();
            let mut threads = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for change in changes {
                match change {
                    FolderChange::Create { folder } | FolderChange::Update { folder } => {
                        if let Some(entry) = folder_entry(&folder) {
                            let entry = top_level_parent(entry, root_id.as_deref());
                            seen.insert(entry.ews_id.clone());
                            pending.push(entry);
                        }
                    }
                    FolderChange::Delete { folder_id } => {
                        threads.extend(repo::ews::drop_folder(&tx, account_id, &folder_id.id)?);
                    }
                }
            }
            // Let go of the folders the server no longer lists (or that hold
            // no mail) before placing the rest, so children of a dropped
            // folder are left out with it instead of outliving it.
            if full_sync {
                for (ews_id, _) in repo::ews::list(&tx, account_id)? {
                    if !seen.contains(&ews_id) {
                        threads.extend(repo::ews::drop_folder(&tx, account_id, &ews_id)?);
                    }
                }
                loop {
                    let (dropped, moved) = repo::ews::drop_folders_under_missing(&tx, account_id)?;
                    threads.extend(moved);
                    if dropped == 0 {
                        break;
                    }
                }
                // Empty folders the server no longer has go, once their
                // children have too.
                while repo::ews::purge_missing(&tx, account_id)? > 0 {}
            }
            let left_out = upsert_folders(&tx, account_id, pending, &roles_by_id)?;
            // A folder that could not be placed is listed again only by a
            // full sync, so the state is kept back until every folder is in.
            if left_out == 0
                && let Some(state) = state
            {
                repo::ews::set_hierarchy_state(&tx, account_id, &state)?;
            }
            tx.commit()?;
            Ok(threads)
        })
        .await?;
    if !threads.is_empty() {
        ctx.bus.emit(CoreEvent::MailUpdated {
            thread_ids: threads,
        });
    }
    Ok(())
}

/// The EWS id of the mailbox root, the parent of the top-level folders.
async fn mailbox_root_id(client: &EwsClient) -> Result<Option<String>> {
    let message = client
        .call(GetFolder {
            folder_shape: FolderShape {
                base_shape: BaseShape::IdOnly,
                additional_properties: None,
            },
            folder_ids: vec![BaseFolderId::DistinguishedFolderId {
                id: "msgfolderroot".to_string(),
                change_key: None,
                mailbox: None,
            }],
        })
        .await?;
    for folder in message.folders.inner {
        if let Folder::Folder {
            folder_id: Some(id),
            ..
        } = folder
        {
            return Ok(Some(id.id));
        }
    }
    Ok(None)
}

/// The roles of Exchange's well-known folders by EWS id. Display names are
/// localized ("Входящие"), so the roles cannot come from them alone.
async fn well_known_roles(client: &EwsClient) -> Result<std::collections::HashMap<String, String>> {
    const WELL_KNOWN: &[(&str, &str)] = &[
        ("inbox", roles::INBOX),
        ("sentitems", roles::SENT),
        ("drafts", roles::DRAFTS),
        ("deleteditems", roles::TRASH),
        ("junkemail", roles::SPAM),
        ("archive", roles::ARCHIVE),
    ];
    let response = client
        .call_raw(GetFolder {
            folder_shape: FolderShape {
                base_shape: BaseShape::IdOnly,
                additional_properties: None,
            },
            folder_ids: WELL_KNOWN
                .iter()
                .map(|(id, _)| BaseFolderId::DistinguishedFolderId {
                    id: (*id).to_string(),
                    change_key: None,
                    mailbox: None,
                })
                .collect(),
        })
        .await?;
    let mut roles_by_id = std::collections::HashMap::new();
    // One response message per requested folder, in order; a folder this
    // mailbox does not have answers with an error and is left out.
    for (message, (_, role)) in response
        .into_response_messages()
        .into_iter()
        .zip(WELL_KNOWN)
    {
        let ResponseClass::Success(message) = message else {
            continue;
        };
        for folder in message.folders.inner {
            if let Some(id) = folder_ews_id(&folder) {
                roles_by_id.insert(id.to_owned(), (*role).to_owned());
            }
        }
    }
    Ok(roles_by_id)
}

/// The EWS id of any folder kind.
fn folder_ews_id(folder: &Folder) -> Option<&str> {
    let folder_id = match folder {
        Folder::Folder { folder_id, .. }
        | Folder::CalendarFolder { folder_id, .. }
        | Folder::ContactsFolder { folder_id, .. }
        | Folder::TasksFolder { folder_id, .. }
        | Folder::SearchFolder { folder_id, .. } => folder_id,
    };
    folder_id.as_ref().map(|id| id.id.as_str())
}

/// One EWS folder to place: its EWS id, shown name and EWS parent.
struct FolderEntry {
    ews_id: String,
    name: String,
    parent: Option<String>,
}

/// The entry of a folder that holds mail. Calendar, contacts, tasks and the
/// other non-mail folders stay out.
fn folder_entry(folder: &Folder) -> Option<FolderEntry> {
    let Folder::Folder {
        folder_id,
        display_name,
        parent_folder_id,
        folder_class,
        ..
    } = folder
    else {
        return None;
    };
    let name = display_name.as_deref()?.trim();
    if name.is_empty() {
        return None;
    }
    if folder_class.as_deref().is_some_and(holds_no_mail) {
        return None;
    }
    Some(FolderEntry {
        ews_id: folder_id.as_ref()?.id.clone(),
        name: name.to_owned(),
        parent: parent_folder_id.as_ref().map(|parent| parent.id.clone()),
    })
}

/// Places `entry` at the top of the mailbox when its parent is the mailbox
/// root, which is not a folder of its own here.
fn top_level_parent(mut entry: FolderEntry, root_id: Option<&str>) -> FolderEntry {
    if root_id.is_some() && entry.parent.as_deref() == root_id {
        entry.parent = None;
    }
    entry
}

/// Whether a folder class says the folder holds something other than mail.
/// Exchange keeps its mail in `IPF.Note` folders, and everything else beside
/// them: `IPF` alone is the Yammer container, `IPF.StickyNote` the notes,
/// `IPF.Journal`, `IPF.Configuration`, `IPF.Files` and so on. The conversation
/// containers carry an `IPF.Note` subclass but hold no mail either.
fn holds_no_mail(class: &str) -> bool {
    !class.starts_with("IPF.Note") || class.starts_with("IPF.Note.Microsoft.Conversation")
}

/// Adds or updates the local folders, parents before their children, so each
/// path follows the Exchange tree. Returns how many folders were left out
/// because their parent is unknown.
fn upsert_folders(
    conn: &rusqlite::Connection,
    account_id: i64,
    mut pending: Vec<FolderEntry>,
    roles_by_id: &std::collections::HashMap<String, String>,
) -> Result<usize> {
    // A folder whose parent is neither here nor placed yet waits a round;
    // a cycle in the server's tree would otherwise loop forever.
    while !pending.is_empty() {
        let mut next = Vec::new();
        let mut placed = Vec::new();
        for entry in pending {
            let parent = match &entry.parent {
                None => Some(None),
                Some(parent) => {
                    if let Some(parent) = placed
                        .iter()
                        .find(|(ews_id, _)| ews_id == parent)
                        .map(|(_, folder)| *folder)
                    {
                        Some(Some(parent))
                    } else {
                        repo::ews::folder_local_id(conn, account_id, parent)?.map(Some)
                    }
                }
            };
            // A parent we don't keep (a calendar or another non-mail
            // container) would leave a known folder unplaced forever: it
            // keeps where it already is instead.
            let parent = match parent {
                Some(parent) => Some(parent),
                None => match repo::ews::folder_local_id(conn, account_id, &entry.ews_id)? {
                    Some(folder) => {
                        repo::folders::get(conn, folder)?.map(|folder| folder.parent_id)
                    }
                    None => None,
                },
            };
            let Some(parent) = parent else {
                next.push(entry);
                continue;
            };
            let path = match parent {
                Some(parent_id) => {
                    let parent = repo::folders::get(conn, parent_id)?
                        .ok_or_else(|| CoreError::NotFound(format!("folder {parent_id}")))?;
                    format!("{}/{name}", parent.path, name = entry.name)
                }
                None => entry.name.clone(),
            };
            // A folder that keeps its old path keeps its old parent too.
            let mut keeps_parent = false;
            let folder = match repo::ews::folder_local_id(conn, account_id, &entry.ews_id)? {
                // The folder is known: follow the server's tree by renaming it
                // where it stands, so its messages and settings come along.
                Some(folder) => {
                    let current = repo::folders::get(conn, folder)?
                        .ok_or_else(|| CoreError::NotFound(format!("folder {folder}")))?;
                    // A folder stored before its role was known gets it now.
                    if current.role.is_none()
                        && let Some(role) = roles_by_id.get(&entry.ews_id)
                    {
                        repo::folders::set_role(conn, folder, role)?;
                    }
                    if current.path != path {
                        if repo::folders::path_exists(conn, account_id, &path)? {
                            tracing::warn!(
                                account_id,
                                ews_id = %entry.ews_id,
                                path,
                                "an Exchange folder's new path is taken; keeping its old one"
                            );
                            keeps_parent = true;
                        } else {
                            repo::folders::rename_tree(
                                conn,
                                account_id,
                                &current.path,
                                &path,
                                "/",
                            )?;
                        }
                    }
                    folder
                }
                None => {
                    // Roles belong to the top-level folders only, and the
                    // server's own ids name the well-known ones whatever
                    // language their display names are in.
                    let role = match parent {
                        None => roles_by_id
                            .get(&entry.ews_id)
                            .map(String::as_str)
                            .or_else(|| role_for_name(&entry.name)),
                        Some(_) => None,
                    };
                    // Exchange lets two folders share a name; the local tree
                    // is keyed by path, so the second one gets a number
                    // instead of taking over the first one's row.
                    let mut free = path.clone();
                    let mut number = 2;
                    while repo::folders::path_exists(conn, account_id, &free)? {
                        free = format!("{path} ({number})");
                        number += 1;
                    }
                    repo::folders::upsert_discovered(
                        conn,
                        account_id,
                        &free,
                        Some("/"),
                        role,
                        true,
                        repo::folders::FolderPermissions::FULL,
                    )?
                }
            };
            if !keeps_parent {
                repo::folders::set_parent(conn, folder, parent)?;
            }
            repo::ews::set_folder(conn, account_id, &entry.ews_id, folder)?;
            placed.push((entry.ews_id, folder));
        }
        if placed.is_empty() {
            tracing::warn!(
                account_id,
                folders = next.len(),
                "Exchange folders whose parents are unknown were left out"
            );
            return Ok(next.len());
        }
        pending = next;
    }
    Ok(0)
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
            let folder_id = folder.id;
            move |conn| repo::ews::folder_state(conn, account_id, folder_id)
        })
        .await?;
    let mut handled = 0;
    let mut stored = 0;
    let mut restarted = false;
    loop {
        let message = match client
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
            .await
        {
            Ok(message) => message,
            // The state may have expired on the server: list the folder from
            // the start once. Already stored mail is matched by its
            // Message-ID, so nothing is duplicated.
            Err(CoreError::Ews(error))
                if state.is_some() && !restarted && error.is_invalid_sync_state() =>
            {
                let folder_id = folder.id;
                ctx.db
                    .write(move |conn| repo::ews::clear_folder_state(conn, account_id, folder_id))
                    .await?;
                state = None;
                restarted = true;
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut pending: Vec<RealItem> = Vec::new();
        for change in message.changes.inner {
            handled += 1;
            match change {
                ItemChange::Create { item } => pending.push(item),
                ItemChange::Update { item } => pending.push(item),
                ItemChange::ReadFlagChange { item_id, is_read } => {
                    let item_id = item_id.id;
                    let thread = ctx
                        .db
                        .write({
                            let folder_id = folder.id;
                            move |conn| {
                                repo::ews::set_item_read(
                                    conn, account_id, folder_id, &item_id, is_read,
                                )
                            }
                        })
                        .await?;
                    if let Some(thread) = thread {
                        ctx.bus.emit(CoreEvent::MailUpdated {
                            thread_ids: vec![thread],
                        });
                    }
                }
                ItemChange::Delete { item_id } => {
                    let item_id = item_id.id;
                    let gone = ctx
                        .db
                        .write({
                            let folder_id = folder.id;
                            move |conn| {
                                repo::ews::delete_item(conn, account_id, folder_id, &item_id)
                            }
                        })
                        .await?;
                    if let Some(gone) = gone {
                        if let Some(raw_path) = gone.raw_path {
                            let _ = tokio::fs::remove_file(raw_path).await;
                        }
                        if let Some(thread) = gone.thread_id {
                            ctx.bus.emit(CoreEvent::MailUpdated {
                                thread_ids: vec![thread],
                            });
                        }
                    }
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
            // Mail is a Message, but invitations come as MeetingRequest and
            // the other meeting kinds. Calendar items, contacts, tasks and
            // posts are not mail and stay out.
            let is_mail = matches!(
                &item,
                RealItem::Item(_)
                    | RealItem::Message(_)
                    | RealItem::MeetingMessage(_)
                    | RealItem::MeetingRequest(_)
                    | RealItem::MeetingResponse(_)
                    | RealItem::MeetingCancellation(_)
            );
            if !is_mail {
                continue;
            }
            let Some(message) = item.inner_message() else {
                continue;
            };
            let Some(item_id) = message.item_id.as_ref() else {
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
                // The id-only shape carries the MIME content but none of the
                // item's own fields, and every message would come in unread
                // without them.
                additional_properties: Some(vec![
                    PathToElement::FieldURI {
                        field_URI: "message:IsRead".to_string(),
                    },
                    PathToElement::FieldURI {
                        // IsDraft belongs to the item, not the message.
                        field_URI: "item:IsDraft".to_string(),
                    },
                    PathToElement::FieldURI {
                        field_URI: "item:DateTimeReceived".to_string(),
                    },
                    PathToElement::FieldURI {
                        field_URI: "item:HasAttachments".to_string(),
                    },
                    PathToElement::FieldURI {
                        field_URI: "item:Size".to_string(),
                    },
                ]),
            },
            item_ids: vec![BaseItemId::ItemId {
                id: item_id.to_owned(),
                change_key: None,
            }],
        })
        .await?;
    let mut messages = response.into_response_messages();
    let message = match messages.pop() {
        Some(ResponseClass::Success(message)) => message,
        Some(ResponseClass::Error(error)) => {
            // An item Exchange will never hand over must not hold the whole
            // folder back; a transient refusal must, or the state would pass
            // it and the mail would never be fetched again.
            let permanent = matches!(
                error.response_code,
                ews::ResponseCode::ErrorItemNotFound
                    | ews::ResponseCode::ErrorMimeContentConversionFailed
            );
            tracing::warn!(
                account_id = config.id,
                item_id,
                code = ?error.response_code,
                text = %error.message_text,
                permanent,
                "Exchange could not give one item"
            );
            if permanent {
                return Ok(false);
            }
            return Err(CoreError::Ews(EwsError {
                operation: "GetItem",
                code: Some(error.response_code),
                http_status: None,
                message: format!("{item_id}: {}", error.message_text),
            }));
        }
        Some(ResponseClass::Warning(_)) | None => return Ok(false),
    };
    for item in message.items.inner {
        // Meeting requests and the other message kinds carry a message too;
        // keeping them is what lets their invitations reach the inbox.
        let Some(message) = item.into_inner_message() else {
            continue;
        };
        let Some(mime) = message.mime_content else {
            tracing::warn!(
                account_id = config.id,
                item_id,
                "Exchange sent an item without its MIME content"
            );
            continue;
        };
        // The content may be wrapped, so spaces and line breaks are dropped
        // before decoding, as the MIME reader does. One item that cannot be
        // read must not hold the folder back forever.
        let Some(raw) = crate::mime::decode_base64_transfer(mime.content.as_bytes()) else {
            tracing::warn!(
                account_id = config.id,
                item_id,
                "Exchange sent MIME content that is not base64"
            );
            continue;
        };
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
            // A replayed item (a restart, or a message without a Message-ID)
            // must not be imported twice.
            if let Some(existing) =
                repo::ews::message_for_item(tx, account_id, folder_id, &item_id)?
            {
                repo::ews::record_item(
                    tx,
                    account_id,
                    folder_id,
                    &item_id,
                    change_key.as_deref(),
                    Some(existing),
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
    use crate::db::testutil;

    #[test]
    fn well_known_folder_names_have_roles() {
        assert_eq!(role_for_name("Inbox"), Some(roles::INBOX));
        assert_eq!(role_for_name("Sent Items"), Some(roles::SENT));
        assert_eq!(role_for_name("Deleted Items"), Some(roles::TRASH));
        assert_eq!(role_for_name("Junk Email"), Some(roles::SPAM));
        assert_eq!(role_for_name("AI"), None);
    }

    fn ews_folder(name: &str, class: Option<&str>) -> Folder {
        Folder::Folder {
            folder_id: Some(ews::FolderId {
                id: "id".into(),
                change_key: None,
            }),
            parent_folder_id: None,
            folder_class: class.map(str::to_owned),
            display_name: Some(name.into()),
            total_count: None,
            child_folder_count: None,
            extended_property: None,
            unread_count: None,
            distinguished_folder_id: None,
        }
    }

    #[test]
    fn only_mail_folders_become_entries() {
        assert!(folder_entry(&ews_folder("Inbox", Some("IPF.Note"))).is_some());
        assert!(folder_entry(&ews_folder("Journal", Some("IPF.Journal"))).is_none());
        assert!(folder_entry(&ews_folder("Yammer Root", Some("IPF"))).is_none());
        assert!(
            folder_entry(&ews_folder(
                "Conversation History",
                Some("IPF.Note.Microsoft.Conversation")
            ))
            .is_none()
        );
        // A server that leaves the class out keeps its folder.
        assert!(folder_entry(&ews_folder("Mystery", None)).is_some());
    }

    fn entry(ews_id: &str, name: &str, parent: Option<&str>) -> FolderEntry {
        FolderEntry {
            ews_id: ews_id.to_owned(),
            name: name.to_owned(),
            parent: parent.map(str::to_owned),
        }
    }

    #[test]
    fn a_folder_that_gains_a_parent_keeps_its_row() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        // The first sync stored the folder flat, before parents were read.
        let flat = repo::folders::upsert_discovered(
            &conn,
            1,
            "2026",
            Some("/"),
            None,
            true,
            repo::folders::FolderPermissions::FULL,
        )
        .unwrap();
        repo::ews::set_folder(&conn, 1, "A1", flat).unwrap();

        upsert_folders(
            &conn,
            1,
            vec![
                entry("A2", "Archive", None),
                entry("A1", "2026", Some("A2")),
            ],
            &Default::default(),
        )
        .unwrap();

        let archive = repo::folders::list(&conn, Some(1))
            .unwrap()
            .into_iter()
            .find(|folder| folder.path == "Archive")
            .unwrap();
        let moved = repo::folders::get(&conn, flat).unwrap().unwrap();
        assert_eq!(moved.path, "Archive/2026");
        assert_eq!(moved.parent_id, Some(archive.id));
        assert_eq!(
            repo::ews::folder_local_id(&conn, 1, "A1").unwrap(),
            Some(flat)
        );
        assert!(!repo::folders::path_exists(&conn, 1, "2026").unwrap());
    }

    #[test]
    fn a_folder_whose_parent_is_unknown_is_left_out() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let left_out = upsert_folders(
            &conn,
            1,
            vec![entry("B1", "Orphan", Some("gone"))],
            &Default::default(),
        )
        .unwrap();
        assert_eq!(left_out, 1);
        assert!(
            !repo::folders::list(&conn, Some(1))
                .unwrap()
                .iter()
                .any(|folder| folder.path == "Orphan")
        );
    }

    #[test]
    fn two_server_folders_with_one_name_get_two_local_folders() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        upsert_folders(
            &conn,
            1,
            vec![entry("A1", "Projects", None), entry("A2", "Projects", None)],
            &Default::default(),
        )
        .unwrap();
        let first = repo::ews::folder_local_id(&conn, 1, "A1")
            .unwrap()
            .expect("the first folder");
        let second = repo::ews::folder_local_id(&conn, 1, "A2")
            .unwrap()
            .expect("the second folder");
        assert_ne!(first, second, "each EWS folder keeps its own row");
        let paths: Vec<String> = repo::folders::list(&conn, Some(1))
            .unwrap()
            .into_iter()
            .map(|folder| folder.path)
            .collect();
        assert!(paths.contains(&"Projects".to_string()), "{paths:?}");
        assert!(paths.contains(&"Projects (2)".to_string()), "{paths:?}");
    }

    #[test]
    fn placing_the_same_folders_twice_changes_nothing() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        for _ in 0..2 {
            upsert_folders(
                &conn,
                1,
                vec![entry("A1", "Projects", None)],
                &Default::default(),
            )
            .unwrap();
        }
        let projects: Vec<_> = repo::folders::list(&conn, Some(1))
            .unwrap()
            .into_iter()
            .filter(|folder| folder.path == "Projects")
            .collect();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            repo::ews::folder_local_id(&conn, 1, "A1").unwrap(),
            Some(projects[0].id)
        );
    }

    #[test]
    fn a_taken_new_path_keeps_the_old_one_and_its_parent() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        upsert_folders(
            &conn,
            1,
            vec![
                entry("A0", "Archive", None),
                entry("A1", "One", Some("A0")),
                entry("A2", "Two", None),
            ],
            &Default::default(),
        )
        .unwrap();
        let two = repo::folders::list(&conn, Some(1))
            .unwrap()
            .into_iter()
            .find(|folder| folder.path == "Two")
            .unwrap();
        assert_eq!(two.parent_id, None);

        // The server now says A2 lives under Archive as "One", but that path
        // belongs to A1: A2 keeps its path and, with it, its parent.
        upsert_folders(
            &conn,
            1,
            vec![entry("A2", "One", Some("A0"))],
            &Default::default(),
        )
        .unwrap();
        let two = repo::folders::get(&conn, two.id).unwrap().unwrap();
        assert_eq!(two.path, "Two");
        assert_eq!(
            two.parent_id, None,
            "a folder that keeps its path keeps its parent"
        );
    }

    #[test]
    fn well_known_folders_get_their_role_by_ews_id() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let roles = std::collections::HashMap::from([("A1".to_string(), roles::INBOX.to_string())]);
        upsert_folders(&conn, 1, vec![entry("A1", "Входящие", None)], &roles).unwrap();
        let folder = repo::folders::list(&conn, Some(1))
            .unwrap()
            .into_iter()
            .find(|folder| folder.path == "Входящие")
            .unwrap();
        assert_eq!(folder.role.as_deref(), Some(roles::INBOX));
    }

    #[test]
    fn a_known_folder_gains_its_role_later() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        upsert_folders(
            &conn,
            1,
            vec![entry("A1", "Inbox", None)],
            &Default::default(),
        )
        .unwrap();
        let roles = std::collections::HashMap::from([("A1".to_string(), roles::INBOX.to_string())]);
        upsert_folders(&conn, 1, vec![entry("A1", "Inbox", None)], &roles).unwrap();
        let folder = repo::folders::list(&conn, Some(1))
            .unwrap()
            .into_iter()
            .find(|folder| folder.path == "Inbox")
            .unwrap();
        assert_eq!(folder.role.as_deref(), Some(roles::INBOX));
    }

    #[test]
    fn the_mailbox_root_is_not_a_parent() {
        // Top-level folders name the mailbox root as their parent.
        let root = top_level_parent(entry("A1", "Inbox", Some("ROOT")), Some("ROOT"));
        assert_eq!(root.parent, None);
        // A parent that is a real folder stays.
        let child = top_level_parent(entry("A2", "2026", Some("A1")), Some("ROOT"));
        assert_eq!(child.parent.as_deref(), Some("A1"));
        // Without the root's id nothing is assumed.
        let unknown = top_level_parent(entry("A3", "Inbox", Some("ROOT")), None);
        assert_eq!(unknown.parent.as_deref(), Some("ROOT"));
    }
}
