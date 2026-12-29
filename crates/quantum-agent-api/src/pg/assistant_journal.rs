//! Opt-in assistant/version provenance. Source receipts remain application-owned.

use super::PgMeta;
use crate::meta::{DbError, DbResult};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

const AUTH_KEY_ENV: &str = "QUANTUM_ASSISTANT_JOURNAL_KEY_HEX";
const AUTH_DOMAIN: &[u8] = b"quantum-assistant-journal-v1";

const SCHEMA: &str = include_str!("assistant_journal.sql");
const LIVE_IMPORT_DIGEST: &str = "WITH rows AS (
    SELECT 'assistant'::text AS kind, assistant_id, NULL::integer AS version, NULL::bigint AS ordinal,
        sha256(convert_to(to_jsonb(a)::text, 'UTF8')) AS digest FROM lgs_assistant a
    UNION ALL
    SELECT 'version', assistant_id, version, ordinal,
        sha256(convert_to(to_jsonb(v)::text, 'UTF8')) FROM lgs_assistant_version v
) SELECT sha256(convert_to(coalesce(string_agg(encode(digest, 'hex'), ''
    ORDER BY kind, assistant_id, version, ordinal), ''), 'UTF8')) FROM rows";
const JOURNAL_IMPORT_DIGEST: &str = "WITH imported AS (
    SELECT DISTINCT ON (kind, assistant_id, version, ordinal)
        kind, assistant_id, version, ordinal, new_digest AS digest
    FROM lgs_assistant_mutation_journal WHERE cause = 'migration_import'
    ORDER BY kind, assistant_id, version, ordinal, event_id DESC
) SELECT sha256(convert_to(coalesce(string_agg(encode(digest, 'hex'), ''
    ORDER BY kind, assistant_id, version, ordinal), ''), 'UTF8')) FROM imported";

pub(super) async fn label(tx: &deadpool_postgres::Transaction<'_>, cause: &str) -> DbResult<()> {
    if !matches!(
        cause,
        "api_create" | "api_update" | "api_set_latest" | "api_delete" | "api_activation"
    ) {
        return Err(DbError::new("unknown assistant mutation cause", false));
    }
    let exists: bool = tx
        .query_one(
            "SELECT to_regclass('lgs_assistant_mutation_state') IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    if exists {
        // Hold this row through commit. The trigger takes the same lock before
        // allocating event IDs, so an API batch cannot sign a foreign write.
        let state = tx
            .query_one(
                "SELECT event_count, (to_jsonb(s)->>'auth_format')::integer,
                    (to_jsonb(s)->>'auth_event_count')::bigint FROM lgs_assistant_mutation_state s
             WHERE id = 1 AND format_version = 1 FOR UPDATE",
                &[],
            )
            .await?;
        let event_count: i64 = state.get(0);
        let format: Option<i32> = state.get(1);
        let signed: Option<i64> = state.get(2);
        if format == Some(1) && signed != Some(event_count) {
            return Err(DbError::new(
                "assistant journal has unsigned mutations",
                false,
            ));
        }
    }
    tx.query_one(
        "SELECT set_config('quantum.assistant_mutation_cause', $1, true)",
        &[&cause],
    )
    .await?;
    Ok(())
}

fn signing_key() -> DbResult<Option<[u8; 32]>> {
    let raw = match std::env::var(AUTH_KEY_ENV) {
        Ok(raw) => raw,
        Err(std::env::VarError::NotPresent) => return Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(DbError::new(
                "assistant journal signing key is invalid",
                false,
            ));
        }
    };
    if raw.len() != 64 {
        return Err(DbError::new(
            "assistant journal signing key is invalid",
            false,
        ));
    }
    let mut key = [0_u8; 32];
    for (index, slot) in key.iter_mut().enumerate() {
        let pair = &raw.as_bytes()[index * 2..index * 2 + 2];
        let digit = |b: u8| -> Option<u8> {
            match b {
                b'0'..=b'9' => Some(b - b'0'),
                b'a'..=b'f' => Some(b - b'a' + 10),
                b'A'..=b'F' => Some(b - b'A' + 10),
                _ => None,
            }
        };
        *slot = (digit(pair[0]).zip(digit(pair[1])))
            .map(|(hi, lo)| (hi << 4) | lo)
            .ok_or_else(|| DbError::new("assistant journal signing key is invalid", false))?;
    }
    Ok(Some(key))
}

fn mac(key: &[u8; 32], previous: &[u8], payload: &[u8]) -> [u8; 32] {
    let mut hmac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("32-byte HMAC key");
    hmac.update(AUTH_DOMAIN);
    hmac.update(previous);
    hmac.update(payload);
    hmac.finalize().into_bytes().into()
}

fn key_matches_import(key: &[u8; 32], source: &str, expected: &[u8]) -> bool {
    let mut verifier = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("32-byte HMAC key");
    verifier.update(AUTH_DOMAIN);
    verifier.update(&[0_u8; 32]);
    verifier.update(source.as_bytes());
    verifier.verify_slice(expected).is_ok()
}

async fn event_chain(
    tx: &deadpool_postgres::Transaction<'_>,
    key: &[u8; 32],
    previous: &[u8],
    after_id: i64,
) -> DbResult<(i64, i64, [u8; 32])> {
    let rows = tx
        .query(
            "SELECT event_id, sha256(convert_to(to_jsonb(j)::text, 'UTF8'))
         FROM lgs_assistant_mutation_journal j WHERE event_id > $1 ORDER BY event_id",
            &[&after_id],
        )
        .await?;
    let mut head = [0_u8; 32];
    if previous.len() != 32 {
        return Err(DbError::new(
            "assistant journal signature state is invalid",
            false,
        ));
    }
    head.copy_from_slice(previous);
    let mut last = after_id;
    for row in &rows {
        last = row.get(0);
        let digest: Vec<u8> = row.get(1);
        head = mac(key, &head, &digest);
    }
    let count = i64::try_from(rows.len())
        .map_err(|_| DbError::new("assistant journal is too large", false))?;
    Ok((count, last, head))
}

/// Sign only this API transaction's rows before commit. A missing key causes
/// the entire write to roll back on targets that enabled authenticated mode.
pub(super) async fn sign(tx: &deadpool_postgres::Transaction<'_>) -> DbResult<()> {
    let exists: bool = tx
        .query_one(
            "SELECT to_regclass('lgs_assistant_mutation_state') IS NOT NULL",
            &[],
        )
        .await?
        .get(0);
    if !exists {
        return Ok(());
    }
    let format: Option<i32> = tx
        .query_one(
            "SELECT (to_jsonb(s)->>'auth_format')::integer FROM lgs_assistant_mutation_state s
         WHERE id=1 AND format_version=1 FOR UPDATE",
            &[],
        )
        .await?
        .get(0);
    if format != Some(1) {
        return Ok(());
    }
    let row = tx
        .query_one(
            "SELECT event_count, auth_event_count, auth_last_event_id, auth_mac,
                import_source_sha256, auth_key_mac
         FROM lgs_assistant_mutation_state WHERE id = 1 AND format_version = 1",
            &[],
        )
        .await?;
    let key = signing_key()?
        .ok_or_else(|| DbError::new("assistant journal signing key is missing", false))?;
    let total: i64 = row.get(0);
    let signed: i64 = row
        .get::<_, Option<i64>>(1)
        .ok_or_else(|| DbError::new("assistant journal signature state is missing", false))?;
    let last: i64 = row
        .get::<_, Option<i64>>(2)
        .ok_or_else(|| DbError::new("assistant journal signature state is missing", false))?;
    let head: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(3)
        .ok_or_else(|| DbError::new("assistant journal signature state is missing", false))?;
    let source: String = row
        .get::<_, Option<String>>(4)
        .ok_or_else(|| DbError::new("assistant journal import source is missing", false))?;
    let proof: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(5)
        .ok_or_else(|| DbError::new("assistant journal key binding is missing", false))?;
    if !key_matches_import(&key, &source, &proof) {
        return Err(DbError::new(
            "assistant journal signing key does not match the import",
            false,
        ));
    }
    let (count, new_last, new_head) = event_chain(tx, &key, &head, last).await?;
    if signed.checked_add(count) != Some(total) {
        return Err(DbError::new(
            "assistant journal has unsigned mutations",
            false,
        ));
    }
    if count != 0 {
        tx.execute(
            "UPDATE lgs_assistant_mutation_state SET auth_event_count=$1, auth_last_event_id=$2, auth_mac=$3
             WHERE id=1 AND format_version=1", &[&total, &new_last, &new_head.as_slice()],
        ).await?;
    }
    Ok(())
}

impl PgMeta {
    /// Enable classification before the first assistant/version write. Existing data cannot
    /// acquire a trustworthy history retroactively; the original database is left untouched.
    pub async fn enable_assistant_mutation_journal(&self) -> DbResult<()> {
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute(
            "LOCK TABLE lgs_assistant, lgs_assistant_version IN ACCESS EXCLUSIVE MODE",
        )
        .await?;
        tx.batch_execute(SCHEMA).await?;
        // #61 targets may already have an unsigned journal. Add nullable
        // fields without inventing a signature for their historical rows.
        tx.batch_execute(
            "ALTER TABLE lgs_assistant_mutation_state
               ADD COLUMN IF NOT EXISTS auth_format INTEGER,
               ADD COLUMN IF NOT EXISTS auth_event_count BIGINT,
               ADD COLUMN IF NOT EXISTS auth_last_event_id BIGINT,
               ADD COLUMN IF NOT EXISTS auth_mac BYTEA,
               ADD COLUMN IF NOT EXISTS auth_key_mac BYTEA",
        )
        .await?;
        let active: i64 = tx.query_one(
            "SELECT count(*) FROM pg_trigger WHERE tgenabled = 'O' AND
             ((tgrelid = 'lgs_assistant'::regclass AND tgname = 'lgs_assistant_mutation_row') OR
              (tgrelid = 'lgs_assistant_version'::regclass AND tgname = 'lgs_assistant_version_mutation_row'))",
            &[],
        ).await?.get(0);
        if active == 2 {
            tx.commit().await?;
            return Ok(());
        }
        if active != 0 {
            tx.rollback().await?;
            return Err(DbError::new(
                "assistant mutation journal has a missing trigger",
                false,
            ));
        }
        let rows: i64 = tx.query_one(
            "SELECT (SELECT count(*) FROM lgs_assistant) + (SELECT count(*) FROM lgs_assistant_version)
                + (SELECT count(*) FROM lgs_assistant_mutation_journal) + (SELECT count(*) FROM lgs_assistant_mutation_state)",
            &[],
        ).await?.get(0);
        if rows != 0 {
            tx.rollback().await?;
            return Err(DbError::new(
                "assistant mutation journal requires an empty target",
                false,
            ));
        }
        tx.execute(
            "INSERT INTO lgs_assistant_mutation_state (id, format_version, event_count) VALUES (1, 1, 0)",
            &[],
        )
        .await?;
        tx.batch_execute(
            "CREATE TRIGGER lgs_assistant_mutation_row AFTER INSERT OR UPDATE OR DELETE ON lgs_assistant
                 FOR EACH ROW EXECUTE FUNCTION lgs_record_assistant_mutation();
             CREATE TRIGGER lgs_assistant_version_mutation_row AFTER INSERT OR UPDATE OR DELETE ON lgs_assistant_version
                 FOR EACH ROW EXECUTE FUNCTION lgs_record_assistant_mutation();",
        ).await?;
        tx.commit().await?;
        Ok(())
    }

    /// Check classified history and live rows in one read-only snapshot. This does not
    /// authenticate an actor with direct database privileges or detect whole-volume rollback.
    pub async fn verify_assistant_mutation_journal(&self) -> DbResult<()> {
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await?;
        self.verify_assistant_mutation_journal_in_tx(&tx).await?;
        tx.commit().await?;
        Ok(())
    }

    async fn verify_assistant_mutation_journal_in_tx(
        &self,
        tx: &deadpool_postgres::Transaction<'_>,
    ) -> DbResult<()> {
        let active: i64 = tx.query_one(
            "SELECT count(*) FROM pg_trigger WHERE tgenabled = 'O' AND
             ((tgrelid = 'lgs_assistant'::regclass AND tgname = 'lgs_assistant_mutation_row') OR
              (tgrelid = 'lgs_assistant_version'::regclass AND tgname = 'lgs_assistant_version_mutation_row'))",
            &[],
        ).await?.get(0);
        if active != 2 {
            return Err(DbError::new(
                "assistant mutation journal is not fully enabled",
                false,
            ));
        }
        let (recorded, actual): (i64, i64) =
            {
                let row = tx.query_one(
                "SELECT s.event_count, (SELECT count(*) FROM lgs_assistant_mutation_journal)
                 FROM lgs_assistant_mutation_state s WHERE s.id = 1 AND s.format_version = 1", &[],
            ).await?;
                (row.get(0), row.get(1))
            };
        if recorded != actual {
            return Err(DbError::new(
                "assistant mutation journal event count differs",
                false,
            ));
        }
        let broken: i64 = tx.query_one(
            "WITH history AS (
                SELECT old_digest, new_digest,
                    lag(new_digest) OVER (PARTITION BY kind, assistant_id, version, ordinal ORDER BY event_id) AS previous,
                    row_number() OVER (PARTITION BY kind, assistant_id, version, ordinal ORDER BY event_id) AS position
                FROM lgs_assistant_mutation_journal
             ) SELECT count(*) FROM history WHERE (position = 1 AND old_digest IS NOT NULL)
                OR (position > 1 AND old_digest IS DISTINCT FROM previous)", &[],
        ).await?.get(0);
        if broken != 0 {
            return Err(DbError::new(
                "assistant mutation journal history is discontinuous",
                false,
            ));
        }
        let mismatch: i64 = tx
            .query_one(
                "WITH live AS (
                SELECT 'assistant'::text AS kind, assistant_id, NULL::integer AS version,
                    NULL::bigint AS ordinal, sha256(convert_to(to_jsonb(a)::text, 'UTF8')) AS digest
                FROM lgs_assistant a
                UNION ALL
                SELECT 'version', assistant_id, version, ordinal,
                    sha256(convert_to(to_jsonb(v)::text, 'UTF8'))
                FROM lgs_assistant_version v
             ), latest AS (
                SELECT DISTINCT ON (kind, assistant_id, version, ordinal)
                    kind, assistant_id, version, ordinal, new_digest
                FROM lgs_assistant_mutation_journal
                ORDER BY kind, assistant_id, version, ordinal, event_id DESC
             )
             SELECT count(*) FROM latest j FULL JOIN live l
                ON j.kind = l.kind AND j.assistant_id = l.assistant_id
                AND j.version IS NOT DISTINCT FROM l.version
                AND j.ordinal IS NOT DISTINCT FROM l.ordinal
             WHERE j.new_digest IS DISTINCT FROM l.digest",
                &[],
            )
            .await?
            .get(0);
        if mismatch != 0 {
            return Err(DbError::new(
                "live assistants differ from mutation journal",
                false,
            ));
        }
        Ok(())
    }

    /// Seal a stopped import after the importer independently checked every source row and
    /// absolute ordinal. The source digest is supplied by that importer, not inferred here.
    pub async fn seal_assistant_import(&self, source_sha256: &str) -> DbResult<()> {
        if source_sha256.len() != 64 || !source_sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(DbError::new(
                "assistant import source digest must be SHA-256 hex",
                false,
            ));
        }
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .await?;
        tx.batch_execute(
            "LOCK TABLE lgs_assistant, lgs_assistant_version IN SHARE ROW EXCLUSIVE MODE",
        )
        .await?;
        tx.batch_execute(
            "LOCK TABLE lgs_assistant_mutation_journal, lgs_assistant_mutation_state IN SHARE ROW EXCLUSIVE MODE",
        ).await?;
        self.verify_assistant_mutation_journal_in_tx(&tx).await?;
        let state = tx.query_one(
            "SELECT event_count, import_digest FROM lgs_assistant_mutation_state WHERE id = 1 AND format_version = 1 FOR UPDATE", &[],
        ).await?;
        let events: i64 = state.get(0);
        let prior: Option<Vec<u8>> = state.get(1);
        if prior.is_some() || events == 0 {
            return Err(DbError::new(
                "assistant import baseline is already sealed or empty",
                false,
            ));
        }
        let bad: i64 = tx.query_one(
            "SELECT count(*) FROM lgs_assistant_mutation_journal
             WHERE cause <> 'migration_import' OR action <> 'INSERT' OR old_digest IS NOT NULL OR new_digest IS NULL", &[],
        ).await?.get(0);
        let live_count: i64 = tx.query_one(
            "SELECT (SELECT count(*) FROM lgs_assistant) + (SELECT count(*) FROM lgs_assistant_version)", &[],
        ).await?.get(0);
        let journal_count: i64 = tx
            .query_one("SELECT count(*) FROM lgs_assistant_mutation_journal", &[])
            .await?
            .get(0);
        let live_digest: Vec<u8> = tx.query_one(LIVE_IMPORT_DIGEST, &[]).await?.get(0);
        let journal_digest: Vec<u8> = tx.query_one(JOURNAL_IMPORT_DIGEST, &[]).await?.get(0);
        if bad != 0
            || events != journal_count
            || live_count != events
            || live_digest != journal_digest
        {
            return Err(DbError::new(
                "assistant import baseline differs from classified live rows",
                false,
            ));
        }
        tx.execute(
            "UPDATE lgs_assistant_mutation_state SET import_source_sha256 = $1,
                 import_digest = $2, import_event_count = $3 WHERE id = 1 AND format_version = 1",
            &[&source_sha256.to_ascii_lowercase(), &live_digest, &events],
        )
        .await?;
        if let Some(key) = signing_key()? {
            let seed = mac(
                &key,
                &[0_u8; 32],
                source_sha256.to_ascii_lowercase().as_bytes(),
            );
            let (count, last, head) = event_chain(&tx, &key, &seed, 0).await?;
            if count != events {
                return Err(DbError::new(
                    "assistant import signature event count differs",
                    false,
                ));
            }
            tx.execute(
                "UPDATE lgs_assistant_mutation_state SET auth_format=1, auth_event_count=$1,
                 auth_last_event_id=$2, auth_mac=$3, auth_key_mac=$4 WHERE id=1 AND format_version=1",
                &[&events, &last, &head.as_slice(), &seed.as_slice()],
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }

    /// Require the separately recorded source digest and the unmodified imported event prefix.
    /// The caller must still verify its external source/receipt with its own checks.
    pub async fn verify_assistant_import_anchor(&self, source_sha256: &str) -> DbResult<()> {
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await?;
        self.verify_assistant_mutation_journal_in_tx(&tx).await?;
        let state = tx
            .query_one(
                "SELECT import_source_sha256, import_digest, import_event_count
             FROM lgs_assistant_mutation_state WHERE id = 1 AND format_version = 1",
                &[],
            )
            .await?;
        let source: Option<String> = state.get(0);
        let digest: Option<Vec<u8>> = state.get(1);
        let count: Option<i64> = state.get(2);
        let actual_count: i64 = tx.query_one(
            "SELECT count(*) FROM lgs_assistant_mutation_journal WHERE cause = 'migration_import'", &[],
        ).await?.get(0);
        let actual_digest: Vec<u8> = tx.query_one(JOURNAL_IMPORT_DIGEST, &[]).await?.get(0);
        if source.as_deref() != Some(source_sha256)
            || digest.as_deref() != Some(actual_digest.as_slice())
            || count != Some(actual_count)
        {
            return Err(DbError::new(
                "assistant import anchor differs from source or journal",
                false,
            ));
        }
        tx.commit().await?;
        Ok(())
    }

    /// Authenticate the import and every later API event using a key held
    /// outside PostgreSQL. A consistent but unsigned journal is rejected.
    pub async fn verify_assistant_import_anchor_authenticated(
        &self,
        source_sha256: &str,
    ) -> DbResult<()> {
        let key = signing_key()?
            .ok_or_else(|| DbError::new("assistant journal signing key is missing", false))?;
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await?;
        self.verify_assistant_mutation_journal_in_tx(&tx).await?;
        let row = tx
            .query_one(
                "SELECT event_count, import_source_sha256, import_digest, import_event_count,
                    auth_format, auth_event_count, auth_last_event_id, auth_mac, auth_key_mac
             FROM lgs_assistant_mutation_state WHERE id=1 AND format_version=1",
                &[],
            )
            .await?;
        let source: Option<String> = row.get(1);
        let import_digest: Option<Vec<u8>> = row.get(2);
        let import_count: Option<i64> = row.get(3);
        let format: Option<i32> = row.get(4);
        let signed_count: Option<i64> = row.get(5);
        let signed_last: Option<i64> = row.get(6);
        let signed_mac: Option<Vec<u8>> = row.get(7);
        let key_proof: Option<Vec<u8>> = row.get(8);
        let actual_import_count: i64 = tx.query_one(
            "SELECT count(*) FROM lgs_assistant_mutation_journal WHERE cause='migration_import'", &[],
        ).await?.get(0);
        let actual_import_digest: Vec<u8> = tx.query_one(JOURNAL_IMPORT_DIGEST, &[]).await?.get(0);
        if source.as_deref() != Some(source_sha256)
            || import_digest.as_deref() != Some(actual_import_digest.as_slice())
            || import_count != Some(actual_import_count)
            || format != Some(1)
            || signed_count != Some(row.get::<_, i64>(0))
            || !key_proof
                .as_deref()
                .is_some_and(|proof| key_matches_import(&key, source_sha256, proof))
        {
            return Err(DbError::new(
                "assistant authenticated import anchor differs",
                false,
            ));
        }
        let seed = mac(&key, &[0_u8; 32], source_sha256.as_bytes());
        let (count, last, head) = event_chain(&tx, &key, &seed, 0).await?;
        if Some(count) != signed_count
            || Some(last) != signed_last
            || signed_mac.as_deref() != Some(head.as_slice())
        {
            return Err(DbError::new(
                "assistant journal authentication failed",
                false,
            ));
        }
        tx.commit().await?;
        Ok(())
    }
}
