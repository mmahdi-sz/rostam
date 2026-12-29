CREATE TABLE IF NOT EXISTS cdn_links (
    token       TEXT   PRIMARY KEY,
    user_id     BIGINT NOT NULL,
    filename    TEXT   NOT NULL,
    file_path   TEXT   NOT NULL,
    size_bytes  BIGINT NOT NULL,
    created_at  BIGINT NOT NULL,
    expires_at  BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS cdn_links_expires_idx
    ON cdn_links (expires_at);

CREATE INDEX IF NOT EXISTS cdn_links_user_idx
    ON cdn_links (user_id, created_at DESC);
