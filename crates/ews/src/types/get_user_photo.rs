/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org/MPL/2.0/. */

use ews_proc_macros::operation_response;
use serde::Deserialize;
use xml_struct::XmlSerialize;

use crate::MESSAGES_NS_URI;

/// The size of a user photo an Exchange server returns.
///
/// See <https://learn.microsoft.com/en-us/exchange/client-developer/web-service-reference/getuserphoto-operation>
#[derive(Clone, Copy, Debug, PartialEq, Eq, XmlSerialize)]
#[xml_struct(text)]
#[allow(non_camel_case_types)]
pub enum UserPhotoSize {
    HR48x48,
    HR64x64,
    HR96x96,
    HR120x120,
    HR240x240,
    HR360x360,
    HR432x432,
    HR504x504,
    HR648x648,
    HR720x720,
}

/// A request for the photo of a mailbox user or contact.
///
/// See <https://learn.microsoft.com/en-us/exchange/client-developer/web-service-reference/getuserphoto-operation>
#[derive(Clone, Debug, XmlSerialize)]
#[xml_struct(default_ns = MESSAGES_NS_URI)]
#[operation_response(GetUserPhotoResponseMessage)]
pub struct GetUserPhoto {
    /// The address whose photo is wanted.
    pub email: String,
    /// The largest dimension of the returned image.
    pub size: UserPhotoSize,
}

/// A response to a [`GetUserPhoto`] request.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "PascalCase")]
pub struct GetUserPhotoResponseMessage {
    /// The image, base64-encoded.
    pub picture_data: Option<String>,
    /// Its format, such as `JPEG` or `PNG`.
    pub picture_type: Option<String>,
}

#[cfg(test)]
mod test {
    use crate::{
        ResponseClass, ResponseMessages,
        get_user_photo::{GetUserPhoto, GetUserPhotoResponse, UserPhotoSize},
        test_utils::{assert_deserialized_content, assert_serialized_content, minify_xml},
    };

    #[test]
    fn test_serialize_get_user_photo() {
        let request = GetUserPhoto {
            email: "person@example.com".to_string(),
            size: UserPhotoSize::HR120x120,
        };

        let expected = minify_xml(
            r#"
            <GetUserPhoto xmlns="http://schemas.microsoft.com/exchange/services/2006/messages">
              <Email>person@example.com</Email>
              <Size>HR120x120</Size>
            </GetUserPhoto>"#,
        );

        assert_serialized_content(&request, "GetUserPhoto", &expected);
    }

    #[test]
    fn test_deserialize_get_user_photo_response() {
        let content = r#"
            <GetUserPhotoResponse
                xmlns:m="http://schemas.microsoft.com/exchange/services/2006/messages"
                xmlns:t="http://schemas.microsoft.com/exchange/services/2006/types"
                xmlns="http://schemas.microsoft.com/exchange/services/2006/messages">
              <m:ResponseMessages>
                <m:GetUserPhotoResponseMessage ResponseClass="Success">
                  <m:MessageText/>
                  <m:ResponseCode>NoError</m:ResponseCode>
                  <m:PictureData>AAEC</m:PictureData>
                  <m:PictureType>PNG</m:PictureType>
                </m:GetUserPhotoResponseMessage>
              </m:ResponseMessages>
            </GetUserPhotoResponse>"#;

        let response = GetUserPhotoResponse {
            response_messages: ResponseMessages {
                response_messages: vec![ResponseClass::Success(
                    crate::get_user_photo::GetUserPhotoResponseMessage {
                        picture_data: Some("AAEC".to_string()),
                        picture_type: Some("PNG".to_string()),
                    },
                )],
            },
        };

        assert_deserialized_content(content, response);
    }
}
