# Assistant and version mutation provenance

## Design sketch

The Decepticon importer preserves the old seven-file source and writes every
assistant version with its absolute source ordinal. Its receipt proves the
import-time readback. It cannot authenticate later live assistant rows: a
same-database SQL deletion of one assistant and its cascading versions can
leave that receipt intact. Comparing live rows to the import snapshot on every
start would instead reject legitimate assistant API changes.

Two storage shapes were considered:

1. Record an event in each Rust `PgMeta` mutation method. This owns the
   operation name but cannot intercept direct SQL or a forgotten writer. It
   therefore cannot close the observed deletion gap.
2. Install row triggers on `lgs_assistant` and `lgs_assistant_version` in the
   Quantum API PostgreSQL schema. Each transaction names its cause; triggers
   reject an unclassified write and record only the row key and SHA-256 of
   the old/new canonical PostgreSQL JSONB representation atomically.
   A read-only snapshot checks event continuity and current rows. This is the
   selected shape because the database owns every row mutation, including
   foreign-key cascades. The Rust API owns the permitted cause names.

The journal is opt-in and only activates on empty assistant/version tables.
The importer activates it before inserting any source row, labels its own
transaction `migration_import`, and retains the separate exact source receipt.
An existing populated database has no trustworthy preactivation history;
activation must refuse it rather than invent provenance. Normal Quantum
installations without activation retain their current behavior. A new server
connection detects an active journal. A process that was already connected
before activation must be restarted; its unclassified writes fail in the
trigger.
The state row records format version 1; a future change to digest encoding
must use an explicit upgrade path rather than reinterpret old events.

The verifier reads one repeatable-read, read-only PostgreSQL snapshot. It
requires both triggers enabled, classified events, first-event/old-digest and
successive old/new digest continuity per exact row key, and equality of the
latest digest with each live row. Imported ordinals and duplicate visible
version numbers are distinct keys. PostgreSQL 16 has built-in `sha256(bytea)`;
the input is `convert_to(to_jsonb(row)::text, 'UTF8')`. PostgreSQL JSONB
normalizes key order; the digest is a same-server comparison contract, not a
portable serialization format. SHA-256 collisions remain theoretically
possible. The import receipt remains the source-to-import proof; the journal
is a separate import-to-live proof. A launcher that claims current integrity
must require both. A missing journal or an older receipt cannot silently pass
that stronger contract.

The trigger addresses its journal and state tables through the schema of the
mutated assistant table (`TG_TABLE_SCHEMA`), so a caller's `search_path` cannot
redirect the record to a lookalike temporary table. The seal obtains table
locks and checks the live state, journal, and import digest in one transaction.
The live plus anchor verifier checks all three in one read-only snapshot.

This is a diagnostic boundary, not authentication: a database owner can set
the same transaction setting, disable triggers, or alter both rows and journal.
A rollback of the whole database can leave a consistent old pair. Separate
database roles, a durable anchor outside this database, and a tested backup
restore are needed for stronger recovery claims. The journal copies keys and
digests, not assistant content; it still exposes assistant identifiers and
mutation timing, and a predictable row could be guessed against its digest.
Restrict database access to the journal. It grows with every
write. Pruning needs an external checkpoint and is out of this unit. Measure
bytes per event with real PostgreSQL before claiming a storage cost.

## Authenticated mode proposed after the same-credential bypass

Decepticon measured a direct SQL writer using the server's PostgreSQL
credential to set `quantum.assistant_mutation_cause=api_delete`, delete an
assistant, and still pass the classified journal check. The GUC is only a
label; it does not identify the actor. A distinct 32-byte random key, supplied
as `QUANTUM_ASSISTANT_JOURNAL_KEY_HEX` to the API and stopped importer but
stored outside PostgreSQL, activates authenticated mode when the importer
seals a fresh target. Historical unsigned journals are not silently signed.

The import seal derives a domain-separated HMAC-SHA256 seed from the source
digest and signs each complete journal event in event-ID order. The API locks
the state row before a mutation, then signs the new event range in the same
transaction before committing. The row trigger locks the state before
allocating an event ID so concurrent transactions cannot invert committed
event order. The authenticated verifier recomputes the chain in a read-only
snapshot, requires every event signed, and checks the existing source anchor
and live rows. A labelled direct SQL write with only the DB credential is
committed without a valid new MAC and must fail verification. A later API
write cannot absorb the unsigned event: it refuses a state with unsigned rows.
Missing, invalid, or different signing keys roll back authenticated API writes.
The import seal stores a separate keyed proof of the installed key. Each API
write checks that proof before signing its event range, so an accidentally
replaced key cannot append a mixed-key chain. The authenticated verifier also
checks the proof. Authenticated rows created by an earlier experimental
schema without this proof fail closed and require an independently verified
reimport; a replacement key must never silently re-sign them.

The separate `verify_assistant_import_anchor_authenticated` method is the
release-facing contract. The old journal verifier remains a diagnostic and
must not be treated as authenticated provenance. A host operator able to read
the signing key can forge changes. A database owner can roll the entire
database back to an older valid signed prefix; an external durable high-water
mark and a whole-volume restore test are still needed for that threat.
Key loss requires recovery from an independently verified backup. Do not
rotate the key by silently re-signing an existing database.

On a disposable PostgreSQL 16.16 target, the authenticated integration test
sealed an imported assistant/version pair, signed API create and delete,
then used a separate direct SQL session with the same DB credential to set
`api_delete` and delete the imported assistant. The old consistency verifier
passed; the authenticated verifier rejected the unsigned event. The existing
two-case journal suite passed both with and without the test signing key,
covering the opt-in compatibility boundary. This is a DB-credential-only
counterexample; installed key distribution, container restart, whole-volume
rollback and the Decepticon launcher are separate qualification steps.

On a disposable PostgreSQL 16.16 container, synthetic import of 21 assistant
and 43 version events used 16,384 bytes of journal heap and 81,920 bytes of
total journal relation storage (including indexes). After 1,000 additional
synthetic updates to one assistant, 1,064 events used 163,840 heap bytes and
352,256 total bytes. The incremental total was 270,336 bytes, about 270 bytes
per event for this small JSONB workload. These are allocated relation sizes,
not a production workload or WAL/backup measurement. Full rows were not
copied into the journal. No pruning or retention limit is implemented.

## Proof required before integration

- Fresh empty target: 21 assistant and 43 version import rows, including
  duplicate version numbers and absolute ordinals, match source and journal.
- API create, patch, set-latest, delete, and default activation preserve
  journal continuity and pass live verification across a PostgreSQL restart.
- JSONB key reordering produces the same digest; changed content or ordinal
  produces a different digest in the measured PostgreSQL build.
- Unlabelled SQL deletion fails atomically; disabled/missing trigger, altered
  event, missing live row, and wrong ordinal fail live verification.
- A populated historical target refuses activation without changing rows;
  ordinary installations with the journal off retain existing API behavior.
- Separate source receipt verification still checks the original seven files;
  journal success alone is never reported as source or backup recovery proof.

## Measured local evidence

On a task-owned PostgreSQL 16.16 container, built-in `sha256(bytea)` was
present. The focused Rust integration test passed 2/2 with a real connection:
one test covered imported duplicate visible versions at absolute ordinals
0, 5, and 21, seal/readback, API create/update/set-latest/delete, default
activation, unclassified SQL delete refusal, trigger-disabled live-row loss
refusal, a temporary `search_path` lookalike, and reconnect. The other test
refused activation on a populated historical target while retaining its
existing assistant. A SQL probe independently showed an unclassified INSERT
failing and a labelled two-row import advancing the state count to two.

On a separate disposable PostgreSQL 17 container, the focused journal test
passed after a real server restart and again after a `pg_dump`/`pg_restore`
of its isolated schema; the normal integration suite passed 2/2. This is a
logical schema restore, not a whole-volume recovery or installed product
restart. At the earlier head `7fe2dcb`, the hosted Rust workspace, SDK,
and both cargo-deny checks all passed. `python3 tools/budgets.py fmt` passed
with `quantum-agent-api` at 21,407/21,407; the measured 28-line API budget
increase was for the optional durability test. `git diff --check` passed.

This is framework-only evidence. The Decepticon migration helper does not yet
enable this journal, label its import, seal it against the seven-file receipt,
or call the live verifier on startup. Decepticon #2099 remains blocked. A
successful journal check cannot by itself prove the source files, backup
restore, or a model-backed Decepticon session.
