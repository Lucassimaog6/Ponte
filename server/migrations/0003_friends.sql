-- Fase 6: amizades e permissões por amigo.

-- requester pediu a addressee. status: 0 = pendente, 1 = aceita.
CREATE TABLE friendships (
    requester  uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    addressee  uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    status     smallint NOT NULL,
    created_at bigint NOT NULL,
    PRIMARY KEY (requester, addressee),
    CHECK (requester <> addressee)
);
CREATE INDEX friendships_addressee ON friendships (addressee);

-- O que `owner` deixa `friend` fazer nos PCs dele.
CREATE TABLE friend_permissions (
    owner_id    uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    friend_id   uuid NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    control     boolean NOT NULL DEFAULT true,
    audio       boolean NOT NULL DEFAULT true,
    auto_accept boolean NOT NULL DEFAULT false,
    PRIMARY KEY (owner_id, friend_id)
);
