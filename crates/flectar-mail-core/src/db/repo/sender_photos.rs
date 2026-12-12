//! Photos of senders fetched from their mail server, with a time limit so a
//! changed photo is picked up again.

use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// A photo the server gave, or the fact that it had none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CachedSenderPhoto {
    pub account_id: i64,
    /// `None` when the server had no photo of the address.
    pub bytes: Option<Vec<u8>>,
    /// Unix milliseconds.
    pub fetched_at: i64,
}

/// The stored photo of `address`, whatever its age.
pub fn get(conn: &Connection, address: &str) -> Result<Option<CachedSenderPhoto>> {
    conn.query_row(
        "SELECT account_id, bytes, fetched_at FROM sender_photos
         WHERE address = ?1 COLLATE NOCASE",
        [address.trim()],
        |row| {
            Ok(CachedSenderPhoto {
                account_id: row.get(0)?,
                bytes: row.get(1)?,
                fetched_at: row.get(2)?,
            })
        },
    )
    .optional()
    .map_err(Into::into)
}

/// Remember the server's answer for `address`: a photo, or `None` for its
/// having none.
pub fn put(
    conn: &Connection,
    address: &str,
    account_id: i64,
    bytes: Option<&[u8]>,
    fetched_at: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO sender_photos (address, account_id, bytes, fetched_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(address) DO UPDATE SET
             account_id = excluded.account_id,
             bytes = excluded.bytes,
             fetched_at = excluded.fetched_at",
        params![address.trim(), account_id, bytes, fetched_at],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testutil;

    #[test]
    fn a_photo_is_kept_by_any_case_of_its_address_and_replaced() {
        let conn = testutil::conn();
        assert_eq!(get(&conn, "Person@Example.test").unwrap(), None);
        put(&conn, "person@example.test", 1, Some(&[1, 2]), 100).unwrap();
        assert_eq!(
            get(&conn, " Person@Example.TEST ").unwrap(),
            Some(CachedSenderPhoto {
                account_id: 1,
                bytes: Some(vec![1, 2]),
                fetched_at: 100,
            })
        );
        put(&conn, "person@example.test", 2, None, 200).unwrap();
        assert_eq!(
            get(&conn, "person@example.test").unwrap(),
            Some(CachedSenderPhoto {
                account_id: 2,
                bytes: None,
                fetched_at: 200,
            })
        );
    }
}
