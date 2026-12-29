# Authenticated PostgreSQL Store journal

The optional Store row journal records every Item INSERT, UPDATE, and DELETE in
the same transaction as the row. Its `cause` setting labels a write, but a
direct SQL writer with the server's database credential can set that label.
The ordinary `verify_mutation_journal` checks continuity and live rows; it is
diagnostic, not an authenticated provenance check.

For a fresh, non-vector import, the consumer first activates the journal on an
empty target and imports Item rows with `migration_import` as the transaction
cause. After independently checking its source receipt, the consumer supplies
that receipt's 32-byte SHA-256 digest to
`seal_mutation_journal_authenticated`. It also provisions a distinct 32-byte
random key as `QUANTUM_STORE_JOURNAL_KEY_HEX` to the importer and every Store
server process. The key stays outside PostgreSQL and must survive restarts.
The seal refuses an already sealed journal, a non-import event, a missing
trigger, vector rows, incomplete event count, or a journal that differs from
live Store rows. Historical journals with API writes cannot be retroactively
certified by this method.

The seal binds the source digest and installed key to an HMAC-SHA256 chain over
each complete journal event. Event IDs, keys, action, cause, old and new JSONB
rows, and a timezone-independent microsecond timestamp are authenticated.
The row trigger locks the state before allocating an event ID. A normal API
batch or TTL sweep locks that state, checks for previous unsigned writes and a
matching key, and signs its own events before commit. A failed check rolls the
mutation back. Concurrent Store batches serialize at this lock. The event
chain is streamed during sealing and verification to bound client memory.

The release-facing check is `verify_mutation_journal_authenticated`, passed the
independently verified source receipt digest in a stopped-runtime snapshot. It
checks live rows and the signed chain in one repeatable-read transaction.
The unsigned verifier must never be reported as equivalent. The consumer must
reject a missing, invalid, or changed key; key loss requires an independently
verified recovery, not silent re-signing. A full-database rollback to an older
valid signed state remains undetectable without an external durable anchor.
A host that can read the key can forge a chain. The journal copies full Item
rows, so PostgreSQL access, backup, and retention policies must protect those
rows. Pruning requires a separately authenticated checkpoint format.

`tools/check.sh --services` provisions a separate `lgstoreauth` database and
sets `LG_STORE_AUTH_PG_URI`, so CI runs this test against PostgreSQL instead of
silently skipping it. Manual `tools/check.sh --only test` runs must supply that
URI alongside the existing service URIs.

The framework's disposable PostgreSQL test covers a nonempty import, API
put/update and mixed batch, concurrent batches, TTL sweep, reconnect, two
server timezones, wrong-key rejection, and a same-credential direct SQL cause
spoof. The ordinary check accepts that spoof, while the authenticated check
rejects it and subsequent API writes roll back. Decepticon source receipt
binding, installed key distribution, whole-volume restore, and real OSS
installation remain separate integration gates.
