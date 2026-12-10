//! Exchange accounts: the EWS sync states, which local folder each EWS
//! folder stands for, and which local message each EWS item became.

use crate::error::Result;
use rusqlite::{Connection, OptionalExtension, params};

/// The folder hierarchy's sync state, or `None` before the first complete sync.
pub fn hierarchy_state(conn: &Connection, account_id: i64) -> Result<Option<String>> {
    conn.query_row(
        "SELECT sync_state FROM ews_sync_state WHERE account_id = ?1 AND folder_id = 0",
        [account_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

pub fn set_hierarchy_state(conn: &Connection, account_id: i64, state: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO ews_sync_state (account_id, folder_id, sync_state) VALUES (?1, 0, ?2)
         ON CONFLICT(account_id, folder_id) DO UPDATE SET sync_state = excluded.sync_state",
        params![account_id, state],
    )?;
    Ok(())
}

/// One folder's item sync state.
pub fn folder_state(conn: &Connection, account_id: i64, folder_id: i64) -> Result<Option<String>> {
    conn.query_row(
        "SELECT sync_state FROM ews_sync_state WHERE account_id = ?1 AND folder_id = ?2",
        params![account_id, folder_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

pub fn set_folder_state(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    state: &str,
) -> Result<()> {
    conn.execute(
        "INSERT INTO ews_sync_state (account_id, folder_id, sync_state) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, folder_id) DO UPDATE SET sync_state = excluded.sync_state",
        params![account_id, folder_id, state],
    )?;
    Ok(())
}

/// Records which local folder an EWS folder stands for.
pub fn set_folder(
    conn: &Connection,
    account_id: i64,
    ews_id: &str,
    folder_id: i64,
) -> Result<()> {
    conn.execute(
        "INSERT INTO ews_folders (account_id, ews_id, folder_id) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, ews_id) DO UPDATE SET folder_id = excluded.folder_id",
        params![account_id, ews_id, folder_id],
    )?;
    Ok(())
}

/// The EWS folder a local folder stands for.
pub fn folder_id(conn: &Connection, account_id: i64, folder_id: i64) -> Result<Option<String>> {
    conn.query_row(
        "SELECT ews_id FROM ews_folders WHERE account_id = ?1 AND folder_id = ?2",
        params![account_id, folder_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// The folder is gone from the server: its local copy is marked so.
pub fn drop_folder(conn: &Connection, account_id: i64, ews_id: &str) -> Result<()> {
    conn.execute(
        "UPDATE folders SET missing_on_server = 1
         WHERE id = (SELECT folder_id FROM ews_folders WHERE account_id = ?1 AND ews_id = ?2)",
        params![account_id, ews_id],
    )?;
    conn.execute(
        "DELETE FROM ews_folders WHERE account_id = ?1 AND ews_id = ?2",
        params![account_id, ews_id],
    )?;
    Ok(())
}

/// Remembers which message an EWS item became.
pub fn record_item(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    item_id: &str,
    message_id: Option<i64>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO ews_items (account_id, folder_id, item_id, message_id)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(account_id, folder_id, item_id)
         DO UPDATE SET message_id = excluded.message_id",
        params![account_id, folder_id, item_id, message_id],
    )?;
    Ok(())
}

/// Applies a server read-flag change to the message an item became.
pub fn set_item_read(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    item_id: &str,
    is_read: bool,
) -> Result<()> {
    conn.execute(
        "UPDATE messages SET is_read = ?4
         WHERE id = (SELECT message_id FROM ews_items
                     WHERE account_id = ?1 AND folder_id = ?2 AND item_id = ?3)
           AND is_read <> ?4",
        params![account_id, folder_id, item_id, is_read],
    )?;
    Ok(())
}

/// Removes the message an EWS item became, and the item.
pub fn delete_item(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    item_id: &str,
) -> Result<()> {
    let message_id: Option<Option<i64>> = conn
        .query_row(
            "SELECT message_id FROM ews_items
             WHERE account_id = ?1 AND folder_id = ?2 AND item_id = ?3",
            params![account_id, folder_id, item_id],
            |row| row.get(0),
        )
        .optional()?;
    conn.execute(
        "DELETE FROM ews_items WHERE account_id = ?1 AND folder_id = ?2 AND item_id = ?3",
        params![account_id, folder_id, item_id],
    )?;
    if let Some(Some(message_id)) = message_id {
        super::messages::delete(conn, message_id)?;
    }
    Ok(())
}
