//! Photos of mailbox users, as Exchange knows them.

use super::client::EwsClient;
use crate::error::{CoreError, Result};
use base64::Engine;
use base64::prelude::BASE64_STANDARD;
use ews::get_user_photo::{GetUserPhoto, UserPhotoSize};

/// The largest side of the photo wanted: enough for the 38 px avatar on a
/// high-density screen.
const PHOTO_SIZE: UserPhotoSize = UserPhotoSize::HR120x120;

/// Asks the server for `email`'s photo, or `None` when it has none.
pub(crate) async fn user_photo(client: &EwsClient, email: &str) -> Result<Option<Vec<u8>>> {
    let response = client
        .call(GetUserPhoto {
            email: email.to_owned(),
            size: PHOTO_SIZE,
        })
        .await?;
    let Some(data) = response.picture_data else {
        return Ok(None);
    };
    let data = data.trim();
    if data.is_empty() {
        return Ok(None);
    }
    // Exchange wraps long values at arbitrary points, and base64 ignores
    // whitespace.
    let compact = data
        .split_ascii_whitespace()
        .collect::<String>();
    BASE64_STANDARD
        .decode(compact)
        .map(Some)
        .map_err(|error| CoreError::Ews(format!("invalid user photo: {error}")))
}
