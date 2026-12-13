# ews

`crates/ews` is the Exchange Web Services types crate `ews` 0.1.2 from
crates.io, vendored and patched because the app needs fields and operations
that release does not model.

- Upstream: <https://github.com/thunderbird/ews-rs>, version 0.1.2.
- License: Mozilla Public License 2.0, kept in
  [`LICENSES/MPL-2.0.txt`](../../LICENSES/MPL-2.0.txt); the upstream release
  ships no license file.
- Used by `crates/flectar-mail-core` through the path patch in the workspace
  `Cargo.toml` (`[patch.crates-io] ews = { path = "crates/ews" }`).
- `crates/ews` is excluded from the workspace members, so the workspace-wide
  `fmt`, `clippy` and `test` steps do not select it: `.github/workflows/quality.yml`
  names it separately.

## Patch inventory

Compared with the 0.1.2 source, ignoring the CRLF checkout
(`diff -u --strip-trailing-cr`):

| File | Change |
| --- | --- |
| `src/types.rs` | +2: declares `send_item` and `get_user_photo`. |
| `src/types/common.rs` | +86 -7: `FolderShape.additional_properties`, `ReferenceItemId`, and the calendar fields of `Message` (`uid`, `start`, `end`, `is_all_day_event`, `location`, `organizer`, `required_attendees`, `optional_attendees`, `is_meeting`, `is_cancelled`, `legacy_free_busy_status`, `my_response_type`, `recurrence_id`). |
| `src/types/update_item.rs` | +28: the `SuppressReadReceipts` attribute of `UpdateItem`, with its serialization test. |
| `src/types/mark_as_junk.rs` | +27 -3: `MovedItemId` is optional, since a server may omit it on success, with a test for the omitted case. |
| `src/types/create_item.rs` | +26: a serialization test for `AcceptItem`. |
| `src/types/send_item.rs` | Added: the `SendItem` operation and its tests. |
| `src/types/get_user_photo.rs` | Added: the `GetUserPhoto` operation. |

No other source file differs, and `Cargo.toml` and `README.md` are the upstream
ones.

## Verification

```text
cargo test -p ews --locked
cargo clippy -p ews --all-targets --locked -- -D warnings
cargo fmt --manifest-path crates/ews/Cargo.toml -- --check
```

The inventory can be checked against any cached copy of the 0.1.2 source:

```text
diff -ru --strip-trailing-cr <registry>/ews-0.1.2/src crates/ews/src
```

## Updating

1. Replace `crates/ews` with the new upstream release.
2. Re-apply the patches above, keeping their tests.
3. Diff against the new source, update the inventory and
   `THIRD_PARTY_NOTICES.md`, and run the verification commands.

## Removal

The patch can go once the upstream release models these fields and operations:
delete `crates/ews`, its `[patch.crates-io]` entry, this file, the
`THIRD_PARTY_NOTICES.md` section, and the `ews` steps in `quality.yml`.
