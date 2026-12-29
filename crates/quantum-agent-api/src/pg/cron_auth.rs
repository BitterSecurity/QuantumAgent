//! Opt-in authentication for imported cron state. The signing key stays outside PostgreSQL.

use super::PgMeta;
use crate::meta::{DbError, DbResult};
use crate::model::Cron;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;

const KEY_ENV: &str = "QUANTUM_CRON_AUTH_KEY_HEX";
const DOMAIN: &[u8] = b"quantum-cron-state-v1";
const SCHEMA: &str = include_str!("cron_auth.sql");
const DIGEST: &str = "SELECT sha256(convert_to(coalesce(string_agg(
    encode(sha256(convert_to(to_jsonb(c)::text, 'UTF8')), 'hex'), '' ORDER BY cron_id
), ''), 'UTF8')) FROM lgs_cron c";

fn invalid(message: &str) -> DbError {
    DbError::new(message, false)
}

fn key() -> DbResult<[u8; 32]> {
    let raw = std::env::var(KEY_ENV).map_err(|_| invalid("cron authentication key is missing"))?;
    if raw.len() != 64 {
        return Err(invalid("cron authentication key must be 32 bytes of hex"));
    }
    let mut bytes = [0_u8; 32];
    for (i, byte) in bytes.iter_mut().enumerate() {
        let pair = &raw.as_bytes()[i * 2..i * 2 + 2];
        let digit = |c| match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        };
        *byte = match (digit(pair[0]), digit(pair[1])) {
            (Some(hi), Some(lo)) => (hi << 4) | lo,
            _ => return Err(invalid("cron authentication key is not hex")),
        };
    }
    Ok(bytes)
}

fn mac(key: &[u8; 32], source: &str, events: i64, digest: &[u8]) -> DbResult<[u8; 32]> {
    let events = u64::try_from(events).map_err(|_| invalid("cron mutation count is invalid"))?;
    if digest.len() != 32 {
        return Err(invalid("cron state digest is invalid"));
    }
    let mut h = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("32-byte HMAC key");
    h.update(DOMAIN);
    h.update(source.as_bytes());
    h.update(&events.to_be_bytes());
    h.update(digest);
    Ok(h.finalize().into_bytes().into())
}

async fn state_digest(tx: &deadpool_postgres::Transaction<'_>) -> DbResult<Vec<u8>> {
    Ok(tx.query_one(DIGEST, &[]).await?.get(0))
}

async fn authenticated_state(
    tx: &deadpool_postgres::Transaction<'_>,
    lock: bool,
) -> DbResult<(i64, String)> {
    let sql = if lock {
        "SELECT event_count, source_sha256, auth_mac FROM lgs_cron_auth_state WHERE id = 1 FOR UPDATE"
    } else {
        "SELECT event_count, source_sha256, auth_mac FROM lgs_cron_auth_state WHERE id = 1"
    };
    let row = tx.query_one(sql, &[]).await?;
    let events: i64 = row.get(0);
    let source: String = row
        .get::<_, Option<String>>(1)
        .ok_or_else(|| invalid("cron import has not been sealed"))?;
    let stored: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(2)
        .ok_or_else(|| invalid("cron authentication seal is missing"))?;
    let digest = state_digest(tx).await?;
    let mut verifier =
        <Hmac<Sha256> as KeyInit>::new_from_slice(&key()?).expect("32-byte HMAC key");
    // HMAC verification uses the same canonical payload and a constant-time comparison.
    verifier.update(DOMAIN);
    verifier.update(source.as_bytes());
    verifier.update(
        &u64::try_from(events)
            .map_err(|_| invalid("cron mutation count is invalid"))?
            .to_be_bytes(),
    );
    verifier.update(&digest);
    verifier
        .verify_slice(&stored)
        .map_err(|_| invalid("cron state differs from authenticated seal"))?;
    Ok((events, source))
}

/// Lock the complete cron table before reading its seal. This also serializes
/// direct SQL writers, including writers that have disabled the row trigger.
pub(super) async fn before_write(tx: &deadpool_postgres::Transaction<'_>) -> DbResult<bool> {
    let exists: bool = tx
        .query_one("SELECT to_regclass('lgs_cron_auth_state') IS NOT NULL", &[])
        .await?
        .get(0);
    if !exists {
        return Ok(false);
    }
    tx.batch_execute("LOCK TABLE lgs_cron IN SHARE ROW EXCLUSIVE MODE")
        .await?;
    let triggers: i64 = tx
        .query_one(
            "SELECT count(*) FROM pg_trigger WHERE tgrelid='lgs_cron'::regclass
         AND tgname='lgs_cron_auth_row' AND tgenabled='O'",
            &[],
        )
        .await?
        .get(0);
    if triggers != 1 {
        return Err(invalid("cron authentication trigger is missing"));
    }
    authenticated_state(tx, true).await?;
    Ok(true)
}

/// Sign the transaction's final state before commit. Call only after before_write.
pub(super) async fn after_write(
    tx: &deadpool_postgres::Transaction<'_>,
    active: bool,
) -> DbResult<()> {
    if !active {
        return Ok(());
    }
    let row = tx
        .query_one(
            "SELECT event_count, source_sha256 FROM lgs_cron_auth_state WHERE id = 1 FOR UPDATE",
            &[],
        )
        .await?;
    let events: i64 = row.get(0);
    let source: String = row.get(1);
    let signed = mac(&key()?, &source, events, &state_digest(tx).await?)?;
    tx.execute(
        "UPDATE lgs_cron_auth_state SET auth_mac = $1 WHERE id = 1",
        &[&signed.as_slice()],
    )
    .await?;
    Ok(())
}

impl PgMeta {
    /// Enable a cron mutation counter on a fresh target before import.
    pub async fn enable_cron_auth(&self) -> DbResult<()> {
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute("LOCK TABLE lgs_cron IN ACCESS EXCLUSIVE MODE")
            .await?;
        tx.batch_execute(SCHEMA).await?;
        let triggers: i64 = tx
            .query_one(
                "SELECT count(*) FROM pg_trigger WHERE tgrelid='lgs_cron'::regclass
             AND tgname='lgs_cron_auth_row' AND tgenabled='O'",
                &[],
            )
            .await?
            .get(0);
        if triggers == 1 {
            tx.commit().await?;
            return Ok(());
        }
        let rows: i64 = tx.query_one(
            "SELECT (SELECT count(*) FROM lgs_cron) + (SELECT count(*) FROM lgs_cron_auth_state)", &[],
        ).await?.get(0);
        if rows != 0 {
            return Err(invalid("cron authentication requires an empty target"));
        }
        tx.execute(
            "INSERT INTO lgs_cron_auth_state (id, event_count) VALUES (1, 0)",
            &[],
        )
        .await?;
        tx.batch_execute(
            "CREATE TRIGGER lgs_cron_auth_row AFTER INSERT OR UPDATE OR DELETE ON lgs_cron
            FOR EACH ROW EXECUTE FUNCTION lgs_count_cron_mutation()",
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Seal a stopped import. The supplied rows come from the caller's separately
    /// verified source, and are compared with the live rows under the table lock.
    pub async fn seal_cron_import(&self, source: &str, expected: &[Cron]) -> DbResult<()> {
        if source.len() != 64 || !source.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid("cron import source digest must be SHA-256 hex"));
        }
        let source = source.to_ascii_lowercase();
        let key = key()?;
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute("LOCK TABLE lgs_cron IN SHARE ROW EXCLUSIVE MODE")
            .await?;
        let triggers: i64 = tx
            .query_one(
                "SELECT count(*) FROM pg_trigger WHERE tgrelid='lgs_cron'::regclass
             AND tgname='lgs_cron_auth_row' AND tgenabled='O'",
                &[],
            )
            .await?
            .get(0);
        if triggers != 1 {
            return Err(invalid("cron authentication trigger is missing"));
        }
        let row = tx
            .query_one(
                "SELECT event_count, source_sha256 FROM lgs_cron_auth_state WHERE id=1 FOR UPDATE",
                &[],
            )
            .await?;
        let events: i64 = row.get(0);
        if row.get::<_, Option<String>>(1).is_some() || events != expected.len() as i64 {
            return Err(invalid(
                "cron import is already sealed or differs from source",
            ));
        }
        let rows = tx
            .query(
                "SELECT cron_id, COALESCE(doc::jsonb, data) FROM lgs_cron",
                &[],
            )
            .await?;
        let records = expected
            .iter()
            .map(|cron| (cron.cron_id.as_str(), cron.to_json()))
            .collect::<std::collections::BTreeMap<_, _>>();
        if rows.len() != records.len()
            || rows.iter().any(|row| {
                let id: String = row.get(0);
                let value: serde_json::Value = row.get(1);
                records.get(id.as_str()) != Some(&value)
            })
        {
            return Err(invalid("live crons differ from imported source"));
        }
        let signed = mac(&key, &source, events, &state_digest(&tx).await?)?;
        tx.execute(
            "UPDATE lgs_cron_auth_state SET source_sha256=$1, auth_mac=$2 WHERE id=1",
            &[&source, &signed.as_slice()],
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    /// Verify the imported source binding and every later authorized cron state.
    pub async fn verify_cron_auth(&self, source: &str) -> DbResult<()> {
        let mut c = self.acquire().await?;
        let tx = c.transaction().await?;
        tx.batch_execute("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .await?;
        let triggers: i64 = tx
            .query_one(
                "SELECT count(*) FROM pg_trigger WHERE tgrelid='lgs_cron'::regclass
             AND tgname='lgs_cron_auth_row' AND tgenabled='O'",
                &[],
            )
            .await?
            .get(0);
        if triggers != 1 {
            return Err(invalid("cron authentication trigger is missing"));
        }
        let (_, bound_source) = authenticated_state(&tx, false).await?;
        if bound_source != source.to_ascii_lowercase() {
            return Err(invalid("cron import source binding differs"));
        }
        tx.commit().await?;
        Ok(())
    }
}
