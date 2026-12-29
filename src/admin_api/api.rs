//! Connects the generated stubs of the admin API with their handlers.

use std::{net::SocketAddr, sync::Arc};

use axum::{
    Extension, Json,
    extract::{ConnectInfo, Path, Query, State},
    http::HeaderMap,
    response::{IntoResponse, Response},
};

use super::{
    AdminError, NewUser, UserChange, api_keys, diff, entities, history, my, overview, probe,
    session::{self, Session},
    settings, slots, sso, users,
};
use crate::{
    api::{
        Account, AccountPublic, Admin, BackendEventsQuery, ChangePasswordBody, CreateUserResponse,
        Created, ExchangeOidcTokenBody, ImportUserBody, ImportUserResponse, ListBackendsResponse,
        ListKeysResponse, ListMcpServersResponse, ListModelEntriesResponse,
        ListOpenrouterAccountsResponse, ListOwnKeysResponse, ListUsersResponse, LogStreamQuery,
        LoginBody, LoginOptionsResponse, LoginResponse, LogsQuery, LogsResponse, MeResponse,
        Monitoring, MoveToSsoBody, NewEntry, NewKey, OidcCallbackQuery, OidcLoginQuery,
        OwnPerformanceQuery, ResetBackendQuery, ResetKeyQuery, ResetMcpServerQuery,
        ResetModelQuery, ResetOpenrouterAccountQuery, ResetSettingsQuery, Server,
        SetUserPasswordBody, SignedIn, SlotUsageQuery, StatsQuery, SyncUsersResponse,
        TestMcpServerResponse, ThroughputQuery,
    },
    config::{Backend, McpServer, Model, OpenRouterAccount},
    db::Patch,
    state::App,
};

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl AccountPublic for Server {
    type Context = (ConnectInfo<SocketAddr>, HeaderMap);
    type Error = AdminError;

    async fn login(
        app: State<Arc<App>>,
        (peer, headers): Self::Context,
        body: Json<LoginBody>,
    ) -> Result<(HeaderMap, Json<LoginResponse>), AdminError> {
        session::login(app, peer, headers, body).await
    }

    async fn login_options(
        app: State<Arc<App>>,
        _: Self::Context,
    ) -> Result<Json<LoginOptionsResponse>, AdminError> {
        Ok(sso::options(&app))
    }

    async fn oidc_login(
        app: State<Arc<App>>,
        (_, headers): Self::Context,
        query: Query<OidcLoginQuery>,
    ) -> Response {
        sso::login(app, query, headers).await.into_response()
    }

    async fn exchange_oidc_token(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<ExchangeOidcTokenBody>,
    ) -> Result<Json<SignedIn>, AdminError> {
        sso::exchange(app, body).await
    }

    async fn oidc_callback(
        app: State<Arc<App>>,
        (_, headers): Self::Context,
        query: Query<OidcCallbackQuery>,
    ) -> Response {
        sso::callback(app, query, headers).await.into_response()
    }
}

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl Account for Server {
    type Context = Extension<Session>;
    type Error = AdminError;

    async fn me(
        app: State<Arc<App>>,
        session: Self::Context,
    ) -> Result<Json<MeResponse>, AdminError> {
        Ok(session::me(&app, session))
    }

    async fn change_password(
        app: State<Arc<App>>,
        session: Self::Context,
        body: Json<ChangePasswordBody>,
    ) -> Result<(HeaderMap, Json<SignedIn>), AdminError> {
        session::change_password(app, session, body).await
    }

    async fn move_to_sso(
        app: State<Arc<App>>,
        session: Self::Context,
        body: Json<MoveToSsoBody>,
    ) -> Result<(HeaderMap, Json<SignedIn>), AdminError> {
        sso::move_user(app, session, body).await
    }

    async fn logout(app: State<Arc<App>>, session: Self::Context) -> Response {
        session::logout(app, session).into_response()
    }

    async fn list_own_keys(
        app: State<Arc<App>>,
        session: Self::Context,
    ) -> Result<Json<ListOwnKeysResponse>, AdminError> {
        my::list(app, session).await
    }

    async fn create_own_key(
        app: State<Arc<App>>,
        session: Self::Context,
        body: Json<Patch>,
    ) -> Result<Created<NewKey>, AdminError> {
        my::create(app, session, body).await
    }

    async fn update_own_key(
        app: State<Arc<App>>,
        session: Self::Context,
        id: Path<String>,
        body: Json<Patch>,
    ) -> Response {
        my::update(app, session, id, body).await.into_response()
    }

    async fn delete_own_key(
        app: State<Arc<App>>,
        session: Self::Context,
        id: Path<String>,
    ) -> Response {
        my::delete(app, session, id).await.into_response()
    }

    async fn own_models(app: State<Arc<App>>, session: Self::Context) -> Response {
        my::models(app, session).into_response()
    }

    async fn own_performance(
        app: State<Arc<App>>,
        session: Self::Context,
        query: Query<OwnPerformanceQuery>,
    ) -> Response {
        my::performance(app, session, query).await.into_response()
    }
}

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl Admin for Server {
    type Context = Extension<Session>;
    type Error = AdminError;

    async fn list_backends(
        app: State<Arc<App>>,
        _: Self::Context,
    ) -> Result<Json<ListBackendsResponse>, AdminError> {
        let (items, deleted) = entities::list::<Backend>(&app);
        Ok(Json(ListBackendsResponse { items, deleted }))
    }

    async fn create_backend(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<Patch>,
    ) -> Result<Created<NewEntry>, AdminError> {
        entities::create::<Backend>(app, body).await
    }

    async fn update_backend(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        body: Json<Patch>,
    ) -> Response {
        entities::update::<Backend>(app, id, body)
            .await
            .into_response()
    }

    async fn delete_backend(app: State<Arc<App>>, _: Self::Context, id: Path<String>) -> Response {
        entities::delete::<Backend>(app, id).await.into_response()
    }

    async fn reset_backend(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        query: Query<ResetBackendQuery>,
    ) -> Response {
        entities::reset::<Backend>(app, id, query.0.field)
            .await
            .into_response()
    }

    async fn check_backend(app: State<Arc<App>>, _: Self::Context, id: Path<String>) -> Response {
        probe::check_backend(app, id).await.into_response()
    }

    async fn list_model_entries(
        app: State<Arc<App>>,
        _: Self::Context,
    ) -> Result<Json<ListModelEntriesResponse>, AdminError> {
        let (items, deleted) = entities::list::<Model>(&app);
        Ok(Json(ListModelEntriesResponse { items, deleted }))
    }

    async fn create_model(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<Patch>,
    ) -> Result<Created<NewEntry>, AdminError> {
        entities::create::<Model>(app, body).await
    }

    async fn update_model(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        body: Json<Patch>,
    ) -> Response {
        entities::update::<Model>(app, id, body)
            .await
            .into_response()
    }

    async fn delete_model(app: State<Arc<App>>, _: Self::Context, id: Path<String>) -> Response {
        entities::delete::<Model>(app, id).await.into_response()
    }

    async fn reset_model(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        query: Query<ResetModelQuery>,
    ) -> Response {
        entities::reset::<Model>(app, id, query.0.field)
            .await
            .into_response()
    }

    async fn list_openrouter_accounts(
        app: State<Arc<App>>,
        _: Self::Context,
    ) -> Result<Json<ListOpenrouterAccountsResponse>, AdminError> {
        let (items, deleted) = entities::list::<OpenRouterAccount>(&app);
        Ok(Json(ListOpenrouterAccountsResponse { items, deleted }))
    }

    async fn create_openrouter_account(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<Patch>,
    ) -> Result<Created<NewEntry>, AdminError> {
        entities::create::<OpenRouterAccount>(app, body).await
    }

    async fn update_openrouter_account(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        body: Json<Patch>,
    ) -> Response {
        entities::update::<OpenRouterAccount>(app, id, body)
            .await
            .into_response()
    }

    async fn delete_openrouter_account(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
    ) -> Response {
        entities::delete::<OpenRouterAccount>(app, id)
            .await
            .into_response()
    }

    async fn reset_openrouter_account(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        query: Query<ResetOpenrouterAccountQuery>,
    ) -> Response {
        entities::reset::<OpenRouterAccount>(app, id, query.0.field)
            .await
            .into_response()
    }

    async fn test_openrouter_account(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
    ) -> Response {
        probe::test_openrouter(app, id).await.into_response()
    }

    async fn list_mcp_servers(
        app: State<Arc<App>>,
        _: Self::Context,
    ) -> Result<Json<ListMcpServersResponse>, AdminError> {
        let (items, deleted) = entities::list::<McpServer>(&app);
        Ok(Json(ListMcpServersResponse { items, deleted }))
    }

    async fn create_mcp_server(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<Patch>,
    ) -> Result<Created<NewEntry>, AdminError> {
        entities::create::<McpServer>(app, body).await
    }

    async fn update_mcp_server(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        body: Json<Patch>,
    ) -> Response {
        entities::update::<McpServer>(app, id, body)
            .await
            .into_response()
    }

    async fn delete_mcp_server(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
    ) -> Response {
        entities::delete::<McpServer>(app, id).await.into_response()
    }

    async fn reset_mcp_server(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        query: Query<ResetMcpServerQuery>,
    ) -> Response {
        entities::reset::<McpServer>(app, id, query.0.field)
            .await
            .into_response()
    }

    async fn test_mcp_server(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
    ) -> Result<Json<TestMcpServerResponse>, AdminError> {
        probe::test_mcp_server(app, id).await
    }

    async fn list_keys(
        app: State<Arc<App>>,
        _: Self::Context,
    ) -> Result<Json<ListKeysResponse>, AdminError> {
        api_keys::list(app).await
    }

    async fn create_key(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<Patch>,
    ) -> Result<Created<NewKey>, AdminError> {
        api_keys::create(app, body).await
    }

    async fn update_key(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        body: Json<Patch>,
    ) -> Response {
        api_keys::update(app, id, body).await.into_response()
    }

    async fn delete_key(app: State<Arc<App>>, _: Self::Context, id: Path<String>) -> Response {
        api_keys::delete(app, id).await.into_response()
    }

    async fn reset_key(
        app: State<Arc<App>>,
        _: Self::Context,
        id: Path<String>,
        query: Query<ResetKeyQuery>,
    ) -> Response {
        api_keys::reset(app, id, query.0.field)
            .await
            .into_response()
    }

    async fn list_users(
        app: State<Arc<App>>,
        _: Self::Context,
    ) -> Result<Json<ListUsersResponse>, AdminError> {
        users::list(app).await
    }

    async fn create_user(
        app: State<Arc<App>>,
        session: Self::Context,
        body: Json<NewUser>,
    ) -> Result<Created<CreateUserResponse>, AdminError> {
        users::create(app, session, body).await
    }

    async fn sync_users(
        app: State<Arc<App>>,
        session: Self::Context,
    ) -> Result<Json<SyncUsersResponse>, AdminError> {
        sso::sync(app, session).await
    }

    async fn import_user(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<ImportUserBody>,
    ) -> Result<Created<ImportUserResponse>, AdminError> {
        sso::import(app, body).await
    }

    async fn update_user(
        app: State<Arc<App>>,
        session: Self::Context,
        id: Path<i64>,
        body: Json<UserChange>,
    ) -> Response {
        users::update(app, session, id, body).await.into_response()
    }

    async fn delete_user(app: State<Arc<App>>, session: Self::Context, id: Path<i64>) -> Response {
        users::delete(app, session, id).await.into_response()
    }

    async fn set_user_password(
        app: State<Arc<App>>,
        session: Self::Context,
        id: Path<i64>,
        body: Json<SetUserPasswordBody>,
    ) -> Response {
        users::set_password(app, session, id, body)
            .await
            .into_response()
    }

    async fn get_settings(app: State<Arc<App>>, _: Self::Context) -> Response {
        settings::get(app).into_response()
    }

    async fn update_settings(
        app: State<Arc<App>>,
        _: Self::Context,
        body: Json<Patch>,
    ) -> Response {
        settings::update(app, body).await.into_response()
    }

    async fn reset_settings(
        app: State<Arc<App>>,
        _: Self::Context,
        query: Query<ResetSettingsQuery>,
    ) -> Response {
        settings::reset(app, query).await.into_response()
    }

    async fn effective_config(app: State<Arc<App>>, _: Self::Context) -> Response {
        settings::effective(app).into_response()
    }

    async fn config_diff(app: State<Arc<App>>, _: Self::Context) -> Response {
        diff::get(app).await.into_response()
    }
}

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl Monitoring for Server {
    type Context = (Extension<Session>, HeaderMap);
    type Error = AdminError;

    async fn overview(app: State<Arc<App>>, _: Self::Context) -> Response {
        overview::get(app).into_response()
    }

    async fn overview_events(app: State<Arc<App>>, (session, _): Self::Context) -> Response {
        overview::events(app, session).into_response()
    }

    async fn stats(app: State<Arc<App>>, _: Self::Context, query: Query<StatsQuery>) -> Response {
        history::stats(app, query).await.into_response()
    }

    async fn throughput(
        app: State<Arc<App>>,
        _: Self::Context,
        query: Query<ThroughputQuery>,
    ) -> Response {
        history::throughput(app, query).await.into_response()
    }

    async fn slot_usage(
        app: State<Arc<App>>,
        _: Self::Context,
        query: Query<SlotUsageQuery>,
    ) -> Response {
        slots::history(app, query).await.into_response()
    }

    async fn live_slot_usage(app: State<Arc<App>>, _: Self::Context) -> Response {
        slots::live(app).into_response()
    }

    async fn logs(
        app: State<Arc<App>>,
        _: Self::Context,
        query: Query<LogsQuery>,
    ) -> Result<Json<LogsResponse>, AdminError> {
        history::logs(app, query).await
    }

    async fn log_stream(
        app: State<Arc<App>>,
        (session, headers): Self::Context,
        query: Query<LogStreamQuery>,
    ) -> Response {
        history::log_stream(app, session, headers, query)
            .await
            .into_response()
    }

    async fn backend_events(
        app: State<Arc<App>>,
        _: Self::Context,
        query: Query<BackendEventsQuery>,
    ) -> Response {
        history::backend_events(app, query).await.into_response()
    }
}
