//! Sending mail through Exchange Web Services.

use super::client::{EwsClient, ews_url};
use crate::accounts::credentials::{self, Slot};
use crate::db::{Db, repo};
use crate::error::{CoreError, Result};
use crate::models::AccountConfig;
use crate::models::roles;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ews::create_item::CreateItem;
use ews::send_item::SendItem;
use ews::{BaseFolderId, BaseItemId, Message, MessageDisposition, MimeContent, RealItem};

/// The Exchange draft an earlier try saved for this send.
pub(crate) struct Draft {
    pub item_id: String,
    pub change_key: Option<String>,
}

/// Submits one RFC 5322 message to the account's Exchange server, which sends
/// it and files a copy in Sent Items.
///
/// The message is saved as a draft first, and only that saved item is sent.
/// A repeated send of one item cannot deliver it twice: once sent, it is no
/// longer in Drafts. The draft's id is kept with the action, so a retry sends
/// the same item rather than saving another copy.
pub(crate) async fn send(
    config: &AccountConfig,
    password: &str,
    raw: &[u8],
    draft: Option<Draft>,
    db: &Db,
    action_id: i64,
) -> Result<()> {
    let client = EwsClient::connect(
        crate::net::proxy::Owner::Account(config.id),
        &ews_url(&config.incoming_host),
        &config.username,
        password,
        &config.settings.connection.trusted_certificate_pem,
    )
    .await?;
    let draft = match draft {
        Some(draft) => draft,
        None => {
            let message = Message {
                mime_content: Some(MimeContent {
                    character_set: None,
                    content: BASE64_STANDARD.encode(raw),
                }),
                ..Message::default()
            };
            let created = client
                .call(CreateItem {
                    message_disposition: Some(MessageDisposition::SaveOnly),
                    saved_item_folder_id: None,
                    items: vec![RealItem::Message(message)],
                })
                .await?;
            let item_id = created
                .items
                .inner
                .into_iter()
                .find_map(|item| item.into_inner_message())
                .and_then(|message| message.item_id)
                .ok_or_else(|| CoreError::ews("Exchange saved no draft to send"))?;
            let draft = Draft {
                item_id: item_id.id,
                change_key: item_id.change_key,
            };
            let (item_id, change_key) = (draft.item_id.clone(), draft.change_key.clone());
            db.write_durable(move |tx| {
                repo::actions::note_ews_draft(tx, action_id, &item_id, change_key.as_deref())
            })
            .await?;
            draft
        }
    };
    // The server files the sent copy in the signed-in user's Sent Items by
    // default; a shared mailbox's copy belongs in its own.
    let account_id = config.id;
    let saved_item_folder_id = db
        .read(move |conn| {
            let folder = repo::folders::by_role(conn, account_id, roles::SENT)?;
            match folder {
                Some(folder) => repo::ews::folder_id(conn, account_id, folder.id),
                None => Ok(None),
            }
        })
        .await?
        .map(|id| BaseFolderId::FolderId {
            id,
            change_key: None,
        });
    // From here on the server may take the message, whatever happens to this
    // device: a lost answer must not become a second delivery.
    db.write_durable(move |tx| repo::actions::note_ews_send_attempt(tx, action_id))
        .await?;
    let sent = client
        .call(SendItem {
            save_item_to_folder: true,
            item_ids: vec![BaseItemId::ItemId {
                id: draft.item_id,
                change_key: draft.change_key,
            }],
            saved_item_folder_id,
        })
        .await;
    match sent {
        Ok(_) => Ok(()),
        Err(error) if may_have_sent(&error) => Err(CoreError::SendUncertain(format!(
            "Exchange may have sent the message, but its answer was lost ({error}); check Sent before sending it again"
        ))),
        Err(error) => {
            // The server refused it outright: the message waits in Drafts
            // for the next try.
            db.write_durable(move |tx| repo::actions::forget_ews_send_attempt(tx, action_id))
                .await?;
            Err(error)
        }
    }
}

/// Whether a send error leaves it open whether the server took the message.
fn may_have_sent(error: &CoreError) -> bool {
    match error {
        // The request went out and its answer did not come back.
        CoreError::Network(_) | CoreError::Offline => true,
        // The item is no longer there: it was sent, or removed elsewhere.
        // A server error may also follow a request it took.
        CoreError::Ews(error) => error.is_item_gone() || error.is_maybe_processed(),
        _ => false,
    }
}

/// Loads the account's saved password for a submission.
pub(crate) async fn password(
    credentials: crate::accounts::credentials::CredentialStoreHandle,
    account_id: i64,
) -> Result<String> {
    credentials::load_async(credentials, account_id, Slot::Password).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::EwsError;

    /// The error an EWS server refusal becomes.
    fn refused(code: ews::ResponseCode, http_status: Option<u16>) -> CoreError {
        CoreError::Ews(EwsError {
            operation: "SendItem",
            code: Some(code),
            http_status,
            message: "refused".into(),
        })
    }

    #[test]
    fn a_lost_answer_leaves_the_send_open() {
        assert!(may_have_sent(&CoreError::Network(
            "EWS SendItem: operation timed out".into()
        )));
        assert!(may_have_sent(&refused(
            ews::ResponseCode::ErrorItemNotFound,
            None
        )));
        // A server error may follow a request the server took. A SOAP
        // error comes over HTTP 200, so it has no HTTP status.
        assert!(may_have_sent(&refused(
            ews::ResponseCode::ErrorInternalServerError,
            None
        )));
        assert!(may_have_sent(&refused(
            ews::ResponseCode::ErrorServerBusy,
            None
        )));
        // An outright refusal is safe to retry: nothing went out.
        assert!(!may_have_sent(&refused(
            ews::ResponseCode::ErrorInvalidRecipients,
            None
        )));
        assert!(!may_have_sent(&CoreError::Auth(
            "EWS sign-in was refused (HTTP 401)".into()
        )));
    }
}
