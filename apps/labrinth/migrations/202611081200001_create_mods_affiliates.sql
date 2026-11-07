SET LOCAL lock_timeout = '3s';

CREATE TABLE mods_affiliates (
    mod_id     BIGINT        PRIMARY KEY,
    name       VARCHAR(128)  NOT NULL,
    code       VARCHAR(64)   NOT NULL DEFAULT '',
    link       VARCHAR(2048) NOT NULL,
    updated_by BIGINT,
    updated_at timestamptz   NOT NULL DEFAULT NOW()
);
