#!/usr/bin/env bash
# Writes the config of Rauthy with new secrets to generated/, and prints the settings for llama-lb.
# See docs/oidc.md.
set -euo pipefail
cd "$(dirname "$0")"

fail() {
  echo "error: $*" >&2
  exit 1
}

command -v openssl >/dev/null || fail "openssl is missing"
# A second run would replace the key that the database is encrypted with.
[ ! -e generated ] || fail "$PWD/generated exists already, and its secrets belong to the running database"

read -rp "Address of llama-lb (server.public_url, like https://llm.example.com): " llama_lb
read -rp "Address of Rauthy (like https://auth.example.com): " rauthy
read -rp "Email of the first Rauthy admin: " email
llama_lb=${llama_lb%/}
rauthy=${rauthy%/}

# These values go into TOML and JSON, so nothing that needs escaping may get through.
[[ $llama_lb =~ ^https?://[a-zA-Z0-9.:-]+(/[a-zA-Z0-9._~/-]+)?$ ]] || fail "not an address: $llama_lb"
[[ $rauthy =~ ^(https?)://([a-zA-Z0-9.-]+)(:([0-9]+))?$ ]] || fail "not an address without a path: $rauthy"
scheme=${BASH_REMATCH[1]}
host=${BASH_REMATCH[2]}
port=${BASH_REMATCH[4]}
[[ $email =~ ^[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+$ ]] || fail "not an email address: $email"

if [ "$scheme" = https ]; then
  proxy_mode=true
  cookie_mode=host
  port=${port:-443}
else
  [ "$host" = localhost ] || fail "without HTTPS, Rauthy works only on localhost"
  proxy_mode=false
  cookie_mode=danger-insecure
  port=${port:-80}
fi

alphanumeric() { openssl rand -hex 32; } # 64 characters, as Rauthy wants them
client_secret=$(alphanumeric)
api_secret=$(alphanumeric)
key_id=$(openssl rand -hex 4)

# Only the owner may enter the directory. The files are readable, because the container
# runs as another user.
mkdir -m 700 generated
umask 022
mkdir generated/bootstrap

cat >generated/config.toml <<EOF
[bootstrap]
admin_email = '$email'

[cluster]
node_id = 1
nodes = ['1 localhost:8100 localhost:8200']
secret_raft = '$(alphanumeric)'
secret_api = '$(alphanumeric)'

[encryption]
keys = ['$key_id/$(openssl rand -base64 32)']
key_active = '$key_id'

[events]
email = '$email'

[server]
scheme = 'http'
pub_url = '${rauthy#*://}'
proxy_mode = $proxy_mode
# The networks of Docker. Requests from anywhere else are refused in the proxy mode.
trusted_proxies = ['127.0.0.1/32', '172.16.0.0/12', '192.168.0.0/16']

[access]
cookie_mode = '$cookie_mode'

[webauthn]
rp_id = '$host'
rp_origin = '$scheme://$host:$port'

[user_values]
given_name = 'optional'

# For mails, like the one to reset a password.
#[email]
#smtp_url = 'smtp.example.com'
#smtp_username = ''
#smtp_password = ''
#smtp_from = 'Rauthy <rauthy@example.com>'
EOF

cat >generated/bootstrap/roles.json <<EOF
[{"name": "llama-lb:admin"}, {"name": "llama-lb:standard"}]
EOF

cat >generated/bootstrap/clients.json <<EOF
[{
  "id": "llama-lb",
  "name": "llama-lb",
  "secret": {"Plain": "$client_secret"},
  "redirect_uris": ["$llama_lb/admin/api/oidc-callback"],
  "enabled": true,
  "flows_enabled": ["authorization_code"],
  "access_token_alg": "EdDSA",
  "id_token_alg": "EdDSA",
  "auth_code_lifetime": 60,
  "access_token_lifetime": 300,
  "scopes": ["openid", "profile", "email"],
  "default_scopes": ["openid", "profile", "email"],
  "challenges": ["S256"],
  "force_mfa": false
}]
EOF

cat >generated/bootstrap/api_keys.json <<EOF
[{
  "name": "llama-lb",
  "secret": {"Plain": "$api_secret"},
  "access": [{"group": "Users", "access_rights": ["read", "create", "update"]}]
}]
EOF

cat <<EOF

Written to $PWD/generated. Start Rauthy with: docker compose up -d

For the .env of llama-lb. In single quotes, because of the \$:

OIDC_CLIENT_SECRET='$client_secret'
RAUTHY_API_KEY='llama-lb\$$api_secret'

For its config.yaml, together with server.public_url: $llama_lb

oidc:
  issuer: $rauthy/auth/v1/
  client_id: llama-lb
  client_secret: \${OIDC_CLIENT_SECRET}
  rauthy_api_key: \${RAUTHY_API_KEY}
EOF
