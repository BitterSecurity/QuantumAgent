//! Opt-in assistant/version provenance. Source receipts remain application-owned.

use super::PgMeta;
use crate::meta::{DbError, DbResult};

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
    tx.query_one(
        "SELECT set_config('quantum.assistant_mutation_cause', $1, true)",
        &[&cause],
    )
    .await?;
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
}
