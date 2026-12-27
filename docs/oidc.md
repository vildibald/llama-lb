# Single sign-on

llama-lb can let users log in at an OpenID Connect provider. This is optional: without `oidc` in the config, nothing changes. API keys are not affected.

Any provider works that puts a `roles` claim into the ID token. Moving existing users to it works with [Rauthy](https://github.com/sebadob/rauthy) only, and the folder [`oidc/`](../oidc) sets that up.

## Setting up Rauthy

Copy the folder `oidc/` to the server and run there:

```sh
./setup.sh
docker compose up -d
docker logs rauthy 2>&1 | grep -A 2 'new random password'
```

`setup.sh` asks for the addresses of llama-lb and Rauthy and for the email of the first Rauthy admin. It writes the config with new secrets to `generated/` and prints what llama-lb needs. The last command shows the password of the admin, which is logged only once.

Then:

1. Put a reverse proxy with TLS in front of Rauthy, which listens on `127.0.0.1:8090`; `RAUTHY_PORT` changes the port. The proxy has to set `X-Forwarded-For`. In Caddy:

   ```
   auth.example.com {
   	reverse_proxy 127.0.0.1:8090
   }
   ```

2. Log in at `https://auth.example.com/auth/v1/admin` with the email and the password from the log. Rauthy wants a passkey from its admins before it lets them in.
3. Look at the password policy there. Rauthy asks for 14 characters with upper case, lower case and a digit, and passwords expire after 180 days. llama-lb asks for 12 characters, so with the default some users need a new password when they move.
4. Put the printed values into the `.env` and `config.yaml` of llama-lb, check them with `llama-lb config check`, and restart llama-lb. Its container must be able to reach the public address of Rauthy.

For mails, fill in `[email]` in `generated/config.toml` and restart Rauthy. Without it, nobody can reset a forgotten password by themselves. With it, Rauthy also sends every new user a mail to set a password; users who have just moved can ignore it.

## Roles

The provider decides about the role, with `llama-lb:admin` or `llama-lb:standard` in the `roles` of the token. With both, the user is an admin. With neither, the login is refused. llama-lb takes over the role at every login, so **a change applies at the next login**.

A user who does not exist in llama-lb yet is added at the first login. If the name is taken by a user with a password, the login is refused, because a name proves nothing. That user can connect the account as described below.

## Managing accounts from llama-lb

With `rauthy_api_key` set, the Users page can also:

- **create a user in Rauthy too**: give an email in the form of a new user. The account gets the password and the role, and the user logs in with "Single sign-on".
- **Sync with Rauthy**: takes over changed roles of the users here, except your own, and lists the accounts that have no user yet. Adding one gives the account the chosen role in Rauthy. Accounts that are disabled or gone there are only reported.

For this the API key `llama-lb` in Rauthy needs the rights to read, create, update and delete `Users`. Deleting is only used to take back an account whose user could not be added. `setup.sh` leaves that right out, so add it in the Rauthy admin UI.

To give a user API keys, choose the user in the form of a key on the API keys page.

## Moving users

Users go on logging in with their old password. After that, llama-lb offers to move them:

1. They enter their email, which is the username in Rauthy. "Later" skips this until the next login, and it is also on the Account page.
2. llama-lb creates the account in Rauthy with the same password and role. If the password does not fit Rauthy's policy, the page says why, and the user picks another one.
3. From then on they log in with "Single sign-on", and the old password stops working. API keys, limits and history stay.

If Rauthy does not work at that moment, the old password still does, and the move goes on at the next try.

Who has an account in Rauthy already, like its first admin, uses "Connect it" instead. The account needs one of the two roles first.

`llama-lb admin list` shows who still logs in with a password. When everyone has moved and you do not manage accounts from llama-lb, delete the API key `llama-lb` in Rauthy and remove `rauthy_api_key`.

## Logging in from llama-chat

llama-chat logs its users in at the same provider, and then needs a session here to give each of them an API key. For this:

1. In the Rauthy admin UI, add a confidential client `llama-chat` with the redirect URI `https://chat.example.com/auth/callback`, the flow `authorization_code`, the challenge `S256`, the scopes `openid`, `profile` and `email`, and `EdDSA` for the ID token.
2. Add it here, and restart llama-lb:

   ```yaml
   oidc:
     token_clients: [llama-chat]
   ```

`POST /admin/api/oidc-token` with `{"id_token": …}` then returns a token like `POST /admin/api/login` does. The roles and the other rules are the same as for a login in the web UI, and a new user is added in the same way. Only ID tokens with a `nonce` that were issued to a listed client are accepted, until they expire.

**A listed client can act for every user who logs in to it, admins included.** List only servers that you trust, and only clients with a secret.

## Good to know

- **The API key for Rauthy is powerful.** It can set any password and any role there, also for the admins of Rauthy. This is why it should go if you do not need it.
- **To block someone at once, disable the user in llama-lb.** Disabling the account in Rauthy, or taking its role away, only prevents new logins: API keys go on working, and a session lasts up to `security.jwt_ttl_hours`.
- Logging out of llama-lb does not log out of the provider.
- When the provider does not work, `llama-lb admin unlink NAME` asks for a new password and lets the user log in with it again. The user keeps the role from the last login.
- Back up `generated/` together with the volume. Without the key in `generated/config.toml`, the database cannot be read. `generated/bootstrap/` is only read at the first start.
- Rauthy is still at version 0.x and mostly the work of one maintainer. Read its release notes before raising the version in `compose.yaml`.
