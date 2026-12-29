CREATE TABLE IF NOT EXISTS lgs_cron_auth_state (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    event_count BIGINT NOT NULL CHECK (event_count >= 0),
    source_sha256 TEXT,
    auth_mac BYTEA CHECK (auth_mac IS NULL OR octet_length(auth_mac) = 32),
    CHECK ((source_sha256 IS NULL AND auth_mac IS NULL)
        OR (source_sha256 ~ '^[0-9a-f]{64}$' AND auth_mac IS NOT NULL))
);
CREATE OR REPLACE FUNCTION lgs_count_cron_mutation() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    changed BIGINT;
BEGIN
    EXECUTE pg_catalog.format(
        'UPDATE %I.lgs_cron_auth_state SET event_count = event_count + 1 WHERE id = 1',
        TG_TABLE_SCHEMA
    );
    GET DIAGNOSTICS changed = ROW_COUNT;
    IF changed <> 1 THEN
        RAISE EXCEPTION 'cron authentication state is missing';
    END IF;
    IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
    RETURN NEW;
END $$;
