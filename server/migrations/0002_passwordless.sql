-- Login sem senha: o servidor só é alcançável pelo tailnet.
ALTER TABLE users DROP COLUMN password_hash;
