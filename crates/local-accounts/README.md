# `lasper-local-accounts`

`lasper-local-accounts` is a small `no_std` parser for Unix `/etc/passwd` (`passwd_entries`, `PasswdEntry`) and `/etc/group` (`group_entries`, `GroupEntry`) byte slices. It validates numeric UIDs/GIDs, rejects control characters, and reports 1-based line numbers (`InvalidRecord`) without performing file I/O, NSS lookups, or credential changes.

`lasper-guest-runtime` uses this crate to prepare commands and attached account shells. See [Guest Runtime Reference](../../docs/runtime.md#commands-and-attached-shells) for guest account resolution rules and file size limits.
