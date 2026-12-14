-- Photos of senders fetched from their mail server, such as Exchange user
-- photos, kept so a mailbox view does not ask for the same picture again.
-- `bytes` is NULL for an address the server has no photo of, which is
-- remembered for a shorter time. `fetched_at` is Unix milliseconds.
CREATE TABLE sender_photos (
  address TEXT PRIMARY KEY COLLATE NOCASE,
  account_id INTEGER NOT NULL,
  bytes BLOB,
  fetched_at INTEGER NOT NULL
) WITHOUT ROWID;
