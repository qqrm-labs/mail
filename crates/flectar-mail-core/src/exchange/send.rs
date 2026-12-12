//! Sending mail through Exchange Web Services.

use super::client::{EwsClient, ews_url};
use crate::accounts::credentials::{self, Slot};
use crate::error::{CoreError, Result};
use crate::models::AccountConfig;
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ews::create_item::CreateItem;
use ews::send_item::SendItem;
use ews::{BaseItemId, Message, MessageDisposition, MimeContent, RealItem};

/// Submits one RFC 5322 message to the account's Exchange server, which sends
/// it and files a copy in Sent Items.
pub(crate) async fn send(config: &AccountConfig, password: &str, raw: &[u8]) -> Result<()> {
    let client = EwsClient::connect(
        crate::net::proxy::Owner::Account(config.id),
        &ews_url(&config.incoming_host),
        &config.username,
        password,
    )
    .await?;
    let message = Message {
        mime_content: Some(MimeContent {
            character_set: None,
            content: BASE64_STANDARD.encode(raw),
        }),
        ..Message::default()
    };
    // Save the message first and send the saved item after. Sending the same
    // item twice cannot deliver it twice: once it is sent it leaves the
    // Drafts folder, so a repeated send is refused instead of sent again.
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
        .ok_or_else(|| CoreError::Ews("Exchange saved no draft to send".into()))?;
    let item = BaseItemId::ItemId {
        id: item_id.id,
        change_key: item_id.change_key,
    };
    let send = SendItem {
        save_item_to_folder: true,
        item_ids: vec![item.clone()],
        saved_item_folder_id: None,
    };
    match client.call(send).await {
        Ok(_) => Ok(()),
        // The answer to the first send may have been lost after Exchange
        // took it. Repeating the send of the same item either succeeds, or
        // reports the item gone because it was already sent: neither sends
        // the message twice.
        Err(first) => match client
            .call(SendItem {
                save_item_to_folder: true,
                item_ids: vec![item],
                saved_item_folder_id: None,
            })
            .await
        {
            Ok(_) => Ok(()),
            Err(second) if item_already_sent(&second) => Ok(()),
            Err(_) => Err(first),
        },
    }
}

/// Whether a send was refused because the item is no longer there, which is
/// what an earlier accepted send leaves behind.
fn item_already_sent(error: &CoreError) -> bool {
    match error {
        CoreError::Ews(message) => {
            message.contains("ErrorItemNotFound") || message.contains("ErrorInvalidItemId")
        }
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

    #[test]
    fn a_repeated_send_of_a_sent_item_counts_as_sent() {
        assert!(item_already_sent(&CoreError::Ews(
            "SendItem: ErrorItemNotFound: The specified object was not found".into()
        )));
        // A lost answer is not a reason to stop: the next attempt decides.
        assert!(!item_already_sent(&CoreError::Network(
            "EWS SendItem: operation timed out".into()
        )));
        assert!(!item_already_sent(&CoreError::Ews(
            "SendItem: ErrorInvalidRecipients: bad address".into()
        )));
    }
}
