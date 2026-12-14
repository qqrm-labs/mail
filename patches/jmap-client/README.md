# A proxy, TLS settings, uncompressed responses and null removals for jmap-client

Better Mail sends its JMAP requests through its own HTTP client, which goes
through the proxy chosen in Settings (Mail #250). jmap-client builds a new
HTTP client for every request it sends itself and has no way to give them a
proxy. Better Mail relies on it for two requests, the session request when
an account connects and the event source that pushes new mail, so both would
connect straight to the server, past the proxy.

Those HTTP clients also check certificates with reqwest's own verifier, while
every other connection of the app checks them as mail connections do
(`net::tls` in the core). On Android only the app's checks work, so JMAP
servers would be unreachable there.

They would also ask for compressed responses. The core's Gmail API client
turns on reqwest's gzip feature, and Cargo turns a feature on for every crate
that uses the same reqwest, so each HTTP client the crate builds would ask for
gzip and unpack what comes. The crate reads responses whole with no size
limit, and a small compressed response can unpack into a far larger one.

To take a keyword or a mailbox off an Email, the crate's `Email/set` patch
sets `keywords/<keyword>` or `mailboxIds/<id>` to false. RFC 8620 removes a
key with null, and RFC 8621 allows only true as their value, so Cyrus, and
with it Fastmail, refuses the whole update as `invalidProperties`. Marking a
message unread, unstarring it, taking a label off, and filing sent mail in
Sent would all fail there. The fix was proposed upstream in
stalwartlabs/jmap-client#18, which was closed unmerged, and 0.4.5 still sends
false.

## Sources and adaptation

`crates/jmap-client` is the published 0.4.5 archive, revision
`60874d8636ad35829304aae75b10b2a9f1daaeac`, plus one patch, which is ours.
(0.4.2 was the base before; the patch was merged onto 0.4.5 three-way, and
the series, four patches then, is one file now.) `0001-better-mail.patch`
carries four changes:

- the proxy: `ClientBuilder::proxy`, kept in the `Client` and given to every
  HTTP client the crate builds (the session request, `send`,
  `refresh_session`, blob upload and download, and the event source);
- `ClientBuilder::tls_config`, the same way, for a rustls configuration
  reqwest then uses as it is when the crate is built with rustls;
- no compression: every HTTP client takes responses as the server sends
  them, with reqwest's `no_gzip`, which works whether the gzip feature is on
  or not;
- null removals: `Email/set` sends null for a keyword or mailbox the update
  removes, and true, as before, for one it adds.

Without the first three, the requests are built as upstream does. All four
are still needed on 0.4.5.

The standalone lockfile is omitted, and the application lockfiles resolve the
patched crate.

## Verification and removal

```sh
python3 scripts/verify-jmap-client.py
```

The verifier downloads the checksum-pinned archive, checks its revision,
applies the patches in order, and compares every file with the vendored
crate. It also checks that the root, Android and OpenHarmony workspaces patch
the crate and that their lockfiles resolve it locally.

When a jmap-client release lets callers choose the proxy, the TLS
configuration and whether responses come compressed, and removes keywords and
mailboxes with null, remove the vendored crate, this directory, the three manifest
patches, the root workspace exclusion, the `.gitignore` and `.gitattributes`
entries, the verifier, its CI step, and its paragraph in
`THIRD_PARTY_NOTICES.md`. Then update the three lockfiles and
`packaging/flatpak/cargo-sources.json`.
