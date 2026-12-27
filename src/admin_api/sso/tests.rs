use std::collections::HashMap;

use reqwest::{Client, RequestBuilder, Response, redirect::Policy};
use serde_json::{Value, json};

use super::*;
use crate::{
    db::now_ms,
    testing::{OidcMock, TestServer},
};

const PASSWORD: &str = "a long password";
const ADMIN: &str = "llama-lb:admin";
const STANDARD: &str = "llama-lb:standard";

struct Setup {
    server: TestServer,
    provider: OidcMock,
    http: Client,
}

/// How a login at the provider ended.
#[derive(Debug, PartialEq, Eq)]
enum End {
    /// With this session.
    Token(String),
    /// With this code of an error.
    Error(String),
}

impl End {
    fn token(self) -> String {
        match self {
            Self::Token(token) => token,
            Self::Error(code) => panic!("{code}"),
        }
    }
}

fn error(code: &str) -> End {
    End::Error(code.to_owned())
}

/// The value of a cookie that a response sets.
fn cookie(response: &Response, name: &str) -> Option<String> {
    let cookies = response.headers().get_all("set-cookie");
    let mut values = cookies.iter().filter_map(|cookie| {
        let (cookie, _) = cookie.to_str().unwrap().split_once(';').unwrap();
        cookie.strip_prefix(name)?.strip_prefix('=')
    });
    values.next().map(str::to_owned)
}

fn location(response: &Response) -> &str {
    response.headers()["location"].to_str().unwrap()
}

impl Setup {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(edit: impl FnOnce(&mut crate::config::Config)) -> Self {
        let provider = OidcMock::start().await;
        let server = TestServer::start(|config| {
            provider.configure(config);
            edit(config);
        })
        .await;
        let http = Client::builder().redirect(Policy::none()).build().unwrap();
        Self {
            server,
            provider,
            http,
        }
    }

    async fn add_user(&self, name: &str, role: Role) -> i64 {
        let hash = password::hash(PASSWORD.into()).await.unwrap();
        self.server
            .app
            .db
            .add_user(name, &hash, role)
            .await
            .unwrap();
        self.user(name).await.id
    }

    async fn user(&self, name: &str) -> User {
        let user = self.server.app.db.user_by_name(name).await.unwrap();
        user.unwrap()
    }

    fn get(&self, path: &str) -> RequestBuilder {
        self.http
            .get(self.server.url(&format!("/admin/api/{path}")))
    }

    fn post(&self, path: &str, body: &Value) -> RequestBuilder {
        let url = self.server.url(&format!("/admin/api/{path}"));
        self.http.post(url).json(body)
    }

    async fn password_login(&self, name: &str, password: &str) -> Response {
        let body = json!({"username": name, "password": password});
        self.post("login", &body).send().await.unwrap()
    }

    async fn password_session(&self, name: &str) -> String {
        let response = self.password_login(name, PASSWORD).await;
        assert_eq!(response.status(), 200);
        let body: Value = response.json().await.unwrap();
        body["token"].as_str().unwrap().to_owned()
    }

    async fn me(&self, token: &str) -> Value {
        let response = self.get("me").bearer_auth(token).send().await.unwrap();
        assert_eq!(response.status(), 200);
        response.json().await.unwrap()
    }

    /// Goes to the provider and logs in there. Returns the cookie and the parameters to come back
    /// with.
    async fn begin(&self, session: Option<&str>) -> (String, HashMap<String, String>) {
        let mut request = self.get("oidc-login");
        if let Some(token) = session {
            request = self
                .get("oidc-login?connect=1")
                .header("cookie", format!("llb_session={token}"));
        }
        let response = request.send().await.unwrap();
        assert_eq!(response.status(), 303);
        let pending = cookie(&response, COOKIE).unwrap();
        (pending, self.provider.authorize(location(&response)))
    }

    async fn end(&self, pending: &str, parameters: &HashMap<String, String>) -> End {
        let response = self
            .get("oidc-callback")
            .query(parameters)
            .header("cookie", format!("{COOKIE}={pending}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 303);
        assert_eq!(cookie(&response, COOKIE).unwrap(), "", "used only once");
        if let Some(code) = location(&response).strip_prefix("../?sso_error=") {
            assert_eq!(cookie(&response, "llb_session"), None);
            return End::Error(code.to_owned());
        }
        assert_eq!(location(&response), "../");
        End::Token(cookie(&response, "llb_session").unwrap())
    }

    async fn sso(&self, session: Option<&str>) -> End {
        let (pending, parameters) = self.begin(session).await;
        self.end(&pending, &parameters).await
    }

    /// Gives the ID token of a login at another client, and returns the answer.
    async fn exchange(&self, token: &str) -> (u16, Value) {
        let request = self.post("oidc-token", &json!({"id_token": token}));
        let response = request.send().await.unwrap();
        assert_eq!(cookie(&response, "llb_session"), None);
        (response.status().as_u16(), response.json().await.unwrap())
    }

    fn log_in_as(&self, sub: &str, name: &str, roles: &[&str]) {
        self.provider.lock().user = json!({"sub": sub, "preferred_username": name, "roles": roles});
    }

    async fn move_with(&self, token: &str, fields: Value) -> (u16, Value) {
        let mut body = json!({"email": "viliam@example.com", "current": PASSWORD});
        for (name, value) in fields.as_object().unwrap() {
            body[name] = value.clone();
        }
        let request = self.post("move", &body).bearer_auth(token);
        let response = request.send().await.unwrap();
        (response.status().as_u16(), response.json().await.unwrap())
    }
}

#[tokio::test]
async fn without_a_provider_there_is_no_single_sign_on() {
    let server = TestServer::start(|_| {}).await;
    let options = server.get("/admin/api/login-options").await;
    assert_eq!(options.json::<Value>().await.unwrap(), json!({"sso": null}));
    for path in ["oidc-login", "oidc-callback"] {
        let response = server.get(&format!("/admin/api/{path}")).await;
        assert_eq!(response.status(), 404);
    }
}

#[tokio::test]
async fn a_new_user_comes_with_the_role_of_the_token() {
    let setup = Setup::new().await;
    let options = setup.get("login-options").send().await.unwrap();
    assert_eq!(
        options.json::<Value>().await.unwrap(),
        json!({"sso": "Log in with Rauthy"})
    );
    let me = setup.me(&setup.sso(None).await.token()).await;
    assert_eq!(
        (&me["username"], &me["role"]),
        (&json!("viliam"), &json!("admin"))
    );
    assert_eq!((&me["sso"], &me["can_move"]), (&json!(true), &json!(false)));
    let id = me["id"].clone();

    // The next login finds the same user, also under another name, and takes over the role.
    setup.log_in_as("sub-1", "renamed", &["other", STANDARD]);
    let old = setup.sso(None).await.token();
    let me = setup.me(&old).await;
    assert_eq!((&me["id"], &me["role"]), (&id, &json!("standard")));
    let users = setup.get("users").bearer_auth(&old).send().await.unwrap();
    assert_eq!(users.status(), 403);

    // Another role ends the sessions with the old one.
    setup.log_in_as("sub-1", "viliam", &[STANDARD, ADMIN]);
    let me = setup.me(&setup.sso(None).await.token()).await;
    assert_eq!(me["role"], "admin");
    let response = setup.get("me").bearer_auth(&old).send().await.unwrap();
    assert_eq!(response.status(), 401);

    // Nobody gets in with a password, not even with an empty one.
    for password in ["", PASSWORD] {
        assert_eq!(setup.password_login("viliam", password).await.status(), 401);
    }
}

#[tokio::test]
async fn refuses_users_without_access() {
    let setup = Setup::new().await;
    for roles in [&[][..], &["admin", "rauthy_admin"]] {
        setup.log_in_as("sub-1", "viliam", roles);
        assert_eq!(setup.sso(None).await, error("no-role"));
    }
    assert!(setup.server.app.db.users().await.unwrap().is_empty());
    setup.log_in_as("sub-1", "two words", &[ADMIN]);
    assert_eq!(setup.sso(None).await, error("bad-name"));

    // The name alone does not lead into the account of a user with a password.
    let id = setup.add_user("viliam", Role::Admin).await;
    setup.log_in_as("sub-1", "viliam", &[ADMIN]);
    assert_eq!(setup.sso(None).await, error("name-taken"));
    assert_eq!(setup.user("viliam").await.oidc_sub, None);

    setup.server.app.db.remove_user("viliam").await.unwrap();
    setup.sso(None).await.token();
    assert_ne!(setup.user("viliam").await.id, id);
    let db = &setup.server.app.db;
    db.set_user_disabled("viliam", true).await.unwrap();
    assert_eq!(setup.sso(None).await, error("disabled"));
}

#[tokio::test]
async fn refuses_wrong_tokens() {
    let setup = Setup::new().await;
    let now = now_ms() / 1000;
    for claims in [
        json!({"iss": "https://evil.example/"}),
        json!({"aud": "another"}),
        json!({"aud": ["llama-lb", "another"], "azp": "another"}),
        json!({"exp": now - 120}),
        json!({"nbf": now + 600}),
        json!({"nonce": "another"}),
        json!({"nonce": null}),
        json!({"sub": null}),
        json!({"sub": ""}),
        json!({"exp": null}),
    ] {
        setup.provider.lock().claims = claims.clone();
        assert_eq!(setup.sso(None).await, error("failed"), "{claims}");
    }
    setup.provider.lock().symmetric = true;
    assert_eq!(setup.sso(None).await, error("failed"));
    setup.sso(None).await.token();
}

#[tokio::test]
async fn refuses_answers_that_do_not_belong_to_the_login() {
    let setup = Setup::new().await;
    let (pending, good) = setup.begin(None).await;
    let (other, _) = setup.begin(None).await;
    for (name, value) in [
        ("state", "another"),
        ("iss", "https://evil.example/"),
        ("error", "access_denied"),
        ("code", "made-up"),
    ] {
        let mut parameters = good.clone();
        parameters.insert(name.to_owned(), value.to_owned());
        assert_eq!(
            setup.end(&pending, &parameters).await,
            error("failed"),
            "{name}"
        );
    }
    assert_eq!(setup.end(&other, &good).await, error("failed"));
    for pending in ["", "junk", &pending[1..]] {
        assert_eq!(setup.end(pending, &good).await, error("expired"));
    }
    setup.end(&pending, &good).await.token();
    assert_eq!(
        setup.end(&pending, &good).await,
        error("failed"),
        "a code works once"
    );
}

#[tokio::test]
async fn another_client_exchanges_its_token_for_a_session() {
    let setup = Setup::new().await;
    setup.log_in_as("sub-1", "viliam", &[STANDARD]);
    let (status, body) = setup.exchange(&setup.provider.id_token("llama-chat")).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(
        (&body["username"], &body["role"]),
        (&json!("viliam"), &json!("standard"))
    );
    let token = body["token"].as_str().unwrap();
    let me = setup.me(token).await;
    assert_eq!(me["sso"], true);
    let request = setup.post("my/keys", &json!({"name": "llama-chat"}));
    let response = request.bearer_auth(token).send().await.unwrap();
    assert_eq!(response.status(), 201);

    // It is the same user as in the web UI, and the role is taken over here too.
    assert_eq!(
        setup.me(&setup.sso(None).await.token()).await["id"],
        me["id"]
    );
    setup.log_in_as("sub-1", "viliam", &[ADMIN]);
    let (_, body) = setup.exchange(&setup.provider.id_token("llama-chat")).await;
    assert_eq!(body["role"], "admin");
}

#[tokio::test]
async fn exchanges_only_valid_tokens_of_the_listed_clients() {
    let setup = Setup::new().await;
    let refused = |answer: (u16, Value), what: &str| {
        let (status, body) = answer;
        assert_eq!((status, &body["code"]), (401, &json!("failed")), "{what}");
    };
    // Its own tokens belong to its own login, which checks the nonce.
    for client in ["llama-lb", "another"] {
        let token = setup.provider.id_token(client);
        refused(setup.exchange(&token).await, client);
    }
    let now = now_ms() / 1000;
    for claims in [
        json!({"iss": "https://evil.example/"}),
        json!({"aud": ["llama-chat", "another"], "azp": "another"}),
        json!({"exp": now - 120}),
        json!({"nbf": now + 600}),
        // Like an access token.
        json!({"nonce": null}),
        json!({"sub": ""}),
    ] {
        setup.provider.lock().claims = claims.clone();
        let token = setup.provider.id_token("llama-chat");
        refused(setup.exchange(&token).await, &claims.to_string());
    }
    setup.provider.lock().symmetric = true;
    let token = setup.provider.id_token("llama-chat");
    refused(setup.exchange(&token).await, "symmetric");
    let good = setup.provider.id_token("llama-chat");
    let (content, _) = good.rsplit_once('.').unwrap();
    let (_, signature) = setup
        .provider
        .id_token("another")
        .rsplit_once('.')
        .map(|(a, b)| (a.to_owned(), b.to_owned()))
        .unwrap();
    refused(
        setup.exchange(&format!("{content}.{signature}")).await,
        "signature",
    );
    refused(setup.exchange("junk").await, "junk");
    assert!(setup.server.app.db.users().await.unwrap().is_empty());
    assert_eq!(setup.exchange(&good).await.0, 200);
}

#[tokio::test]
async fn an_exchange_says_why_a_user_may_not_log_in() {
    let setup = Setup::new().await;
    let code = async || {
        let answer = setup.exchange(&setup.provider.id_token("llama-chat")).await;
        assert_eq!(answer.0, 403, "{}", answer.1);
        answer.1["code"].as_str().unwrap().to_owned()
    };
    setup.log_in_as("sub-1", "viliam", &["other"]);
    assert_eq!(code().await, "no-role");
    setup.log_in_as("sub-1", "two words", &[ADMIN]);
    assert_eq!(code().await, "bad-name");
    setup.add_user("viliam", Role::Admin).await;
    setup.log_in_as("sub-1", "viliam", &[ADMIN]);
    assert_eq!(code().await, "name-taken");
    assert_eq!(setup.user("viliam").await.oidc_sub, None);

    let db = &setup.server.app.db;
    db.remove_user("viliam").await.unwrap();
    setup.sso(None).await.token();
    db.set_user_disabled("viliam", true).await.unwrap();
    assert_eq!(code().await, "disabled");
}

#[tokio::test]
async fn tokens_are_exchanged_only_when_that_is_set_up() {
    let setup = Setup::with(|c| c.oidc.as_mut().unwrap().token_clients.clear()).await;
    let token = setup.provider.id_token("llama-chat");
    assert_eq!(setup.exchange(&token).await.0, 404);

    let dead = crate::testing::dead_url().await;
    let setup = Setup::with(|c| c.oidc.as_mut().unwrap().issuer = dead).await;
    let (status, body) = setup.exchange(&token).await;
    assert_eq!((status, &body["code"]), (502, &json!("unavailable")));
}

#[tokio::test]
async fn follows_new_keys_but_does_not_ask_for_them_all_the_time() {
    let setup = Setup::new().await;
    setup.sso(None).await.token();
    setup.sso(None).await.token();
    assert_eq!(setup.provider.lock().key_reads, 1);
    setup.provider.lock().signing_key = 1;
    for _ in 0..3 {
        assert_eq!(setup.sso(None).await, error("failed"));
    }
    assert_eq!(setup.provider.lock().key_reads, 1);

    setup.provider.lock().published = vec![0, 1];
    setup.server.app.oidc.as_ref().unwrap().age_keys().await;
    setup.sso(None).await.token();
    assert_eq!(setup.provider.lock().key_reads, 2);
}

#[tokio::test]
async fn a_user_moves_with_their_keys_and_limits() {
    let setup = Setup::new().await;
    let id = setup.add_user("viliam", Role::Standard).await;
    let token = setup.password_session("viliam").await;
    let me = setup.me(&token).await;
    assert_eq!((&me["sso"], &me["can_move"]), (&json!(false), &json!(true)));
    let request = setup.post("my/keys", &json!({"name": "mine"}));
    let response = request.bearer_auth(&token).send().await.unwrap();
    let key: Value = response.json().await.unwrap();
    let key = key["key"].as_str().unwrap();

    let (status, _) = setup.move_with(&token, json!({"current": "wrong"})).await;
    assert_eq!(status, 400);
    assert!(setup.provider.lock().accounts.is_empty());

    let (status, body) = setup.move_with(&token, json!({})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(setup.me(body["token"].as_str().unwrap()).await["sso"], true);
    let old = setup.get("me").bearer_auth(&token).send().await.unwrap();
    assert_eq!(old.status(), 401, "other sessions end");
    let account = setup.provider.lock().accounts["id-0"].clone();
    assert_eq!(account["email"], "viliam@example.com");
    assert_eq!(account["preferred_username"], "viliam");
    assert_eq!(account["password"], PASSWORD);
    assert_eq!(account["roles"], json!([STANDARD]));
    assert_eq!(setup.user("viliam").await.password_hash, "");
    assert_eq!(setup.password_login("viliam", PASSWORD).await.status(), 401);

    setup.log_in_as("id-0", "viliam", &[STANDARD]);
    let token = setup.sso(None).await.token();
    assert_eq!(setup.me(&token).await["id"], id);
    let models = setup.http.get(setup.server.url("/v1/models"));
    let models = models.bearer_auth(key).send().await.unwrap();
    assert_eq!(models.status(), 200);

    // There is no password to change any more.
    let (status, _) = setup.move_with(&token, json!({})).await;
    assert_eq!(status, 400);
    let change = json!({"current": "", "new": "another password"});
    let response = setup.post("password", &change).bearer_auth(&token);
    assert_eq!(response.send().await.unwrap().status(), 400);
}

#[tokio::test]
async fn an_interrupted_move_goes_on() {
    let setup = Setup::new().await;
    setup.add_user("viliam", Role::Admin).await;
    let token = setup.password_session("viliam").await;
    setup.provider.lock().min_password = 20;
    let (status, body) = setup.move_with(&token, json!({})).await;
    assert_eq!(status, 400);
    assert_eq!(body["error"], "Minimum password length is too short");
    // The password here works until the move is done.
    setup.password_session("viliam").await;

    let new = json!({"new": "a much longer password"});
    let (status, body) = setup.move_with(&token, new.clone()).await;
    assert_eq!(status, 200, "{body}");
    let inner = setup.provider.lock();
    assert_eq!(inner.accounts.len(), 1);
    assert_eq!(inner.accounts["id-0"]["password"], new["new"]);
}

#[tokio::test]
async fn a_login_at_the_provider_ends_an_interrupted_move() {
    let setup = Setup::new().await;
    let id = setup.add_user("viliam", Role::Admin).await;
    let token = setup.password_session("viliam").await;
    setup.provider.lock().min_password = 20;
    assert_eq!(setup.move_with(&token, json!({})).await.0, 400);
    // With the link in the email of the provider, for example.
    setup.log_in_as("id-0", "viliam", &[ADMIN]);
    assert_eq!(setup.me(&setup.sso(None).await.token()).await["id"], id);
    assert_eq!(setup.password_login("viliam", PASSWORD).await.status(), 401);
}

#[tokio::test]
async fn a_failed_move_changes_nothing() {
    let setup = Setup::new().await;
    setup.add_user("viliam", Role::Admin).await;
    let token = setup.password_session("viliam").await;
    setup.provider.lock().broken = true;
    assert_eq!(setup.move_with(&token, json!({})).await.0, 502);
    setup.provider.lock().broken = false;

    // The account of someone else with the same email stays as it is.
    let theirs = json!({"id": "id-9", "email": "viliam@example.com", "password": "theirs"});
    let accounts = HashMap::from([("id-9".to_owned(), theirs.clone())]);
    setup.provider.lock().accounts = accounts;
    assert_eq!(setup.move_with(&token, json!({})).await.0, 409);
    assert_eq!(setup.provider.lock().accounts["id-9"], theirs);
    assert_eq!(setup.user("viliam").await.oidc_sub, None);

    // Without the role, the user could not get in any more.
    setup.provider.lock().roles.clear();
    let email = json!({"email": "other+viliam@example.com"});
    let (status, body) = setup.move_with(&token, email.clone()).await;
    assert_eq!(status, 502);
    assert!(body["error"].as_str().unwrap().contains(ADMIN));
    setup.password_session("viliam").await;

    // An account that was deleted in the meantime is created again.
    setup.provider.lock().roles.push(ADMIN.into());
    setup.provider.lock().accounts.clear();
    assert_eq!(setup.move_with(&token, email.clone()).await.0, 409);
    assert_eq!(setup.move_with(&token, email).await.0, 200);
}

#[tokio::test]
async fn a_name_that_is_taken_at_the_provider_is_left_out() {
    let setup = Setup::new().await;
    setup.add_user("viliam", Role::Admin).await;
    let token = setup.password_session("viliam").await;
    let other = json!({"id": "x", "email": "x@example.com", "preferred_username": "viliam"});
    let accounts = HashMap::from([("x".to_owned(), other)]);
    setup.provider.lock().accounts = accounts;
    assert_eq!(setup.move_with(&token, json!({})).await.0, 200);
    let account = setup.provider.lock().accounts["id-1"].clone();
    assert!(account["preferred_username"].is_null());
}

#[tokio::test]
async fn a_user_connects_an_account_that_exists() {
    let setup = Setup::with(|c| c.oidc.as_mut().unwrap().rauthy_api_key = None).await;
    let id = setup.add_user("viliam", Role::Admin).await;
    let token = setup.password_session("viliam").await;
    let me = setup.me(&token).await;
    assert_eq!(
        (&me["can_connect"], &me["can_move"]),
        (&json!(true), &json!(false))
    );
    assert_eq!(setup.move_with(&token, json!({})).await.0, 404);

    let response = setup.get("oidc-login?connect=1").send().await.unwrap();
    assert_eq!(location(&response), "../?sso_error=not-logged-in");

    setup.log_in_as("sub-7", "vk", &[]);
    assert_eq!(setup.sso(Some(&token)).await, error("no-role"));
    assert!(!setup.user("viliam").await.is_sso());
    setup.log_in_as("sub-7", "vk", &[ADMIN]);
    assert_eq!(
        setup.me(&setup.sso(Some(&token)).await.token()).await["id"],
        id
    );
    assert_eq!(setup.password_login("viliam", PASSWORD).await.status(), 401);

    // One account is for one user.
    setup.add_user("lukas", Role::Admin).await;
    let token = setup.password_session("lukas").await;
    assert_eq!(setup.sso(Some(&token)).await, error("account-taken"));
    assert!(!setup.user("lukas").await.is_sso());
}

#[tokio::test]
async fn admins_cannot_change_what_the_provider_decides() {
    let setup = Setup::new().await;
    let admin = setup.sso(None).await.token();
    setup.log_in_as("sub-2", "lukas", &[STANDARD]);
    let id = setup.me(&setup.sso(None).await.token()).await["id"].clone();
    let patch = |fields: Value| {
        let url = setup.server.url(&format!("/admin/api/users/{id}"));
        setup
            .http
            .patch(url)
            .bearer_auth(&admin)
            .json(&fields)
            .send()
    };
    assert_eq!(patch(json!({"role": "admin"})).await.unwrap().status(), 400);
    assert_eq!(
        patch(json!({"max_slots": 1, "role": "standard"}))
            .await
            .unwrap()
            .status(),
        204
    );
    let body = json!({"password": PASSWORD});
    let request = setup.post(&format!("users/{id}/password"), &body);
    let response = request.bearer_auth(&admin).send().await.unwrap();
    assert_eq!(response.status(), 400);
    let users = setup.get("users").bearer_auth(&admin).send().await.unwrap();
    let users: Value = users.json().await.unwrap();
    assert!(
        users["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|user| user["sso"] == true)
    );

    // Limits survive a login with another role.
    setup.log_in_as("sub-2", "lukas", &[ADMIN]);
    setup.sso(None).await.token();
    let stored = setup.server.app.db.stored_config().await.unwrap();
    let lukas = stored
        .users
        .iter()
        .find(|user| user.username == "lukas")
        .unwrap();
    assert_eq!(
        (lukas.role, &lukas.limits["max_slots"]),
        (Role::Admin, &json!(1))
    );
}

#[tokio::test]
async fn passwords_work_while_the_provider_is_down() {
    let dead = crate::testing::dead_url().await;
    let setup = Setup::with(|c| c.oidc.as_mut().unwrap().issuer = dead).await;
    setup.add_user("viliam", Role::Admin).await;
    let token = setup.password_session("viliam").await;
    let response = setup.get("oidc-login").send().await.unwrap();
    assert_eq!(location(&response), "../?sso_error=unavailable");
    assert_eq!(setup.move_with(&token, json!({})).await.0, 502);
    setup.password_session("viliam").await;
}
