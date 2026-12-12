/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use ews_proc_macros::operation_response;
use serde::Deserialize;
use xml_struct::XmlSerialize;

use crate::{BaseFolderId, BaseItemId, MESSAGES_NS_URI};

/// A request to send an item that already exists on the server, such as a
/// saved draft.
///
/// See <https://learn.microsoft.com/en-us/exchange/client-developer/web-service-reference/senditem>
#[derive(Clone, Debug, XmlSerialize)]
#[xml_struct(default_ns = MESSAGES_NS_URI)]
#[operation_response(SendItemResponseMessage)]
pub struct SendItem {
    /// Whether the sent item is kept in a folder, by default Sent Items.
    ///
    /// See <https://learn.microsoft.com/en-us/exchange/client-developer/web-service-reference/senditem#saveitemtofolder-attribute>
    #[xml_struct(attribute)]
    pub save_item_to_folder: bool,

    /// The items to send.
    ///
    /// See <https://learn.microsoft.com/en-us/exchange/client-developer/web-service-reference/itemids>
    pub item_ids: Vec<BaseItemId>,

    /// The folder to keep the sent copy in, Sent Items when absent.
    ///
    /// See <https://learn.microsoft.com/en-us/exchange/client-developer/web-service-reference/saveditemfolderid>
    pub saved_item_folder_id: Option<BaseFolderId>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct SendItemResponseMessage {}

#[cfg(test)]
mod tests {
    use crate::test_utils::{assert_deserialized_content, assert_serialized_content, minify_xml};
    use crate::{BaseFolderId, BaseItemId, ResponseClass, ResponseMessages};

    use super::{SendItem, SendItemResponse, SendItemResponseMessage};

    #[test]
    fn test_serialize_send_item() {
        let request = SendItem {
            save_item_to_folder: true,
            item_ids: vec![BaseItemId::ItemId {
                id: "AAMk".to_string(),
                change_key: Some("CQAA".to_string()),
            }],
            saved_item_folder_id: Some(BaseFolderId::DistinguishedFolderId {
                id: "sentitems".to_string(),
                change_key: None,
                mailbox: None,
            }),
        };

        let expected = minify_xml(
            r#"
            <SendItem xmlns="http://schemas.microsoft.com/exchange/services/2006/messages" SaveItemToFolder="true">
              <ItemIds>
                <t:ItemId Id="AAMk" ChangeKey="CQAA"/>
              </ItemIds>
              <SavedItemFolderId>
                <t:DistinguishedFolderId Id="sentitems"></t:DistinguishedFolderId>
              </SavedItemFolderId>
            </SendItem>"#,
        );

        assert_serialized_content(&request, "SendItem", &expected);
    }

    #[test]
    fn test_deserialize_send_item_response() {
        let content = r#"
            <SendItemResponse
                xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"
                xmlns="http://schemas.microsoft.com/exchange/services/2006/messages">
              <m:ResponseMessages>
                <m:SendItemResponseMessage ResponseClass="Success">
                  <m:ResponseCode>NoError</m:ResponseCode>
                </m:SendItemResponseMessage>
              </m:ResponseMessages>
            </SendItemResponse>"#;

        let expected = SendItemResponse {
            response_messages: ResponseMessages {
                response_messages: vec![ResponseClass::Success(SendItemResponseMessage {})],
            },
        };

        assert_deserialized_content(content, expected);
    }
}
