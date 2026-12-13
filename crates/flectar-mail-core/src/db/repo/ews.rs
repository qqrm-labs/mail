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
pub fn set_folder(conn: &Connection, account_id: i64, ews_id: &str, folder_id: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO ews_folders (account_id, ews_id, folder_id) VALUES (?1, ?2, ?3)
         ON CONFLICT(account_id, ews_id) DO UPDATE SET folder_id = excluded.folder_id",
        params![account_id, ews_id, folder_id],
    )?;
    Ok(())
}

/// The local folder an EWS folder stands for.
pub fn folder_local_id(conn: &Connection, account_id: i64, ews_id: &str) -> Result<Option<i64>> {
    conn.query_row(
        "SELECT folder_id FROM ews_folders WHERE account_id = ?1 AND ews_id = ?2",
        params![account_id, ews_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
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

/// The local message an EWS item already became, if it was stored before.
pub fn message_for_item(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    item_id: &str,
) -> Result<Option<i64>> {
    let message: Option<Option<i64>> = conn
        .query_row(
            "SELECT message_id FROM ews_items
             WHERE account_id = ?1 AND folder_id = ?2 AND item_id = ?3",
            params![account_id, folder_id, item_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(message.flatten())
}

/// The EWS item a local message came from, when it came from Exchange.
pub fn item_for_message(conn: &Connection, message_id: i64) -> Result<Option<String>> {
    conn.query_row(
        "SELECT item_id FROM ews_items WHERE message_id = ?1 LIMIT 1",
        [message_id],
        |row| row.get(0),
    )
    .optional()
    .map_err(Into::into)
}

/// Every EWS folder of the account, with the local folder it stands for.
pub fn list(conn: &Connection, account_id: i64) -> Result<Vec<(String, i64)>> {
    let mut stmt =
        conn.prepare("SELECT ews_id, folder_id FROM ews_folders WHERE account_id = ?1")?;
    let rows = stmt
        .query_map([account_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Lets go of the folders that sit under a folder the server no longer has,
/// as [`drop_folder`] does for a listed one. Returns how many were let go of
/// and the threads of the mail that moved.
pub fn drop_folders_under_missing(conn: &Connection, account_id: i64) -> Result<(usize, Vec<i64>)> {
    let ews_ids: Vec<String> = conn
        .prepare(
            "SELECT child.ews_id FROM ews_folders child
             JOIN folders folder ON folder.id = child.folder_id
             JOIN folders parent ON parent.id = folder.parent_id
             WHERE child.account_id = ?1 AND parent.missing_on_server = 1",
        )?
        .query_map([account_id], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut threads = Vec::new();
    for ews_id in &ews_ids {
        threads.extend(drop_folder(conn, account_id, ews_id)?);
    }
    Ok((ews_ids.len(), threads))
}

/// The folder is gone from the server: its local copy is marked so, its sync
/// state goes with the mapping, and its mail moves to the account's folder
/// for the same purpose. The folder row goes once nothing is left in it.
/// Returns the threads of the mail that moved.
pub fn drop_folder(conn: &Connection, account_id: i64, ews_id: &str) -> Result<Vec<i64>> {
    let folder_id: Option<i64> = conn
        .query_row(
            "SELECT folder_id FROM ews_folders WHERE account_id = ?1 AND ews_id = ?2",
            params![account_id, ews_id],
            |row| row.get(0),
        )
        .optional()?;
    conn.execute(
        "DELETE FROM ews_sync_state
         WHERE account_id = ?1 AND folder_id = (
             SELECT folder_id FROM ews_folders WHERE account_id = ?1 AND ews_id = ?2)",
        params![account_id, ews_id],
    )?;
    conn.execute(
        "UPDATE folders SET missing_on_server = 1
         WHERE id = (SELECT folder_id FROM ews_folders WHERE account_id = ?1 AND ews_id = ?2)",
        params![account_id, ews_id],
    )?;
    conn.execute(
        "DELETE FROM ews_folders WHERE account_id = ?1 AND ews_id = ?2",
        params![account_id, ews_id],
    )?;
    let Some(folder_id) = folder_id else {
        return Ok(Vec::new());
    };
    // The mail moves out as it does when IMAP drops a folder; the folder
    // marked above is no longer chosen as its own home. The row itself stays
    // until its children are gone too, which keeps their chain to the server
    // (see [`purge_missing`]).
    super::messages::rehome_mail(conn, account_id, &format!("f.id = {folder_id}"))
}

/// Removes the Exchange folders the server no longer has once they are empty
/// and have no children. Returns how many went.
pub fn purge_missing(conn: &Connection, account_id: i64) -> Result<usize> {
    Ok(conn.execute(
        "DELETE FROM folders
         WHERE account_id = ?1 AND missing_on_server = 1
           AND NOT EXISTS (SELECT 1 FROM messages WHERE folder_id = folders.id)
           AND NOT EXISTS (SELECT 1 FROM folders child WHERE child.parent_id = folders.id)",
        [account_id],
    )?)
}

/// Forgets one folder's item sync state, so the next sync lists the folder
/// from the start. Used when the server no longer knows the state.
pub fn clear_folder_state(conn: &Connection, account_id: i64, folder_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM ews_sync_state WHERE account_id = ?1 AND folder_id = ?2",
        params![account_id, folder_id],
    )?;
    Ok(())
}

/// Forgets the folder hierarchy's sync state, so the next sync lists every
/// folder again.
pub fn clear_hierarchy_state(conn: &Connection, account_id: i64) -> Result<()> {
    conn.execute(
        "DELETE FROM ews_sync_state WHERE account_id = ?1 AND folder_id = 0",
        [account_id],
    )?;
    Ok(())
}

/// The EWS item a local message came from, with its change key, preferring
/// the copy in `folder_id` when one is given.
pub fn item_id(
    conn: &Connection,
    message_id: i64,
    folder_id: Option<i64>,
) -> Result<Option<(String, Option<String>)>> {
    conn.query_row(
        "SELECT item_id, change_key FROM ews_items WHERE message_id = ?1
         ORDER BY (folder_id = ?2) DESC, folder_id
         LIMIT 1",
        params![message_id, folder_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()
    .map_err(Into::into)
}

/// Remembers which message an EWS item became.
pub fn record_item(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    item_id: &str,
    change_key: Option<&str>,
    message_id: Option<i64>,
) -> Result<()> {
    conn.execute(
        "INSERT INTO ews_items (account_id, folder_id, item_id, change_key, message_id)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(account_id, folder_id, item_id)
         DO UPDATE SET message_id = excluded.message_id,
                       change_key = excluded.change_key",
        params![account_id, folder_id, item_id, change_key, message_id],
    )?;
    Ok(())
}

/// Forgets the change keys of a message's items, so the next action fetches
/// the current ones.
pub fn forget_change_key(conn: &Connection, message_id: i64) -> Result<()> {
    conn.execute(
        "UPDATE ews_items SET change_key = NULL WHERE message_id = ?1",
        [message_id],
    )?;
    Ok(())
}

/// Keeps the change key an item had when it was last fetched.
pub fn set_change_key(
    conn: &Connection,
    account_id: i64,
    item_id: &str,
    change_key: &str,
) -> Result<()> {
    conn.execute(
        "UPDATE ews_items SET change_key = ?3
         WHERE account_id = ?1 AND item_id = ?2",
        params![account_id, item_id, change_key],
    )?;
    Ok(())
}

/// Applies a server read-flag change to the message an item became, and
/// returns its thread so the caller can refresh it.
pub fn set_item_read(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    item_id: &str,
    is_read: bool,
) -> Result<Option<i64>> {
    let thread: Option<Option<i64>> = conn
        .query_row(
            "SELECT thread_id FROM messages
             WHERE id = (SELECT message_id FROM ews_items
                         WHERE account_id = ?1 AND folder_id = ?2 AND item_id = ?3)",
            params![account_id, folder_id, item_id],
            |row| row.get(0),
        )
        .optional()?;
    conn.execute(
        "UPDATE messages SET is_read = ?4
         WHERE id = (SELECT message_id FROM ews_items
                     WHERE account_id = ?1 AND folder_id = ?2 AND item_id = ?3)
           AND is_read <> ?4",
        params![account_id, folder_id, item_id, is_read],
    )?;
    let Some(thread) = thread.flatten() else {
        return Ok(None);
    };
    super::threads::recompute(conn, thread)?;
    Ok(Some(thread))
}

/// What a server-side item delete removed from the local account.
pub struct DeletedItem {
    /// The thread the message was in, to refresh it.
    pub thread_id: Option<i64>,
    /// The stored original, to remove from disk.
    pub raw_path: Option<String>,
}

/// Removes the message an EWS item became, and the item. Returns what was
/// removed when the message went, for the caller to clean up outside the
/// database transaction.
pub fn delete_item(
    conn: &Connection,
    account_id: i64,
    folder_id: i64,
    item_id: &str,
) -> Result<Option<DeletedItem>> {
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
    let Some(Some(message_id)) = message_id else {
        return Ok(None);
    };
    // A server-side move deletes the item in one folder and creates it in
    // another. The message stays when another folder's item still stands for
    // it, or when the local row already moved elsewhere (the user moved it in
    // this app, which queued the server's side).
    let still_mapped: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM ews_items WHERE message_id = ?1)",
        [message_id],
        |row| row.get(0),
    )?;
    let local_folder: Option<Option<i64>> = conn
        .query_row(
            "SELECT folder_id FROM messages WHERE id = ?1",
            [message_id],
            |row| row.get(0),
        )
        .optional()?;
    if still_mapped || local_folder.flatten() != Some(folder_id) {
        return Ok(None);
    }
    let (thread_id, raw_path): (Option<i64>, Option<String>) = conn.query_row(
        "SELECT thread_id, raw_path FROM messages WHERE id = ?1",
        [message_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    super::messages::delete(conn, message_id)?;
    if let Some(thread) = thread_id {
        super::threads::recompute(conn, thread)?;
    }
    Ok(Some(DeletedItem {
        thread_id,
        raw_path,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::testutil;

    #[test]
    fn a_read_change_refreshes_its_thread() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (thread, message) = testutil::seed_message(&conn, "a@test.dev", "Subject", false);
        record_item(&conn, 1, 1, "ITEM", None, Some(message)).unwrap();

        assert_eq!(
            set_item_read(&conn, 1, 1, "ITEM", true).unwrap(),
            Some(thread)
        );
        let read: i64 = conn
            .query_row(
                "SELECT is_read FROM messages WHERE id = ?1",
                [message],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(read, 1);
        let unread: i64 = conn
            .query_row(
                "SELECT unread_count FROM threads WHERE id = ?1",
                [thread],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(unread, 0);
    }

    #[test]
    fn a_server_delete_returns_what_to_clean_up() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        let (thread, message) = testutil::seed_message(&conn, "a@test.dev", "Subject", false);
        conn.execute(
            "UPDATE messages SET raw_path = 'C:/mail/a.eml' WHERE id = ?1",
            [message],
        )
        .unwrap();
        record_item(&conn, 1, 1, "ITEM", None, Some(message)).unwrap();

        let gone = delete_item(&conn, 1, 1, "ITEM")
            .unwrap()
            .expect("the message went");
        assert_eq!(gone.thread_id, Some(thread));
        assert_eq!(gone.raw_path.as_deref(), Some("C:/mail/a.eml"));
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = ?1",
                [message],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn a_read_change_for_an_unmapped_item_is_ignored() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        assert_eq!(set_item_read(&conn, 1, 1, "NOPE", true).unwrap(), None);
    }

    #[test]
    fn a_delete_keeps_a_message_mapped_from_another_folder() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        conn.execute(
            "INSERT INTO folders (id, account_id, path) VALUES (2, 1, 'INBOX/other')",
            [],
        )
        .unwrap();
        let (_, message) = testutil::seed_message(&conn, "a@test.dev", "Subject", false);
        record_item(&conn, 1, 1, "A", None, Some(message)).unwrap();
        record_item(&conn, 1, 2, "B", None, Some(message)).unwrap();

        // The item in folder 1 goes, but folder 2 still stands for the mail.
        assert!(delete_item(&conn, 1, 1, "A").unwrap().is_none());
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE id = ?1",
                [message],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 1);

        // Once the local row is in folder 2 too, the last mapping takes it.
        conn.execute("UPDATE messages SET folder_id = 2 WHERE id = ?1", [message])
            .unwrap();
        let gone = delete_item(&conn, 1, 2, "B")
            .unwrap()
            .expect("the message went");
        assert!(gone.thread_id.is_some());
    }

    #[test]
    fn a_dropped_folder_forgets_its_sync_state() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        set_folder(&conn, 1, "A1", 1).unwrap();
        set_folder_state(&conn, 1, 1, "STATE").unwrap();
        drop_folder(&conn, 1, "A1").unwrap();
        assert_eq!(folder_state(&conn, 1, 1).unwrap(), None);
    }

    #[test]
    fn a_folder_under_a_missing_one_forgets_its_sync_state() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        conn.execute(
            "INSERT INTO folders (id, account_id, path, parent_id) VALUES (2, 1, 'INBOX/child', 1)",
            [],
        )
        .unwrap();
        set_folder(&conn, 1, "P1", 1).unwrap();
        set_folder(&conn, 1, "C1", 2).unwrap();
        set_folder_state(&conn, 1, 2, "STATE").unwrap();

        drop_folder(&conn, 1, "P1").unwrap();
        assert!(drop_folders_under_missing(&conn, 1).unwrap().0 >= 1);
        assert_eq!(folder_state(&conn, 1, 2).unwrap(), None);
    }

    #[test]
    fn a_dropped_folder_sends_its_mail_home() {
        let conn = testutil::conn();
        testutil::seed_account(&conn);
        // Two archive folders: one the server drops, one that stays as the
        // home for its mail.
        conn.execute(
            "INSERT INTO folders (id, account_id, path, role) VALUES (2, 1, 'Archive', 'archive'), (3, 1, 'Archive 2', 'archive')",
            [],
        )
        .unwrap();
        let (thread, message) = testutil::seed_message(&conn, "a@test.dev", "Subject", false);
        conn.execute("UPDATE messages SET folder_id = 2 WHERE id = ?1", [message])
            .unwrap();
        set_folder(&conn, 1, "A1", 2).unwrap();

        let moved = drop_folder(&conn, 1, "A1").unwrap();
        assert_eq!(moved, vec![thread]);
        let folder: i64 = conn
            .query_row(
                "SELECT folder_id FROM messages WHERE id = ?1",
                [message],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(folder, 3, "the mail moved to the folder that stays");
        let missing: i64 = conn
            .query_row(
                "SELECT missing_on_server FROM folders WHERE id = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(missing, 1, "the dropped folder is marked, not gone yet");
        assert!(purge_missing(&conn, 1).unwrap() >= 1);
        let dropped: i64 = conn
            .query_row("SELECT COUNT(*) FROM folders WHERE id = 2", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(dropped, 0, "the empty folder is gone");
    }
}
