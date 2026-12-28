# Opt-in PostgreSQL Store mutation journal

Decepticon's v2 Item importer can prove that it copied an Item, but a later
`verify` must also allow a user to change or delete that Item through Quantum
Store. The source receipt alone cannot distinguish that change from loss of a
live PostgreSQL row. This document describes the first, Store-only framework
unit. Assistant, cron, vector, and whole-volume recovery need separate work.

`PostgresStore::setup` installs the journal table and trigger function. It
does not attach the trigger. Call `enable_mutation_journal` on an empty Store
before importing data. The call holds an exclusive Store table lock while it
checks that no Item, vector table, or prior journal event exists, then attaches
the trigger in the same transaction. A second call is idempotent. Existing
nonempty Stores are refused instead of inventing a missing history. On a normal
installation without the trigger, the Store keeps its previous single-write
and TTL paths. `setup` detects an existing trigger when a process reconnects.
An already enabled Store checks that trigger again before a closed connection
is reopened, and refuses a write if it disappeared.
An instance that ran `setup` before another instance activated the journal
still has its old fast-path setting. Once the trigger is active, that stale
instance's unlabelled API or TTL write fails in the database transaction.
Restart all Store instances after activation to make their API writes usable.

The trigger writes the complete old and new Store rows in the transaction
that changes the Item. It records a deletion as a tombstone. Timestamps are
stored as UTC epoch microseconds, so sessions with different PostgreSQL time
zones compare the same instant. Quantum Store batches label changes
`api_batch`; the TTL sweeper labels deletions `ttl_sweep`. A migration helper
must set `SET LOCAL quantum.store_mutation_cause = 'migration_import'` inside
its own Item insert transaction. A direct SQL write without a cause is
`unclassified`.
The trigger refuses an unclassified write before it commits. Verification
also rejects an unclassified event already present in a journal.

Call `verify_mutation_journal` while the Store is stopped. It reads one
repeatable PostgreSQL snapshot. It fails if the trigger is disabled, an event
has an `unclassified` cause, an event's old row does not match the prior new
row, or the latest event for a key differs from the live Store row. A normal
API update, delete, TTL refresh, or TTL sweep keeps that check valid after a
new Store connection. A failed transaction leaves neither a live row nor a
journal event.

The cause setting is a diagnostic boundary, not an authorization token. Any
role that can write to PostgreSQL can set the same custom setting. The same
role can also alter the journal or disable its trigger. The verifier detects
some such changes, but cannot prove an event's actor. It cannot detect a
consistent rollback or loss of the entire database, including its journal.
An external, durable checkpoint and an independently tested backup restore
are required for that case. A PostgreSQL transaction does not prove physical
durability when the server has `fsync=off`, and no host power-cut test has been
run. The journal copies Item values and has no
automatic pruning, so enabling it adds write and storage cost. Do not enable
it for an indexed or vector Store. The old and new values remain in the same
database and need the same access controls as `store`. Keep source archives
and migration receipts
until the larger recovery path is qualified.

## Verification

The source was tested against the local `postgres:16` image
`sha256:8c56a5f8982cf54400049fdfa1887ac6c3894f9a3c2e1c96646a69a7b9751084`
in test-owned databases. The focused tests used the shared build slot and
passed separately, one of one each. The first covered import, API put,
refresh and delete, TTL sweep, explicit transaction rollback, client
disconnect during a transaction, a removed final event, and an unclassified
SQL write. It checked that a removed event fails verification and that
restoring the event passes. The second refused journal activation when an
untracked Item or vector table existed, without changing the Item.
The first test also kept a Store instance that completed `setup` before
activation: its API put and TTL sweep both failed without adding live rows or
journal events; the active instance's sweep then succeeded.

The final source also refused a Store write after the test disabled the
journal trigger and forced a connection redial. The target retained zero
Store rows.

A separate database used a disposable named volume. The test inserted a
`retained` Item through Quantum Store and verified the journal. PostgreSQL
was stopped and restarted. Docker changed its loopback port from 32823 to
32824 on the first measured run and 32825 to 32826 on the final source. Both
before and after the final restart, SQL returned one Store row, eight
journal events, and value `after-restart`. A fresh Rust Store connection ran
`verify_mutation_journal` and read the same Item; the focused test passed one
of one. The test-owned named volume and containers were removed after the
compact receipt was retained.

The full crate library command reported 16 passing tests. Seven PostgreSQL
tests use an environment-variable skip path when no database URI is set;
the separate focused runs above supplied real PostgreSQL to four of them.
Default package Clippy completed with warnings. `-D warnings` did not pass:
the dependency already has type-complexity warnings and this package has
unchanged warnings in `saver.rs` and the existing pipeline code. The Rust
source compiled in the focused PostgreSQL runs. A passing library test does
not qualify an installed Decepticon launcher or its v3 release.
