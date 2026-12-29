CREATE TABLE IF NOT EXISTS lgs_assistant_mutation_journal (
    event_id BIGSERIAL PRIMARY KEY,
    kind TEXT NOT NULL CHECK (kind IN ('assistant', 'version')),
    assistant_id TEXT NOT NULL,
    version INTEGER,
    ordinal BIGINT,
    action TEXT NOT NULL CHECK (action IN ('INSERT', 'UPDATE', 'DELETE')),
    cause TEXT NOT NULL CHECK (cause IN ('api_create', 'api_update', 'api_set_latest', 'api_delete', 'api_activation', 'migration_import')),
    old_digest BYTEA CHECK (old_digest IS NULL OR octet_length(old_digest) = 32),
    new_digest BYTEA CHECK (new_digest IS NULL OR octet_length(new_digest) = 32),
    changed_at TIMESTAMPTZ NOT NULL DEFAULT clock_timestamp(),
    CHECK ((kind = 'assistant' AND version IS NULL AND ordinal IS NULL)
        OR (kind = 'version' AND version IS NOT NULL AND ordinal IS NOT NULL))
);
CREATE INDEX IF NOT EXISTS lgs_assistant_mutation_journal_key_idx
    ON lgs_assistant_mutation_journal (kind, assistant_id, version, ordinal, event_id);
CREATE TABLE IF NOT EXISTS lgs_assistant_mutation_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    format_version INTEGER NOT NULL CHECK (format_version = 1),
    event_count BIGINT NOT NULL CHECK (event_count >= 0),
    import_source_sha256 TEXT,
    import_digest BYTEA CHECK (import_digest IS NULL OR octet_length(import_digest) = 32),
    import_event_count BIGINT,
    auth_format INTEGER CHECK (auth_format = 1),
    auth_event_count BIGINT CHECK (auth_event_count >= 0),
    auth_last_event_id BIGINT CHECK (auth_last_event_id >= 0),
    auth_mac BYTEA CHECK (auth_mac IS NULL OR octet_length(auth_mac) = 32),
    auth_key_mac BYTEA CHECK (auth_key_mac IS NULL OR octet_length(auth_key_mac) = 32),
    CHECK ((import_source_sha256 IS NULL AND import_digest IS NULL AND import_event_count IS NULL)
        OR (import_source_sha256 IS NOT NULL AND import_digest IS NOT NULL AND import_event_count IS NOT NULL)),
    CHECK ((auth_format IS NULL AND auth_event_count IS NULL AND auth_last_event_id IS NULL AND auth_mac IS NULL AND auth_key_mac IS NULL)
        OR (auth_format = 1 AND auth_event_count IS NOT NULL AND auth_last_event_id IS NOT NULL AND auth_mac IS NOT NULL AND auth_key_mac IS NOT NULL))
);
CREATE OR REPLACE FUNCTION lgs_record_assistant_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    cause_name TEXT;
    identity_row JSONB;
    before_digest BYTEA;
    after_digest BYTEA;
    sealed BOOLEAN;
    changed BIGINT;
BEGIN
    cause_name := NULLIF(pg_catalog.current_setting('quantum.assistant_mutation_cause', true), '');
    IF cause_name IS NULL OR cause_name NOT IN
        ('api_create', 'api_update', 'api_set_latest', 'api_delete', 'api_activation', 'migration_import') THEN
        RAISE EXCEPTION 'assistant mutation journal requires a classified transaction';
    END IF;
    EXECUTE pg_catalog.format(
        'SELECT import_digest IS NOT NULL FROM %I.lgs_assistant_mutation_state WHERE id = 1 AND format_version = 1',
        TG_TABLE_SCHEMA
    ) INTO sealed;
    IF cause_name = 'migration_import' AND sealed THEN
        RAISE EXCEPTION 'assistant import baseline is already sealed';
    END IF;
    IF TG_OP = 'INSERT' THEN
        identity_row := pg_catalog.to_jsonb(NEW);
        after_digest := pg_catalog.sha256(pg_catalog.convert_to(identity_row::text, 'UTF8'));
    ELSIF TG_OP = 'DELETE' THEN
        identity_row := pg_catalog.to_jsonb(OLD);
        before_digest := pg_catalog.sha256(pg_catalog.convert_to(identity_row::text, 'UTF8'));
    ELSE
        identity_row := pg_catalog.to_jsonb(NEW);
        before_digest := pg_catalog.sha256(pg_catalog.convert_to(pg_catalog.to_jsonb(OLD)::text, 'UTF8'));
        after_digest := pg_catalog.sha256(pg_catalog.convert_to(identity_row::text, 'UTF8'));
    END IF;
    -- Serialize event IDs before allocating from the sequence. Otherwise a
    -- concurrent transaction can commit a higher ID before a lower one.
    EXECUTE pg_catalog.format(
        'UPDATE %I.lgs_assistant_mutation_state SET event_count = event_count + 1 WHERE id = 1 AND format_version = 1',
        TG_TABLE_SCHEMA
    );
    GET DIAGNOSTICS changed = ROW_COUNT;
    IF changed <> 1 THEN
        RAISE EXCEPTION 'assistant mutation journal state is missing';
    END IF;
    EXECUTE pg_catalog.format(
        'INSERT INTO %I.lgs_assistant_mutation_journal
         (kind, assistant_id, version, ordinal, action, cause, old_digest, new_digest)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)', TG_TABLE_SCHEMA
    ) USING
        CASE WHEN TG_TABLE_NAME = 'lgs_assistant' THEN 'assistant' ELSE 'version' END,
        identity_row->>'assistant_id',
        CASE WHEN TG_TABLE_NAME = 'lgs_assistant_version' THEN (identity_row->>'version')::integer ELSE NULL END,
        CASE WHEN TG_TABLE_NAME = 'lgs_assistant_version' THEN (identity_row->>'ordinal')::bigint ELSE NULL END,
        TG_OP, cause_name, before_digest, after_digest;
    IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
    RETURN NEW;
END $$;
