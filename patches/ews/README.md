# ews

`crates/ews` is the Exchange Web Services types crate `ews` 0.2.0 from
crates.io, vendored and patched because the app needs fields and operations
that release does not model.

- Upstream: <https://github.com/thunderbird/ews-rs>, version 0.2.0.
- License: Mozilla Public License 2.0, kept in
  [`LICENSES/MPL-2.0.txt`](../../LICENSES/MPL-2.0.txt); the upstream release
  ships no license file.
- Used by `crates/flectar-mail-core` through the path patch in the workspace
  `Cargo.toml` (`[patch.crates-io] ews = { path = "crates/ews" }`, with
  `ews = "0.2"` in the core manifest).
- `crates/ews` is excluded from the workspace members, so the workspace-wide
  `fmt`, `clippy` and `test` steps do not select it: `.github/workflows/quality.yml`
  names it separately with `--manifest-path`.

## Patch inventory

Compared with the 0.2.0 source, ignoring the CRLF checkout:

```text
diff -ru --strip-trailing-cr <ews-0.2.0>/src crates/ews/src
```

| File | Change |
| --- | --- |
| `src/types.rs` | +2: declares `send_item` and `get_user_photo`. |
| `src/types/common.rs` | +80 -6: `ReferenceItemId`; the calendar fields of `Message` (`uid`, `start`, `end`, `is_all_day_event`, `location`, `organizer`, `required_attendees`, `optional_attendees`, `is_meeting`, `is_cancelled`, `legacy_free_busy_status`, `my_response_type`, `recurrence_id`); the meeting answer items (`AcceptItem`, `TentativeItem`, `DeclineItem`) back in `RealItem`, whose `inner_message`/`into_inner_message` return an `Option` again; `ResponseCode` exported. |
| `src/types/update_item.rs` | +30: the `SuppressReadReceipts` attribute of `UpdateItem`, with its serialization test. |
| `src/types/create_item.rs` | +26: a serialization test for `AcceptItem`. |
| `src/types/send_item.rs` | Added: the `SendItem` operation and its tests. |
| `src/types/get_user_photo.rs` | Added: the `GetUserPhoto` operation. |

No other source file differs. The upstream 0.2.0 already has what earlier
patches added: an optional `MarkAsJunk` `MovedItemId`, `FolderShape`
additional properties, and the `response` module.

## Verification

```text
cargo test --manifest-path crates/ews/Cargo.toml
cargo clippy --manifest-path crates/ews/Cargo.toml --all-targets -- -D warnings
cargo fmt --manifest-path crates/ews/Cargo.toml -- --check
```

Use `--manifest-path`: with the patched crate at another version than the
registry one, `cargo test -p ews` can select the registry copy instead.

## Updating

1. Replace `crates/ews` with the new upstream release.
2. Re-apply the patches above, keeping their tests.
3. Diff against the new source, update this inventory and
   `THIRD_PARTY_NOTICES.md`, raise `ews = "..."` in
   `crates/flectar-mail-core/Cargo.toml` if the major/minor changed, and run
   the verification commands.

## Removal

The patch can go once the upstream release models these fields and operations:
delete `crates/ews`, its `[patch.crates-io]` entry, this file, the
`THIRD_PARTY_NOTICES.md` section, and the `ews` steps in `quality.yml`.
