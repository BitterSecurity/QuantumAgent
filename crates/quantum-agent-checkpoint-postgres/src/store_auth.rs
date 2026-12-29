//! Authenticated Store provenance. The key never enters PostgreSQL.

use super::{Error, pg, value_error};
use futures::TryStreamExt;
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Transaction};

const KEY_ENV: &str = "QUANTUM_STORE_JOURNAL_KEY_HEX";
const DOMAIN: &[u8] = b"quantum-store-journal-v1";
const EVENTS: &str = "SELECT event_id,
    convert_to(jsonb_build_array(event_id, prefix, key, action, cause, old_row, new_row,
        (extract(epoch FROM changed_at) * 1000000)::bigint)::text, 'UTF8')
    FROM store_mutation_journal WHERE event_id > $1 ORDER BY event_id";

fn invalid(message: &str) -> Error {
    value_error(message.to_owned())
}

fn decode_hex(raw: &str) -> Result<[u8; 32], Error> {
    if raw.len() != 64 {
        return Err(invalid(
            "Store journal key or source digest must be 32 bytes of hex",
        ));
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
            _ => return Err(invalid("Store journal key or source digest is not hex")),
        };
    }
    Ok(bytes)
}

fn key() -> Result<[u8; 32], Error> {
    let raw = std::env::var(KEY_ENV)
        .map_err(|_| invalid("Store journal signing key is missing or invalid"))?;
    decode_hex(&raw)
}

fn mac(key: &[u8; 32], parts: &[&[u8]]) -> [u8; 32] {
    let mut h = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("32-byte key");
    for part in parts {
        h.update(part);
    }
    h.finalize().into_bytes().into()
}

fn proof(key: &[u8; 32], source: &[u8]) -> [u8; 32] {
    mac(key, &[DOMAIN, b"key", source])
}

fn seed(key: &[u8; 32], source: &[u8]) -> [u8; 32] {
    mac(key, &[DOMAIN, b"seed", source])
}

fn advance(key: &[u8; 32], previous: &[u8], payload: &[u8]) -> [u8; 32] {
    mac(
        key,
        &[
            DOMAIN,
            b"event",
            previous,
            &(payload.len() as u64).to_be_bytes(),
            payload,
        ],
    )
}

/// Lock state before a write. The trigger takes this lock before allocating an event ID.
pub(super) async fn before_write(c: &Client) -> Result<bool, Error> {
    let row = c
        .query_one(
            "SELECT event_count, auth_format, auth_event_count, auth_key_proof, source_digest
         FROM store_mutation_state WHERE id = 1 FOR UPDATE",
            &[],
        )
        .await
        .map_err(pg)?;
    let format: Option<i32> = row.get(1);
    if format.is_none() {
        return Ok(false);
    }
    if format != Some(1) || row.get::<_, i64>(0) != row.get::<_, Option<i64>>(2).unwrap_or(-1) {
        return Err(invalid("Store journal has unsigned mutations"));
    }
    let source: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(4)
        .ok_or_else(|| invalid("Store journal source binding is missing"))?;
    let installed: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(3)
        .ok_or_else(|| invalid("Store journal key binding is missing"))?;
    if installed != proof(&key()?, &source) {
        return Err(invalid("Store journal signing key does not match the seal"));
    }
    Ok(true)
}

/// Sign all events emitted by this transaction before COMMIT.
pub(super) async fn after_write(c: &Client, authenticated: bool) -> Result<(), Error> {
    if !authenticated {
        return Ok(());
    }
    let row = c.query_one(
        "SELECT event_count, auth_event_count, auth_last_event_id, auth_mac, auth_key_proof, source_digest
         FROM store_mutation_state WHERE id = 1 FOR UPDATE", &[]).await.map_err(pg)?;
    let total: i64 = row.get(0);
    let signed: i64 = row
        .get::<_, Option<i64>>(1)
        .ok_or_else(|| invalid("Store journal seal is incomplete"))?;
    let last: i64 = row
        .get::<_, Option<i64>>(2)
        .ok_or_else(|| invalid("Store journal seal is incomplete"))?;
    let mut chain: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(3)
        .ok_or_else(|| invalid("Store journal seal is incomplete"))?;
    let installed: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(4)
        .ok_or_else(|| invalid("Store journal key binding is missing"))?;
    let source: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(5)
        .ok_or_else(|| invalid("Store journal source binding is missing"))?;
    let key = key()?;
    if installed != proof(&key, &source) || chain.len() != 32 || signed > total {
        return Err(invalid("Store journal seal or signing key is invalid"));
    }
    let events = c
        .query_raw(EVENTS, [&last as &(dyn ToSql + Sync)])
        .await
        .map_err(pg)?;
    futures::pin_mut!(events);
    let mut seen = 0_i64;
    let mut new_last = last;
    while let Some(event) = events.try_next().await.map_err(pg)? {
        seen += 1;
        new_last = event.get(0);
        let payload: Vec<u8> = event.get(1);
        chain = advance(&key, &chain, &payload).to_vec();
    }
    if seen != total - signed {
        return Err(invalid("Store journal event count is discontinuous"));
    }
    c.execute("UPDATE store_mutation_state SET auth_event_count = $1, auth_last_event_id = $2, auth_mac = $3 WHERE id = 1",
        &[&total, &new_last, &chain]).await.map_err(pg)?;
    Ok(())
}

/// Seal a fresh import. The caller must independently check the source receipt.
pub(super) async fn seal(c: &Client, source_hex: &str) -> Result<(), Error> {
    let source = decode_hex(source_hex)?;
    let key = key()?;
    c.batch_execute("BEGIN; LOCK TABLE store IN ACCESS EXCLUSIVE MODE; LOCK TABLE store_mutation_journal IN SHARE MODE")
        .await.map_err(pg)?;
    let result = async {
        let active: bool = c.query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_trigger WHERE tgrelid = 'store'::regclass
             AND tgname = 'store_mutation_journal_row' AND tgenabled = 'O')", &[])
            .await.map_err(pg)?.get(0);
        let vectors: bool = c.query_one("SELECT to_regclass('store_vectors') IS NOT NULL", &[])
            .await.map_err(pg)?.get(0);
        if !active || vectors {
            return Err(invalid("Store journal requires an active non-vector target"));
        }
        let row = c.query_one(
            "SELECT event_count, auth_format FROM store_mutation_state WHERE id = 1 FOR UPDATE", &[])
            .await.map_err(pg)?;
        if row.get::<_, Option<i32>>(1).is_some() {
            return Err(invalid("Store journal is already sealed"));
        }
        let total: i64 = row.get(0);
        let summary = c.query_one(
            "SELECT count(*), count(*) FILTER (WHERE cause <> 'migration_import'), coalesce(max(event_id), 0)
             FROM store_mutation_journal", &[]).await.map_err(pg)?;
        let actual: i64 = summary.get(0);
        let foreign: i64 = summary.get(1);
        let last: i64 = summary.get(2);
        if actual != total || foreign != 0 {
            return Err(invalid("Store journal import history is incomplete or contains non-import writes"));
        }
        let discontinuous: i64 = c.query_one(
            "WITH history AS (SELECT old_row, lag(new_row) OVER (PARTITION BY prefix, key ORDER BY event_id) AS previous,
             row_number() OVER (PARTITION BY prefix, key ORDER BY event_id) AS ordinal FROM store_mutation_journal)
             SELECT count(*) FROM history WHERE (ordinal = 1 AND old_row IS NOT NULL)
             OR (ordinal > 1 AND old_row IS DISTINCT FROM previous)", &[]).await.map_err(pg)?.get(0);
        let mismatch: i64 = c.query_one(
            "WITH latest AS (SELECT DISTINCT ON (prefix, key) prefix, key, new_row FROM store_mutation_journal
             ORDER BY prefix, key, event_id DESC)
             SELECT count(*) FROM latest j FULL JOIN store s USING (prefix, key)
             WHERE j.new_row IS DISTINCT FROM
             CASE WHEN s.prefix IS NULL THEN NULL ELSE store_journal_snapshot(to_jsonb(s)) END", &[])
            .await.map_err(pg)?.get(0);
        if discontinuous != 0 || mismatch != 0 {
            return Err(invalid("Store journal does not match imported rows"));
        }
        let mut chain = seed(&key, &source).to_vec();
        let events = c.query_raw(EVENTS, [&0_i64 as &(dyn ToSql + Sync)]).await.map_err(pg)?;
        futures::pin_mut!(events);
        while let Some(event) = events.try_next().await.map_err(pg)? {
            let payload: Vec<u8> = event.get(1);
            chain = advance(&key, &chain, &payload).to_vec();
        }
        c.execute("UPDATE store_mutation_state SET auth_format = 1, auth_event_count = $1,
            auth_last_event_id = $2, auth_mac = $3, auth_key_proof = $4, source_digest = $5 WHERE id = 1",
            &[&total, &last, &chain, &proof(&key, &source).to_vec(), &source.to_vec()])
            .await.map_err(pg)?;
        Ok(())
    }.await;
    match result {
        Ok(()) => c.batch_execute("COMMIT").await.map_err(pg),
        Err(error) => {
            let _ = c.batch_execute("ROLLBACK").await;
            Err(error)
        }
    }
}

/// Verify the full chain, including the key binding, in the caller's snapshot.
pub(super) async fn verify(tx: &Transaction<'_>, source_hex: &str) -> Result<(), Error> {
    let expected_source = decode_hex(source_hex)?;
    let row = tx
        .query_one(
            "SELECT event_count, auth_format, auth_event_count, auth_last_event_id,
         auth_mac, auth_key_proof, source_digest FROM store_mutation_state WHERE id = 1",
            &[],
        )
        .await
        .map_err(pg)?;
    let total: i64 = row.get(0);
    if row.get::<_, Option<i32>>(1) != Some(1) || row.get::<_, Option<i64>>(2) != Some(total) {
        return Err(invalid(
            "Store journal is unsealed or has unsigned mutations",
        ));
    }
    let last: i64 = row
        .get::<_, Option<i64>>(3)
        .ok_or_else(|| invalid("Store journal seal is incomplete"))?;
    let expected: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(4)
        .ok_or_else(|| invalid("Store journal seal is incomplete"))?;
    let installed: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(5)
        .ok_or_else(|| invalid("Store journal key binding is missing"))?;
    let source: Vec<u8> = row
        .get::<_, Option<Vec<u8>>>(6)
        .ok_or_else(|| invalid("Store journal source binding is missing"))?;
    let key = key()?;
    if source != expected_source || installed != proof(&key, &source) {
        return Err(invalid("Store journal signing key does not match the seal"));
    }
    let events = tx
        .query_raw(EVENTS, [&0_i64 as &(dyn ToSql + Sync)])
        .await
        .map_err(pg)?;
    futures::pin_mut!(events);
    let mut seen = 0_i64;
    let mut actual_last = 0_i64;
    let mut chain = seed(&key, &source).to_vec();
    while let Some(event) = events.try_next().await.map_err(pg)? {
        seen += 1;
        actual_last = event.get(0);
        let payload: Vec<u8> = event.get(1);
        chain = advance(&key, &chain, &payload).to_vec();
    }
    if seen != total || actual_last != last {
        return Err(invalid("Store journal event count is discontinuous"));
    }
    if chain != expected {
        return Err(invalid("Store journal authentication failed"));
    }
    Ok(())
}
