//! Reading Exchange items.

use super::client::EwsClient;
use crate::error::{CoreError, Result};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ews::get_item::GetItem;
use ews::{BaseItemId, BaseShape, ItemShape, RealItem};

/// The whole MIME message of one Exchange item, or `None` when the server no
/// longer has it.
pub(crate) async fn mime_content(client: &EwsClient, item_id: &str) -> Result<Option<Vec<u8>>> {
    let response = client
        .call(GetItem {
            item_shape: ItemShape {
                base_shape: BaseShape::Default,
                include_mime_content: Some(true),
                additional_properties: None,
            },
            item_ids: vec![BaseItemId::ItemId {
                id: item_id.to_owned(),
                change_key: None,
            }],
        })
        .await?;
    response
        .items
        .inner
        .into_iter()
        .find_map(RealItem::into_inner_message)
        .and_then(|message| message.mime_content)
        .map(|content| BASE64_STANDARD.decode(content.content))
        .transpose()
        .map_err(|error| CoreError::Ews(format!("invalid MIME content: {error}")))
}
