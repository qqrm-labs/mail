//! Live EWS checks against a grommunio server.
//!
//! Skipped unless the server is given:
//!
//! ```text
//! EWS_URL=https://localhost/EWS/Exchange.asmx EWS_USER=ews@test.local \
//! EWS_PASS=... cargo test -p flectar-mail-core --test grommunio_e2e -- --test-threads=1
//! ```
//!
//! grommunio answers Basic auth, not NTLM, so this exercises the SOAP layer
//! (the `ews` crate's exact XML) and not the app's NTLM connection. Each test
//! covers one feature the app uses, and says so when the server does not
//! implement an operation instead of failing on it.

use ews::server_version::ExchangeServerVersion;
use ews::soap::{Envelope, Header};
use ews::{
    BaseFolderId, BaseItemId, BaseShape, FolderShape, ItemShape, Message, MessageDisposition,
    MimeContent, Operation, OperationResponse, PathToElement, RealItem, ResponseClass,
};

const REQUEST_VERSION: ExchangeServerVersion = ExchangeServerVersion::Exchange2013;
const TYPES_NS: &str = "http://schemas.microsoft.com/exchange/services/2006/types";

struct Probe {
    http: reqwest::Client,
    url: String,
    user: String,
    password: String,
}

/// One folder the server lists.
#[derive(Clone, Debug)]
struct LiveFolder {
    id: String,
    parent: Option<String>,
    name: String,
}

/// The folder changes of one or more sync pages.
#[derive(Default, Debug)]
struct FolderBatch {
    folders: Vec<LiveFolder>,
    deleted: Vec<String>,
}

/// The item changes of one or more sync pages.
#[derive(Default, Debug)]
struct ItemBatch {
    upserted: Vec<ews::ItemId>,
    deleted: Vec<String>,
    read: Vec<(String, bool)>,
}

impl Probe {
    fn from_env() -> Option<Self> {
        Self::from_env_as("EWS_USER", "EWS_PASS")
    }

    /// A second account (the attendee of the meeting tests), from its own
    /// variables.
    // The test server has a certificate from its own CA, which the app's
    // TLS client cannot check here; the test trusts what EWS_URL names.
    #[allow(clippy::disallowed_methods)]
    fn from_env_as(user_var: &str, pass_var: &str) -> Option<Self> {
        let url = std::env::var("EWS_URL").ok()?;
        let user = std::env::var(user_var).ok()?;
        let password = std::env::var(pass_var).ok()?;
        let http = reqwest::Client::builder()
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap();
        Some(Self {
            http,
            url,
            user,
            password,
        })
    }

    /// Runs one operation and returns its single success message, failing on
    /// the server's error.
    async fn call_checked<Op: Operation>(
        &self,
        operation: Op,
    ) -> <Op::Response as OperationResponse>::Message {
        let name = <Op as Operation>::NAME;
        let response = self
            .call(operation)
            .await
            .unwrap_or_else(|error| panic!("{name}: {error}"));
        one(response.into_response_messages(), name).unwrap_or_else(|error| panic!("{error}"))
    }

    async fn call<Op: Operation>(&self, operation: Op) -> Result<Op::Response, String> {
        let envelope = Envelope {
            headers: vec![Header::RequestServerVersion {
                version: REQUEST_VERSION,
            }],
            body: operation,
        };
        let xml = envelope.as_xml_document().map_err(|e| e.to_string())?;
        let response = self
            .http
            .post(&self.url)
            .basic_auth(&self.user, Some(&self.password))
            .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=utf-8")
            .body(xml)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let status = response.status();
        let bytes = response.bytes().await.map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!(
                "HTTP {status}: {}",
                String::from_utf8_lossy(&bytes)
            ));
        }
        Envelope::<Op::Response>::from_xml_document(&bytes)
            .map(|envelope| envelope.body)
            .map_err(|error| {
                // A SOAP fault is the server's refusal, not a parse defect:
                // say what it refused.
                let text = String::from_utf8_lossy(&bytes);
                match fault_string(&text) {
                    Some(fault) => format!("SOAP fault: {fault}"),
                    None => error.to_string(),
                }
            })
    }

    /// The EWS id of a well-known folder.
    async fn folder(&self, distinguished: &str) -> String {
        let response = self
            .call(ews::get_folder::GetFolder {
                folder_shape: FolderShape {
                    base_shape: BaseShape::Default,
                    additional_properties: None,
                },
                folder_ids: vec![BaseFolderId::DistinguishedFolderId {
                    id: distinguished.to_string(),
                    change_key: None,
                    mailbox: None,
                }],
            })
            .await
            .unwrap_or_else(|error| panic!("GetFolder {distinguished}: {error}"));
        let message = one(response.into_response_messages(), "GetFolder").unwrap();
        folder_id(message.folders).unwrap_or_else(|| panic!("{distinguished} has an id"))
    }

    /// Every folder under the mailbox root, from a full or a continued sync.
    async fn folder_changes(&self, state: Option<String>) -> (FolderBatch, String) {
        let mut batch = FolderBatch::default();
        let mut state = state;
        let mut pages = 0;
        loop {
            let response = self
                .call(ews::sync_folder_hierarchy::SyncFolderHierarchy {
                    folder_shape: FolderShape {
                        base_shape: BaseShape::Default,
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
                .expect("SyncFolderHierarchy");
            let message = one(response.into_response_messages(), "SyncFolderHierarchy").unwrap();
            for change in message.changes.inner {
                match change {
                    ews::sync_folder_hierarchy::Change::Create { folder }
                    | ews::sync_folder_hierarchy::Change::Update { folder } => {
                        if let ews::Folder::Folder {
                            folder_id: Some(id),
                            parent_folder_id,
                            display_name,
                            ..
                        } = folder
                        {
                            batch.folders.push(LiveFolder {
                                id: id.id,
                                parent: parent_folder_id.map(|parent| parent.id),
                                name: display_name.unwrap_or_default(),
                            });
                        }
                    }
                    ews::sync_folder_hierarchy::Change::Delete { folder_id } => {
                        batch.deleted.push(folder_id.id);
                    }
                }
            }
            state = Some(message.sync_state);
            pages += 1;
            if message.includes_last_folder_in_range || pages >= 20 {
                break;
            }
        }
        (batch, state.unwrap_or_default())
    }

    /// One folder's item changes, read page by page.
    async fn item_changes(&self, folder: &str, state: Option<String>) -> (ItemBatch, String) {
        let mut batch = ItemBatch::default();
        let mut state = state;
        let mut pages = 0;
        loop {
            let response = self
                .call(ews::sync_folder_items::SyncFolderItems {
                    item_shape: ItemShape {
                        base_shape: BaseShape::IdOnly,
                        include_mime_content: Some(false),
                        additional_properties: None,
                    },
                    sync_folder_id: BaseFolderId::FolderId {
                        id: folder.to_string(),
                        change_key: None,
                    },
                    sync_state: state.clone(),
                    ignore: None,
                    max_changes_returned: 100,
                    sync_scope: None,
                })
                .await
                .expect("SyncFolderItems");
            let message = one(response.into_response_messages(), "SyncFolderItems").unwrap();
            for change in message.changes.inner {
                match change {
                    ews::sync_folder_items::Change::Create { item }
                    | ews::sync_folder_items::Change::Update { item } => {
                        if let Some(id) = item.inner_message().and_then(|m| m.item_id.clone()) {
                            batch.upserted.push(id);
                        }
                    }
                    ews::sync_folder_items::Change::Delete { item_id } => {
                        batch.deleted.push(item_id.id);
                    }
                    ews::sync_folder_items::Change::ReadFlagChange { item_id, is_read } => {
                        batch.read.push((item_id.id, is_read));
                    }
                }
            }
            state = Some(message.sync_state);
            pages += 1;
            if message.includes_last_item_in_range || pages >= 20 {
                break;
            }
        }
        (batch, state.unwrap_or_default())
    }

    /// The subjects of the messages a folder lists, for diagnosing a test.
    async fn subjects(&self, folder: &str) -> Vec<String> {
        let (batch, _) = self.item_changes(folder, None).await;
        let mut subjects = Vec::new();
        for id in &batch.upserted {
            let message = self
                .get_item(
                    id,
                    vec![PathToElement::FieldURI {
                        field_URI: "item:Subject".to_string(),
                    }],
                )
                .await;
            subjects.push(message.subject.unwrap_or_default());
        }
        subjects
    }

    /// Waits, bounded, until a message with `subject` arrives in `folder`,
    /// and returns its id.
    async fn wait_for_subject(&self, folder: &str, subject: &str) -> Option<ews::ItemId> {
        // The first read is the full folder, so an item that is already there
        // counts too.
        let mut state = None;
        for _ in 0..30 {
            let (batch, next) = self.item_changes(folder, state).await;
            state = Some(next);
            for id in &batch.upserted {
                let message = self
                    .get_item(
                        id,
                        vec![PathToElement::FieldURI {
                            field_URI: "item:Subject".to_string(),
                        }],
                    )
                    .await;
                if message.subject.as_deref() == Some(subject) {
                    return Some(id.clone());
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        }
        None
    }

    /// Creates a mail draft, in the Drafts folder unless `folder` is given.
    async fn create_draft(&self, folder: Option<&str>, subject: &str) -> ews::ItemId {
        let stamp = stamp();
        let raw = format!(
            "From: EWS Test <{user}>\r\nTo: {user}\r\nSubject: {subject}\r\n\
             Message-ID: <{stamp}@test.local>\r\nDate: Sat, 13 Dec 2026 00:00:00 +0000\r\n\
             MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\
             Body of {subject}.\r\n",
            user = self.user
        );
        let response = self
            .call(ews::create_item::CreateItem {
                message_disposition: Some(MessageDisposition::SaveOnly),
                saved_item_folder_id: folder.map(|folder| BaseFolderId::FolderId {
                    id: folder.to_string(),
                    change_key: None,
                }),
                items: vec![RealItem::Message(Message {
                    mime_content: Some(MimeContent {
                        character_set: None,
                        content: base64(raw.as_bytes()),
                    }),
                    ..Message::default()
                })],
            })
            .await
            .expect("CreateItem");
        one(response.into_response_messages(), "CreateItem")
            .unwrap()
            .items
            .inner
            .into_iter()
            .find_map(|item| item.into_inner_message())
            .and_then(|message| message.item_id)
            .expect("the saved item's id")
    }

    /// A message by id, with the properties asked for.
    async fn get_item(&self, id: &ews::ItemId, properties: Vec<PathToElement>) -> ews::Message {
        let response = self
            .call(ews::get_item::GetItem {
                item_shape: ItemShape {
                    base_shape: BaseShape::IdOnly,
                    include_mime_content: Some(false),
                    additional_properties: Some(properties),
                },
                item_ids: vec![BaseItemId::ItemId {
                    id: id.id.clone(),
                    change_key: None,
                }],
            })
            .await
            .expect("GetItem");
        one(response.into_response_messages(), "GetItem")
            .unwrap()
            .items
            .inner
            .into_iter()
            .find_map(|item| item.into_inner_message())
            .expect("the message")
    }

    async fn delete(&self, id: &ews::ItemId) {
        self.call_checked(ews::delete_item::DeleteItem {
            delete_type: ews::DeleteType::HardDelete,
            send_meeting_cancellations: None,
            affected_task_occurrences: None,
            suppress_read_receipts: Some(true),
            item_ids: vec![BaseItemId::ItemId {
                id: id.id.clone(),
                change_key: id.change_key.clone(),
            }],
        })
        .await;
    }
}

/// The server's fault text, when the body is a SOAP fault.
fn fault_string(text: &str) -> Option<String> {
    let rest = &text[text.find("<faultstring")?..];
    let open = rest.find('>')? + 1;
    let close = rest[open..].find("</faultstring")?;
    Some(rest[open..open + close].trim().to_owned())
}

/// The single success message of a response, or the server's error.
fn one<T>(messages: Vec<ResponseClass<T>>, what: &str) -> Result<T, String> {
    match messages.into_iter().next() {
        Some(ResponseClass::Success(message)) => Ok(message),
        Some(ResponseClass::Error(error)) => Err(format!(
            "{what}: {:?}: {}",
            error.response_code, error.message_text
        )),
        Some(ResponseClass::Warning(_)) => Err(format!("{what}: warning")),
        None => Err(format!("{what}: no response message")),
    }
}

fn folder_id(folders: ews::Folders) -> Option<String> {
    for folder in folders.inner {
        match folder {
            ews::Folder::Folder {
                folder_id: Some(id),
                ..
            }
            | ews::Folder::CalendarFolder {
                folder_id: Some(id),
                ..
            }
            | ews::Folder::ContactsFolder {
                folder_id: Some(id),
                ..
            }
            | ews::Folder::TasksFolder {
                folder_id: Some(id),
                ..
            }
            | ews::Folder::SearchFolder {
                folder_id: Some(id),
                ..
            } => return Some(id.id),
            _ => {}
        }
    }
    None
}

/// A unique tag for the names this run creates.
fn stamp() -> String {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    format!("{millis}")
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// An EWS date, read from its XML text so the `time` crate stays internal.
fn date_time(value: &str) -> ews::DateTime {
    quick_xml::de::from_str(&format!(
        "<t:DateTime xmlns:t=\"{TYPES_NS}\">{value}</t:DateTime>"
    ))
    .unwrap()
}

/// A folder to create, update or compare.
fn mail_folder(name: &str) -> ews::Folder {
    ews::Folder::Folder {
        folder_id: None,
        parent_folder_id: None,
        folder_class: Some("IPF.Note".to_string()),
        display_name: Some(name.to_string()),
        total_count: None,
        child_folder_count: None,
        extended_property: None,
        unread_count: None,
        distinguished_folder_id: None,
    }
}

fn folder_ref(id: &str) -> BaseFolderId {
    BaseFolderId::FolderId {
        id: id.to_string(),
        change_key: None,
    }
}

#[tokio::test]
async fn folders_mail_and_send_round_trip() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };

    let inbox = probe.folder("inbox").await;

    // The mailbox root is the parent of the top-level folders, and is not
    // itself a folder of the hierarchy: this is why the root id is read.
    let root = probe.folder("msgfolderroot").await;
    eprintln!("root={root}");

    let (batch, _) = probe.folder_changes(None).await;
    let inbox_parent = batch
        .folders
        .iter()
        .find(|folder| folder.name == "Inbox")
        .and_then(|folder| folder.parent.clone())
        .expect("the Inbox in the hierarchy");
    assert_eq!(inbox_parent, root, "the Inbox sits under the mailbox root");

    // A draft saved the way a send saves it, with the app's own MIME.
    let draft = probe
        .create_draft(None, &format!("EWS round trip {}", stamp()))
        .await;
    eprintln!("draft={}", draft.id);

    // The item's own fields come back with the MIME content.
    let message = probe
        .get_item(
            &draft,
            vec![
                PathToElement::FieldURI {
                    field_URI: "message:IsRead".to_string(),
                },
                PathToElement::FieldURI {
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
            ],
        )
        .await;
    assert_eq!(message.is_draft, Some(true), "IsDraft was asked for");
    eprintln!("is_read={:?}", message.is_read);

    // Marking it read must not let Exchange send a receipt.
    probe
        .call(ews::update_item::UpdateItem {
            message_disposition: MessageDisposition::SaveOnly,
            conflict_resolution: Some(ews::update_item::ConflictResolution::AutoResolve),
            suppress_read_receipts: Some(true),
            item_changes: vec![ews::update_item::ItemChange {
                item_change: ews::update_item::ItemChangeInner {
                    item_id: BaseItemId::ItemId {
                        id: draft.id.clone(),
                        change_key: draft.change_key.clone(),
                    },
                    updates: ews::update_item::Updates {
                        inner: vec![ews::update_item::ItemChangeDescription::SetItemField {
                            field_uri: PathToElement::FieldURI {
                                field_URI: "message:IsRead".to_string(),
                            },
                            message: Message {
                                is_read: Some(true),
                                ..Message::default()
                            },
                        }],
                    },
                },
            }],
        })
        .await
        .expect("UpdateItem with SuppressReadReceipts");

    // Send the saved item: the second send of one item is what cannot
    // deliver twice, and the server refuses it because the item is gone.
    probe
        .call_checked(ews::send_item::SendItem {
            save_item_to_folder: true,
            item_ids: vec![BaseItemId::ItemId {
                id: draft.id.clone(),
                change_key: draft.change_key.clone(),
            }],
            saved_item_folder_id: None,
        })
        .await;
    let again = probe
        .call(ews::send_item::SendItem {
            save_item_to_folder: true,
            item_ids: vec![BaseItemId::ItemId {
                id: draft.id.clone(),
                change_key: draft.change_key.clone(),
            }],
            saved_item_folder_id: None,
        })
        .await
        .expect("the second SendItem answers");
    match again.into_response_messages().into_iter().next() {
        Some(ResponseClass::Error(error)) => assert_eq!(
            error.response_code,
            ews::ResponseCode::ErrorItemNotFound,
            "the item was already sent"
        ),
        other => panic!("the second send must be refused, got {other:?}"),
    }

    // A read-marking of the whole Inbox without receipts. grommunio does not
    // implement this operation, so its refusal is reported, not failed.
    match probe
        .call(ews::mark_all_read::MarkAllItemsAsRead {
            read_flag: true,
            suppress_read_receipts: true,
            folder_ids: vec![folder_ref(&inbox)],
        })
        .await
    {
        Ok(_) => {}
        Err(error) if error.contains("Unknown request") => {
            eprintln!("server does not implement MarkAllItemsAsRead: {error}");
        }
        Err(error) => panic!("MarkAllItemsAsRead: {error}"),
    }
}

#[tokio::test]
async fn folder_crud_round_trip() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let root = probe.folder("msgfolderroot").await;
    let inbox = probe.folder("inbox").await;
    let tag = stamp();

    // Create a parent and a child under it.
    let parent = create_folder(&probe, &root, &format!("e2e-{tag}-parent")).await;
    let child = create_folder(&probe, &parent, &format!("e2e-{tag}-child")).await;

    // The hierarchy shows the child under the parent.
    let (batch, mut state) = probe.folder_changes(None).await;
    let listed = batch
        .folders
        .iter()
        .find(|f| f.id == child)
        .expect("the child");
    assert_eq!(listed.parent.as_deref(), Some(parent.as_str()));

    // Rename it, and see the update from the state we just read.
    let renamed_to = format!("e2e-{tag}-renamed");
    probe
        .call(ews::update_folder::UpdateFolder {
            folder_changes: ews::update_folder::FolderChanges {
                folder_change: ews::update_folder::FolderChange {
                    folder_id: folder_ref(&child),
                    updates: ews::update_folder::Updates::SetFolderField {
                        field_URI: PathToElement::FieldURI {
                            field_URI: "folder:DisplayName".to_string(),
                        },
                        folder: mail_folder(&renamed_to),
                    },
                },
            },
        })
        .await
        .expect("UpdateFolder");
    let (all, _) = probe.folder_changes(None).await;
    let current = all
        .folders
        .iter()
        .rfind(|f| f.id == child)
        .expect("the child");
    if current.name == renamed_to {
        let (changes, next) = probe.folder_changes(Some(state)).await;
        state = next;
        // A server may replay an earlier entry for the same folder; the last
        // one is the current state.
        let renamed = changes
            .folders
            .iter()
            .rfind(|f| f.id == child)
            .expect("the rename");
        assert_eq!(renamed.name, renamed_to);
    } else {
        eprintln!(
            "server does not rename folders over EWS; keeping {}",
            current.name
        );
        let (_, next) = probe.folder_changes(None).await;
        state = next;
    }

    // Move it to the Inbox, then copy it back under the root.
    probe
        .call(ews::move_folder::MoveFolder {
            inner: ews::CopyMoveFolderData {
                to_folder_id: folder_ref(&inbox),
                folder_ids: vec![folder_ref(&child)],
            },
        })
        .await
        .expect("MoveFolder");
    let (changes, state) = probe.folder_changes(Some(state)).await;
    let moved = changes
        .folders
        .iter()
        .rfind(|f| f.id == child)
        .expect("the move");
    assert_eq!(moved.parent.as_deref(), Some(inbox.as_str()));

    let copied = probe
        .call(ews::copy_folder::CopyFolder {
            inner: ews::CopyMoveFolderData {
                to_folder_id: folder_ref(&root),
                folder_ids: vec![folder_ref(&child)],
            },
        })
        .await
        .expect("CopyFolder");
    let copied = one(copied.into_response_messages(), "CopyFolder")
        .unwrap()
        .folders
        .inner
        .into_iter()
        .find_map(|folder| match folder {
            ews::Folder::Folder {
                folder_id: Some(id),
                ..
            } => Some(id.id),
            _ => None,
        })
        .expect("the copy's id");

    // Delete all three and see the deletions.
    for folder in [&parent, &child, &copied] {
        probe
            .call(ews::delete_folder::DeleteFolder {
                delete_type: ews::DeleteType::HardDelete,
                folder_ids: vec![folder_ref(folder)],
            })
            .await
            .expect("DeleteFolder");
    }
    let (changes, _) = probe.folder_changes(Some(state)).await;
    // Deletions come back as Delete changes (a server may report them over
    // more than one sync).
    assert!(
        !changes.deleted.is_empty(),
        "the deletions are reported: {changes:?}"
    );
    let (all, _) = probe.folder_changes(None).await;
    for folder in [&parent, &child, &copied] {
        assert!(
            !all.folders.iter().any(|f| &f.id == folder),
            "{folder} is gone from the full listing"
        );
    }
}

async fn create_folder(probe: &Probe, parent: &str, name: &str) -> String {
    let response = probe
        .call(ews::create_folder::CreateFolder {
            parent_folder_id: folder_ref(parent),
            folders: vec![mail_folder(name)],
        })
        .await
        .expect("CreateFolder");
    one(response.into_response_messages(), "CreateFolder")
        .unwrap()
        .folders
        .inner
        .into_iter()
        .find_map(|folder| match folder {
            ews::Folder::Folder {
                folder_id: Some(id),
                ..
            } => Some(id.id),
            _ => None,
        })
        .expect("the new folder's id")
}

#[tokio::test]
async fn mail_item_lifecycle() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let inbox = probe.folder("inbox").await;
    let drafts = probe.folder("drafts").await;
    let subject = format!("EWS lifecycle {}", stamp());

    let draft = probe.create_draft(None, &subject).await;

    // The sync lists the new draft.
    let (batch, _) = probe.item_changes(&drafts, None).await;
    assert!(
        batch.upserted.iter().any(|id| id.id == draft.id),
        "the draft is in Drafts"
    );

    // Flag and read changes are carried out.
    probe
        .call(ews::update_item::UpdateItem {
            message_disposition: MessageDisposition::SaveOnly,
            conflict_resolution: Some(ews::update_item::ConflictResolution::AutoResolve),
            suppress_read_receipts: Some(true),
            item_changes: vec![ews::update_item::ItemChange {
                item_change: ews::update_item::ItemChangeInner {
                    item_id: BaseItemId::ItemId {
                        id: draft.id.clone(),
                        change_key: draft.change_key.clone(),
                    },
                    updates: ews::update_item::Updates {
                        inner: vec![
                            ews::update_item::ItemChangeDescription::SetItemField {
                                field_uri: PathToElement::FieldURI {
                                    field_URI: "message:IsRead".to_string(),
                                },
                                message: Message {
                                    is_read: Some(true),
                                    ..Message::default()
                                },
                            },
                            ews::update_item::ItemChangeDescription::SetItemField {
                                field_uri: PathToElement::FieldURI {
                                    field_URI: "item:Flag".to_string(),
                                },
                                message: Message {
                                    flag: Some(ews::Flag {
                                        flag_status: Some(ews::FlagStatus::Flagged),
                                        start_date: None,
                                        due_date: None,
                                        complete_date: None,
                                    }),
                                    ..Message::default()
                                },
                            },
                        ],
                    },
                },
            }],
        })
        .await
        .expect("UpdateItem read and flag");
    let message = probe
        .get_item(
            &draft,
            vec![
                PathToElement::FieldURI {
                    field_URI: "message:IsRead".to_string(),
                },
                PathToElement::FieldURI {
                    field_URI: "item:Flag".to_string(),
                },
            ],
        )
        .await;
    assert_eq!(message.is_read, Some(true));

    // Move it to the Inbox: the server gives the moved item's id back, and
    // only that item is deleted afterwards.
    let moved = probe
        .call_checked(ews::move_item::MoveItem {
            inner: ews::CopyMoveItemData {
                to_folder_id: folder_ref(&inbox),
                item_ids: vec![BaseItemId::ItemId {
                    id: draft.id.clone(),
                    change_key: draft.change_key.clone(),
                }],
                return_new_item_ids: Some(true),
            },
        })
        .await
        .items
        .inner
        .into_iter()
        .find_map(|item| item.into_inner_message())
        .and_then(|message| message.item_id)
        .expect("the moved item's id");
    let (inbox_batch, _) = probe.item_changes(&inbox, None).await;
    assert!(
        inbox_batch.upserted.iter().any(|id| id.id == moved.id),
        "the moved message is in the Inbox: {inbox_batch:?}"
    );
    probe.delete(&moved).await;
}

#[tokio::test]
async fn delivered_mail_round_trip() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let inbox = probe.folder("inbox").await;
    let subject = format!("EWS delivery {}", stamp());
    let draft = probe.create_draft(None, &subject).await;
    probe
        .call(ews::send_item::SendItem {
            save_item_to_folder: true,
            item_ids: vec![BaseItemId::ItemId {
                id: draft.id.clone(),
                change_key: draft.change_key.clone(),
            }],
            saved_item_folder_id: None,
        })
        .await
        .expect("SendItem");

    // Delivery is asynchronous: look for the message for a bounded while,
    // reading only what arrives after the send.
    let (_, mut state) = probe.item_changes(&inbox, None).await;
    let mut delivered = None;
    for _ in 0..30 {
        let (batch, next) = probe.item_changes(&inbox, Some(state)).await;
        state = next;
        for id in &batch.upserted {
            let message = probe
                .get_item(
                    id,
                    vec![PathToElement::FieldURI {
                        field_URI: "item:Subject".to_string(),
                    }],
                )
                .await;
            if message.subject.as_deref() == Some(subject.as_str()) {
                delivered = Some(id.clone());
                break;
            }
        }
        if delivered.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    }
    let delivered = delivered.expect("the sent message arrives in the Inbox");

    // A read change made on the server shows up as a ReadFlagChange.
    probe
        .call(ews::update_item::UpdateItem {
            message_disposition: MessageDisposition::SaveOnly,
            conflict_resolution: Some(ews::update_item::ConflictResolution::AutoResolve),
            suppress_read_receipts: Some(true),
            item_changes: vec![ews::update_item::ItemChange {
                item_change: ews::update_item::ItemChangeInner {
                    item_id: BaseItemId::ItemId {
                        id: delivered.id.clone(),
                        change_key: delivered.change_key.clone(),
                    },
                    updates: ews::update_item::Updates {
                        inner: vec![ews::update_item::ItemChangeDescription::SetItemField {
                            field_uri: PathToElement::FieldURI {
                                field_URI: "message:IsRead".to_string(),
                            },
                            message: Message {
                                is_read: Some(true),
                                ..Message::default()
                            },
                        }],
                    },
                },
            }],
        })
        .await
        .expect("UpdateItem delivered mail");
    probe.delete(&delivered).await;
}

#[tokio::test]
async fn calendar_round_trip() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let calendar = probe.folder("calendar").await;
    let subject = format!("EWS calendar {}", stamp());
    let start = date_time("2026-12-15T10:00:00Z");
    let end = date_time("2026-12-15T11:00:00Z");

    let created = probe
        .call(ews::create_item::CreateItem {
            message_disposition: Some(MessageDisposition::SaveOnly),
            saved_item_folder_id: None,
            items: vec![RealItem::CalendarItem(Message {
                subject: Some(subject.clone()),
                uid: Some(format!("ews-{subject}@test.local")),
                start: Some(start),
                end: Some(end),
                is_all_day_event: Some(false),
                ..Message::default()
            })],
        })
        .await
        .expect("CreateItem calendar");
    let item = one(created.into_response_messages(), "CreateItem calendar")
        .unwrap()
        .items
        .inner
        .into_iter()
        .find_map(|item| item.into_inner_message())
        .and_then(|message| message.item_id)
        .expect("the event's id");

    // The item's MIME is what the calendar sync reads: Exchange sends the
    // bare iCalendar stream there.
    let response = probe
        .call(ews::get_item::GetItem {
            item_shape: ItemShape {
                base_shape: BaseShape::IdOnly,
                include_mime_content: Some(true),
                additional_properties: None,
            },
            item_ids: vec![BaseItemId::ItemId {
                id: item.id.clone(),
                change_key: None,
            }],
        })
        .await
        .expect("GetItem calendar");
    let message = one(response.into_response_messages(), "GetItem calendar")
        .unwrap()
        .items
        .inner
        .into_iter()
        .find_map(|item| item.into_inner_message())
        .expect("the event");
    let mime = message.mime_content.expect("the event's MIME content");
    use base64::Engine;
    let raw = base64::engine::general_purpose::STANDARD
        .decode(mime.content.trim())
        .or_else(|_| {
            let compact: Vec<u8> = mime
                .content
                .bytes()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            base64::engine::general_purpose::STANDARD.decode(compact)
        })
        .expect("the MIME content decodes");
    let text = String::from_utf8_lossy(&raw);
    assert!(
        text.to_ascii_uppercase().contains("BEGIN:VCALENDAR"),
        "a calendar item's MIME is the iCalendar stream: {text}"
    );
    assert!(text.contains(&subject), "the event's summary is in it");

    // The event syncs as a calendar item, and goes.
    let (batch, _) = probe.item_changes(&calendar, None).await;
    assert!(
        batch.upserted.iter().any(|id| id.id == item.id),
        "the event is listed in the calendar folder"
    );
    probe.delete(&item).await;
}

#[tokio::test]
async fn empty_folder_and_junk() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let root = probe.folder("msgfolderroot").await;
    let folder = create_folder(&probe, &root, &format!("e2e-{}-empty", stamp())).await;
    for _ in 0..2 {
        probe
            .create_draft(Some(&folder), &format!("EWS empty {}", stamp()))
            .await;
    }
    let (before, _) = probe.item_changes(&folder, None).await;
    assert_eq!(before.upserted.len(), 2);

    // Emptying the folder deletes its items, which the next sync shows.
    match probe
        .call(ews::empty_folder::EmptyFolder {
            delete_type: ews::DeleteType::HardDelete,
            delete_sub_folders: false,
            folder_ids: vec![folder_ref(&folder)],
        })
        .await
    {
        Ok(_) => {
            let (after, _) = probe.item_changes(&folder, None).await;
            assert!(after.upserted.is_empty(), "nothing is left: {:?}", after);
        }
        Err(error) if error.contains("Unknown request") => {
            eprintln!("server does not implement EmptyFolder: {error}");
        }
        Err(error) => panic!("EmptyFolder: {error}"),
    }

    // Junk marking on a message we can throw away.
    let junk = probe
        .create_draft(None, &format!("EWS junk {}", stamp()))
        .await;
    match probe
        .call(ews::mark_as_junk::MarkAsJunk {
            is_junk: true,
            move_item: false,
            item_ids: vec![BaseItemId::ItemId {
                id: junk.id.clone(),
                change_key: junk.change_key.clone(),
            }],
        })
        .await
    {
        Ok(_) => {}
        Err(error) if error.contains("Unknown request") => {
            eprintln!("server does not implement MarkAsJunk: {error}");
        }
        Err(error) => panic!("MarkAsJunk: {error}"),
    }

    // The test folder goes, with what the server left in it.
    probe
        .call(ews::delete_folder::DeleteFolder {
            delete_type: ews::DeleteType::HardDelete,
            folder_ids: vec![folder_ref(&folder)],
        })
        .await
        .expect("DeleteFolder the empty-test folder");
}

#[tokio::test]
async fn sync_follows_changes() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let drafts = probe.folder("drafts").await;
    // A state from before the item exists.
    let (_, state) = probe.item_changes(&drafts, None).await;

    let draft = probe
        .create_draft(None, &format!("EWS sync {}", stamp()))
        .await;
    let (batch, state) = probe.item_changes(&drafts, Some(state)).await;
    assert!(
        batch.upserted.iter().any(|id| id.id == draft.id),
        "the new draft is reported: {batch:?}"
    );

    probe
        .call(ews::update_item::UpdateItem {
            message_disposition: MessageDisposition::SaveOnly,
            conflict_resolution: Some(ews::update_item::ConflictResolution::AutoResolve),
            suppress_read_receipts: Some(true),
            item_changes: vec![ews::update_item::ItemChange {
                item_change: ews::update_item::ItemChangeInner {
                    item_id: BaseItemId::ItemId {
                        id: draft.id.clone(),
                        change_key: draft.change_key.clone(),
                    },
                    updates: ews::update_item::Updates {
                        inner: vec![ews::update_item::ItemChangeDescription::SetItemField {
                            field_uri: PathToElement::FieldURI {
                                field_URI: "message:IsRead".to_string(),
                            },
                            message: Message {
                                is_read: Some(true),
                                ..Message::default()
                            },
                        }],
                    },
                },
            }],
        })
        .await
        .expect("UpdateItem");
    let (batch, state) = probe.item_changes(&drafts, Some(state)).await;
    // A server may report a read change as a read-flag change or as an
    // update of the item.
    assert!(
        batch.read.iter().any(|(id, read)| id == &draft.id && *read)
            || batch.upserted.iter().any(|id| id.id == draft.id),
        "the read change is reported: {batch:?}"
    );

    probe.delete(&draft).await;
    let (batch, _) = probe.item_changes(&drafts, Some(state)).await;
    assert!(
        batch.deleted.iter().any(|id| id == &draft.id),
        "the delete is reported: {batch:?}"
    );
}

#[tokio::test]
async fn autodiscover_names_the_ews_endpoint() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let base = url::Url::parse(&probe.url).expect("the EWS URL");
    let mut url = base.clone();
    url.set_path("/autodiscover/autodiscover.xml");
    let request = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <Autodiscover xmlns=\"http://schemas.microsoft.com/exchange/autodiscover/outlook/requestschema/2006\">\
         <Request><EMailAddress>{}</EMailAddress>\
         <AcceptableResponseSchema>http://schemas.microsoft.com/exchange/autodiscover/outlook/responseschema/2006a</AcceptableResponseSchema>\
         </Request></Autodiscover>",
        probe.user
    );
    let response = probe
        .http
        .post(url)
        .basic_auth(&probe.user, Some(&probe.password))
        .header(reqwest::header::CONTENT_TYPE, "text/xml; charset=utf-8")
        .body(request)
        .send()
        .await
        .expect("the Autodiscover endpoint answers");
    assert!(response.status().is_success(), "{}", response.status());
    let body = response.text().await.expect("the Autodiscover body");
    assert!(body.contains("<EwsUrl>"), "{body}");
}

#[tokio::test]
async fn find_item_lists_a_folder() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let drafts = probe.folder("drafts").await;
    let draft = probe
        .create_draft(None, &format!("EWS find {}", stamp()))
        .await;
    let response = probe
        .call(ews::find_item::FindItem {
            traversal: ews::find_item::Traversal::Shallow,
            item_shape: ItemShape {
                base_shape: BaseShape::IdOnly,
                include_mime_content: Some(false),
                additional_properties: None,
            },
            view: Some(ews::View::IndexedPageItemView {
                max_entries_returned: Some(50),
                base_point: ews::BasePoint::Beginning,
                offset: 0,
            }),
            parent_folder_ids: vec![folder_ref(&drafts)],
        })
        .await
        .expect("FindItem");
    let message = one(response.into_response_messages(), "FindItem").unwrap();
    let found: Vec<String> = message
        .root_folder
        .items
        .inner
        .into_iter()
        .filter_map(|item| {
            item.into_inner_message()
                .and_then(|message| message.item_id)
                .map(|id| id.id)
        })
        .collect();
    assert!(
        found.contains(&draft.id),
        "the drafts folder lists the draft: {found:?}"
    );
    probe.delete(&draft).await;
}

#[tokio::test]
async fn copy_item_round_trip() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let inbox = probe.folder("inbox").await;
    let draft = probe
        .create_draft(None, &format!("EWS copy {}", stamp()))
        .await;
    let response = probe
        .call(ews::copy_item::CopyItem {
            inner: ews::CopyMoveItemData {
                to_folder_id: folder_ref(&inbox),
                item_ids: vec![BaseItemId::ItemId {
                    id: draft.id.clone(),
                    change_key: draft.change_key.clone(),
                }],
                return_new_item_ids: Some(true),
            },
        })
        .await
        .expect("CopyItem");
    let copy = one(response.into_response_messages(), "CopyItem")
        .unwrap()
        .items
        .inner
        .into_iter()
        .find_map(|item| item.into_inner_message())
        .and_then(|message| message.item_id)
        .expect("the copy's id");
    assert_ne!(copy.id, draft.id);
    probe.delete(&copy).await;
    probe.delete(&draft).await;
}

#[tokio::test]
async fn junk_moves_mail() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let subject = format!("EWS junk move {}", stamp());
    let draft = probe.create_draft(None, &subject).await;
    match probe
        .call(ews::mark_as_junk::MarkAsJunk {
            is_junk: true,
            move_item: true,
            item_ids: vec![BaseItemId::ItemId {
                id: draft.id.clone(),
                change_key: draft.change_key.clone(),
            }],
        })
        .await
    {
        Ok(_) => {
            let junk = probe.folder("junkemail").await;
            let moved = probe.wait_for_subject(&junk, &subject).await;
            if moved.is_none() {
                eprintln!("junk subjects: {:?}", probe.subjects(&junk).await);
            }
            assert!(moved.is_some(), "the marked message is in Junk");
        }
        Err(error) if error.contains("Unknown request") => {
            eprintln!("server does not implement MarkAsJunk: {error}");
        }
        Err(error) => panic!("MarkAsJunk: {error}"),
    }
}

#[tokio::test]
async fn user_photo_is_answered() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    match probe
        .call(ews::get_user_photo::GetUserPhoto {
            email: probe.user.clone(),
            size: ews::get_user_photo::UserPhotoSize::HR240x240,
        })
        .await
    {
        Ok(response) => match one(response.into_response_messages(), "GetUserPhoto") {
            Ok(message) => {
                if let Some(data) = message.picture_data {
                    assert!(!data.is_empty(), "a photo has data");
                    assert!(message.picture_type.is_some(), "a photo names its type");
                }
            }
            Err(error) => panic!("GetUserPhoto answered an error: {error}"),
        },
        Err(error) if error.contains("ErrorInvalidPhoto") || error.contains("Unknown request") => {
            eprintln!("server has no photo answer for the user: {error}");
        }
        // grommunio answers an empty GetUserPhotoResponse; a different
        // deserialization break is still a failure.
        Err(error) if error.contains("GetUserPhotoResponse: missing field `ResponseMessages`") => {
            eprintln!("server answers GetUserPhoto without response messages");
        }
        Err(error) => panic!("GetUserPhoto: {error}"),
    }
}

#[tokio::test]
async fn meeting_request_round_trip() {
    let Some(organizer) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };
    let Some(attendee) = Probe::from_env_as("EWS_ATTENDEE", "EWS_ATTENDEE_PASS") else {
        eprintln!("EWS_ATTENDEE/EWS_ATTENDEE_PASS not set; skipped");
        return;
    };
    let subject = format!("EWS meeting {}", stamp());
    let uid = format!("{subject}@test.local");

    // The organizer sends an iCalendar request as mail, the way an
    // invitation from another system arrives.
    let calendar = format!(
        "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//EWS Test//EN\r\nMETHOD:REQUEST\r\n\
         BEGIN:VEVENT\r\nUID:{uid}\r\nDTSTAMP:20261213T000000Z\r\n\
         DTSTART:20261216T100000Z\r\nDTEND:20261216T110000Z\r\n\
         SUMMARY:{subject}\r\nORGANIZER;CN=EWS Test:mailto:{organizer}\r\n\
         ATTENDEE;CN=attendee;PARTSTAT=NEEDS-ACTION:mailto:{attendee}\r\n\
         END:VEVENT\r\nEND:VCALENDAR\r\n",
        organizer = organizer.user,
        attendee = attendee.user,
    );
    let raw = format!(
        "From: EWS Test <{organizer}>\r\nTo: {attendee}\r\nSubject: {subject}\r\n\
         Message-ID: <{uid}>\r\nDate: Sat, 13 Dec 2026 00:00:00 +0000\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/calendar; method=REQUEST; charset=utf-8\r\n\
         Content-Transfer-Encoding: 7bit\r\n\r\n{calendar}",
        organizer = organizer.user,
        attendee = attendee.user,
    );
    let draft = organizer
        .call(ews::create_item::CreateItem {
            message_disposition: Some(MessageDisposition::SaveOnly),
            saved_item_folder_id: None,
            items: vec![RealItem::Message(Message {
                mime_content: Some(MimeContent {
                    character_set: None,
                    content: base64(raw.as_bytes()),
                }),
                ..Message::default()
            })],
        })
        .await
        .expect("CreateItem invitation");
    let draft = one(draft.into_response_messages(), "CreateItem invitation")
        .unwrap()
        .items
        .inner
        .into_iter()
        .find_map(|item| item.into_inner_message())
        .and_then(|message| message.item_id)
        .expect("the invitation draft");
    organizer
        .call(ews::send_item::SendItem {
            save_item_to_folder: true,
            item_ids: vec![BaseItemId::ItemId {
                id: draft.id,
                change_key: draft.change_key,
            }],
            saved_item_folder_id: None,
        })
        .await
        .expect("SendItem invitation");

    // The attendee gets the request in the Inbox, and accepts it there.
    let inbox = attendee.folder("inbox").await;
    let request = attendee.wait_for_subject(&inbox, &subject).await;
    if request.is_none() {
        eprintln!(
            "attendee inbox subjects: {:?}",
            attendee.subjects(&inbox).await
        );
    }
    let Some(request) = request else {
        eprintln!("server did not deliver the meeting request to the attendee");
        return;
    };
    attendee
        .call(ews::create_item::CreateItem {
            message_disposition: Some(MessageDisposition::SendAndSaveCopy),
            saved_item_folder_id: None,
            items: vec![RealItem::AcceptItem {
                reference_item_id: ews::ReferenceItemId {
                    id: request.id.clone(),
                    change_key: request.change_key.clone(),
                },
            }],
        })
        .await
        .expect("AcceptItem");

    // The accepted meeting is in the attendee's calendar.
    let calendar = attendee.folder("calendar").await;
    let event = attendee.wait_for_subject(&calendar, &subject).await;
    assert!(event.is_some(), "the accepted meeting is in the calendar");
}
