//! Live EWS checks against a grommunio server.
//!
//! Skipped unless the server is given:
//!
//! ```text
//! EWS_URL=https://localhost/EWS/Exchange.asmx EWS_USER=ews@test.local \
//! EWS_PASS=... cargo test -p flectar-mail-core --test grommunio_e2e
//! ```
//!
//! grommunio answers Basic auth, not NTLM, so this exercises the SOAP layer
//! (the `ews` crate's exact XML) and not the app's NTLM connection.

use ews::soap::{Envelope, Header};
use ews::server_version::ExchangeServerVersion;
use ews::{
    BaseFolderId, BaseItemId, BaseShape, FolderShape, ItemShape, Message,
    MessageDisposition, MimeContent, Operation, OperationResponse, PathToElement, RealItem,
    ResponseClass,
};

const REQUEST_VERSION: ExchangeServerVersion = ExchangeServerVersion::Exchange2013;

struct Probe {
    http: reqwest::Client,
    url: String,
    user: String,
    password: String,
}

impl Probe {
    fn from_env() -> Option<Self> {
        let url = std::env::var("EWS_URL").ok()?;
        let user = std::env::var("EWS_USER").ok()?;
        let password = std::env::var("EWS_PASS").ok()?;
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
            .map_err(|e| e.to_string())
    }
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
        if let ews::Folder::Folder {
            folder_id: Some(id),
            ..
        } = folder
        {
            return Some(id.id);
        }
    }
    None
}

#[tokio::test]
async fn folders_mail_and_send_round_trip() {
    let Some(probe) = Probe::from_env() else {
        eprintln!("EWS_URL/EWS_USER/EWS_PASS not set; skipped");
        return;
    };

    // The Inbox is the mailbox's anchor.
    let inbox = probe
        .call(ews::get_folder::GetFolder {
            folder_shape: FolderShape {
                base_shape: BaseShape::Default,
                additional_properties: None,
            },
            folder_ids: vec![BaseFolderId::DistinguishedFolderId {
                id: "inbox".to_string(),
                change_key: None,
                mailbox: None,
            }],
        })
        .await
        .expect("GetFolder");
    let inbox = folder_id(
        one(inbox.into_response_messages(), "GetFolder")
            .unwrap()
            .folders,
    )
    .expect("inbox id");
    eprintln!("inbox={inbox}");

    // The mailbox root is the parent of the top-level folders, and is not
    // itself a folder of the hierarchy: this is why the root id is read.
    let root = probe
        .call(ews::get_folder::GetFolder {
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
        .await
        .expect("GetFolder msgfolderroot");
    let root = folder_id(one(root.into_response_messages(), "GetFolder root").unwrap().folders)
        .expect("root id");
    eprintln!("root={root}");

    // The whole hierarchy under the mailbox root, as the mail sync reads it.
    let hierarchy = probe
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
            sync_state: None,
        })
        .await
        .expect("SyncFolderHierarchy");
    let hierarchy = one(hierarchy.into_response_messages(), "SyncFolderHierarchy").unwrap();
    eprintln!("hierarchy changes={}", hierarchy.changes.inner.len());
    // The Inbox is top level: its parent is the root, which no local folder
    // stands for.
    let inbox_parent = hierarchy
        .changes
        .inner
        .iter()
        .find_map(|change| match change {
            ews::sync_folder_hierarchy::Change::Create { folder }
            | ews::sync_folder_hierarchy::Change::Update { folder } => match folder {
                ews::Folder::Folder {
                    display_name: Some(name),
                    parent_folder_id: Some(parent),
                    ..
                } if name == "Inbox" => Some(parent.id.clone()),
                _ => None,
            },
            _ => None,
        })
        .expect("the Inbox in the hierarchy");
    assert_eq!(inbox_parent, root, "the Inbox sits under the mailbox root");

    // A draft saved the way a send saves it, with the app's own MIME.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let raw = format!(
        "From: EWS Test <{user}>\r\nTo: {user}\r\nSubject: EWS round trip {stamp}\r\n\
         Message-ID: <ews-{stamp}@test.local>\r\nDate: Sat, 13 Dec 2026 00:00:00 +0000\r\n\
         MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\n\
         Hello from the EWS test.\r\n",
        user = probe.user
    );
    let created = probe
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
        .expect("CreateItem");
    let draft = one(created.into_response_messages(), "CreateItem")
        .unwrap()
        .items
        .inner
        .into_iter()
        .find_map(|item| item.into_inner_message())
        .and_then(|message| message.item_id)
        .expect("draft id");
    eprintln!("draft={}", draft.id);

    // The item's own fields come back with the MIME content.
    let fetched = probe
        .call(ews::get_item::GetItem {
            item_shape: ItemShape {
                base_shape: BaseShape::IdOnly,
                include_mime_content: Some(true),
                additional_properties: Some(vec![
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
                ]),
            },
            item_ids: vec![BaseItemId::ItemId {
                id: draft.id.clone(),
                change_key: None,
            }],
        })
        .await
        .expect("GetItem");
    let fetched = one(fetched.into_response_messages(), "GetItem").unwrap();
    let message = fetched
        .items
        .inner
        .into_iter()
        .find_map(|item| item.into_inner_message())
        .expect("the message");
    assert!(message.mime_content.is_some(), "MIME content came back");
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
    // deliver twice.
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
    let again = probe
        .call(ews::send_item::SendItem {
            save_item_to_folder: true,
            item_ids: vec![BaseItemId::ItemId {
                id: draft.id.clone(),
                change_key: draft.change_key.clone(),
            }],
            saved_item_folder_id: None,
        })
        .await;
    eprintln!("second send: {again:?}");

    // A read-marking of the whole Inbox without receipts. grommunio does not
    // implement this operation, so its refusal is reported, not failed.
    match probe
        .call(ews::mark_all_read::MarkAllItemsAsRead {
            read_flag: true,
            suppress_read_receipts: true,
            folder_ids: vec![BaseFolderId::FolderId {
                id: inbox,
                change_key: None,
            }],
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

fn base64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}
