-- Fase 5: contas, tokens, dispositivos, sessões e auditoria.
-- Instantes são segundos Unix (bigint).

CREATE TABLE users (
    id            uuid PRIMARY KEY,
    username      text NOT NULL UNIQUE,
    password_hash text NOT NULL,
    created_at    bigint NOT NULL
);

-- Tokens opacos; guardamos só o SHA-256. kind: 0 = acesso, 1 = renovação.
CREATE TABLE auth_tokens (
    hash       bytea PRIMARY KEY,
    user_id    uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    kind       smallint NOT NULL,
    expires_at bigint NOT NULL
);
CREATE INDEX auth_tokens_user ON auth_tokens (user_id);

CREATE TABLE devices (
    id         uuid PRIMARY KEY,
    user_id    uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    name       text NOT NULL,
    public_key bytea NOT NULL UNIQUE,
    created_at bigint NOT NULL,
    last_seen  bigint
);
CREATE INDEX devices_user ON devices (user_id);

CREATE TABLE sessions (
    id            uuid PRIMARY KEY,
    user_id       uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    client_device uuid NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    host_device   uuid NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    permissions   integer NOT NULL,
    created_at    bigint NOT NULL,
    expires_at    bigint NOT NULL
);

CREATE TABLE audit_log (
    id      bigserial PRIMARY KEY,
    user_id uuid REFERENCES users (id) ON DELETE SET NULL,
    event   text NOT NULL,
    detail  text NOT NULL DEFAULT '',
    at      bigint NOT NULL
);
