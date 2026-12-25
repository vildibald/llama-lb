-- The account of the user at the OpenID Connect provider. While the user also has a password hash,
-- the move there is not finished; without one, the user logs in at the provider only.
ALTER TABLE users ADD COLUMN oidc_issuer TEXT;
ALTER TABLE users ADD COLUMN oidc_sub TEXT;
CREATE UNIQUE INDEX users_by_oidc ON users (oidc_issuer, oidc_sub) WHERE oidc_sub IS NOT NULL;
