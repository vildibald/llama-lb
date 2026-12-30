//! Connects the generated stubs of the client API with their handlers.

use std::sync::Arc;

use axum::{
    body::Body,
    extract::{ConnectInfo, FromRequestParts, OriginalUri, Path, Query, Request, State},
    http::request::Parts,
    response::{IntoResponse, Response},
};

use super::{
    ListItemsQuery, comfyui, containers, files,
    forward::{self, Endpoint},
    mcp, media, vector_stores, videos,
};
use crate::{
    api::{
        Client, ClientPublic, Containers, Conversations, DownloadVideoQuery, Files,
        ListVideosQuery, Responses, Server, VectorStores,
    },
    config::Api,
    install,
    router::EndpointKind,
    state::App,
};

/// An extractor that a single operation needs besides those of its stub.
async fn extract<T: FromRequestParts<Arc<App>>>(
    app: &State<Arc<App>>,
    parts: &mut Parts,
) -> Result<T, Response> {
    T::from_request_parts(parts, &app.0)
        .await
        .map_err(IntoResponse::into_response)
}

const fn endpoint(path: &'static str, api: Api, takes_slot: bool, kind: EndpointKind) -> Endpoint {
    Endpoint {
        path,
        api,
        kind,
        takes_slot,
    }
}

async fn forward(
    State(app): State<Arc<App>>,
    parts: Parts,
    body: Body,
    endpoint: Endpoint,
) -> Response {
    forward::handle(&app, endpoint, &parts.headers, body).await
}

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl ClientPublic for Server {
    type Context = ();

    async fn healthz(_: State<Arc<App>>, (): ()) -> Response {
        "ok".into_response()
    }
}

// Some answers need no waiting, but the stubs are async.
#[allow(clippy::unused_async_trait_impl)]
impl Client for Server {
    type Context = Parts;

    async fn install_script(
        app: State<Arc<App>>,
        mut parts: Parts,
        tool: Path<String>,
    ) -> Response {
        match extract::<ConnectInfo<_>>(&app, &mut parts).await {
            Ok(peer) => install::install(app, peer, &parts.headers, tool),
            Err(rejection) => rejection,
        }
    }

    async fn list_models(app: State<Arc<App>>, parts: Parts) -> Response {
        super::models(app, &parts.headers)
    }

    async fn create_chat_completion(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint(
            "/v1/chat/completions",
            Api::OpenAi,
            true,
            EndpointKind::ChatCompletions,
        );
        forward(app, parts, body, endpoint).await
    }

    async fn create_completion(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint(
            "/v1/completions",
            Api::OpenAi,
            true,
            EndpointKind::Completions,
        );
        forward(app, parts, body, endpoint).await
    }

    async fn create_embedding(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint(
            "/v1/embeddings",
            Api::Embeddings,
            true,
            EndpointKind::Embeddings,
        );
        forward(app, parts, body, endpoint).await
    }

    async fn generate_image(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        media::images(app, "/v1/images/generations", parts.headers, body).await
    }

    async fn edit_image(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        media::images(app, "/v1/images/edits", parts.headers, body).await
    }

    async fn mask_image(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        media::images(app, "/v1/images/mask", parts.headers, body).await
    }

    async fn list_videos(
        app: State<Arc<App>>,
        parts: Parts,
        query: Query<ListVideosQuery>,
    ) -> Response {
        videos::list(app, query, parts.headers).await
    }

    async fn create_video(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        videos::create(app, parts.headers, body).await
    }

    async fn get_video(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        videos::show(app, id, parts.headers).await
    }

    async fn delete_video(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        videos::delete(app, id, parts.headers).await
    }

    async fn download_video(
        app: State<Arc<App>>,
        parts: Parts,
        id: Path<String>,
        query: Query<DownloadVideoQuery>,
    ) -> Response {
        videos::content(app, id, query, parts.headers).await
    }

    async fn list_loras(app: State<Arc<App>>, mut parts: Parts) -> Response {
        match extract(&app, &mut parts).await {
            Ok(query) => media::loras(app, query, parts.headers).await,
            Err(rejection) => rejection,
        }
    }

    async fn read_comfyui(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        Self::write_comfyui(app, parts, path, Body::empty()).await
    }

    async fn write_comfyui(
        app: State<Arc<App>>,
        mut parts: Parts,
        path: Path<(String, String)>,
        body: Body,
    ) -> Response {
        match extract::<OriginalUri>(&app, &mut parts).await {
            Ok(uri) => comfyui::handle(app, path, uri, parts.method, parts.headers, body).await,
            Err(rejection) => rejection,
        }
    }

    async fn connect_comfyui(
        app: State<Arc<App>>,
        mut parts: Parts,
        model: Path<String>,
    ) -> Response {
        match extract(&app, &mut parts).await {
            Ok((uri, upgrade)) => comfyui::socket(app, model, uri, parts.headers, upgrade).await,
            Err(rejection) => rejection,
        }
    }

    async fn connect_comfyui_api(
        app: State<Arc<App>>,
        parts: Parts,
        model: Path<String>,
    ) -> Response {
        Self::connect_comfyui(app, parts, model).await
    }

    async fn serve_mcp(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        mcp::serve(app, Request::from_parts(parts, body)).await
    }

    async fn download_mcp_file(app: State<Arc<App>>, _: Parts, token: Path<String>) -> Response {
        mcp::files::download(app, token).await
    }

    async fn upload_mcp_file(
        app: State<Arc<App>>,
        _: Parts,
        token: Path<String>,
        body: Body,
    ) -> Response {
        mcp::files::upload(app, token, body).await
    }

    async fn create_message(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint("/v1/messages", Api::Anthropic, true, EndpointKind::Messages);
        forward(app, parts, body, endpoint).await
    }

    async fn count_message_tokens(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint(
            "/v1/messages/count_tokens",
            Api::Anthropic,
            false,
            EndpointKind::CountTokens,
        );
        forward(app, parts, body, endpoint).await
    }
}

impl Responses for Server {
    type Context = Parts;

    async fn create_response(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint(
            "/v1/responses",
            Api::Responses,
            true,
            EndpointKind::Responses,
        );
        forward(app, parts, body, endpoint).await
    }

    async fn count_input_tokens(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint(
            "/v1/responses/input_tokens",
            Api::Responses,
            false,
            EndpointKind::ResponsesInputTokens,
        );
        forward(app, parts, body, endpoint).await
    }

    async fn compact_response(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        let endpoint = endpoint(
            "/v1/responses/compact",
            Api::Responses,
            true,
            EndpointKind::ResponsesCompact,
        );
        forward(app, parts, body, endpoint).await
    }

    async fn get_response(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        super::get_response(app, parts.headers, id).await
    }

    async fn delete_response(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        super::delete_response(app, parts.headers, id).await
    }

    async fn list_input_items(
        app: State<Arc<App>>,
        mut parts: Parts,
        id: Path<String>,
    ) -> Response {
        match extract::<Query<ListItemsQuery>>(&app, &mut parts).await {
            Ok(query) => super::input_items(app, parts.headers, id, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn cancel_response(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        super::cancel_response(app, parts.headers, id).await
    }
}

impl Conversations for Server {
    type Context = Parts;

    async fn list_conversations(app: State<Arc<App>>, mut parts: Parts) -> Response {
        match extract::<Query<ListItemsQuery>>(&app, &mut parts).await {
            Ok(query) => super::list_conversations(app, parts.headers, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn create_conversation(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        super::create_conversation(app, parts.headers, body).await
    }

    async fn get_conversation(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        super::get_conversation(app, parts.headers, id).await
    }

    async fn update_conversation(
        app: State<Arc<App>>,
        parts: Parts,
        id: Path<String>,
        body: Body,
    ) -> Response {
        super::update_conversation(app, parts.headers, id, body).await
    }

    async fn delete_conversation(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        super::delete_conversation(app, parts.headers, id).await
    }

    async fn list_conversation_items(
        app: State<Arc<App>>,
        mut parts: Parts,
        id: Path<String>,
    ) -> Response {
        match extract::<Query<ListItemsQuery>>(&app, &mut parts).await {
            Ok(query) => super::list_conversation_items(app, parts.headers, id, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn add_conversation_item(
        app: State<Arc<App>>,
        parts: Parts,
        id: Path<String>,
        body: Body,
    ) -> Response {
        super::add_conversation_item(app, parts.headers, id, body).await
    }

    async fn get_conversation_item(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        super::get_conversation_item(app, parts.headers, path).await
    }

    async fn delete_conversation_item(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        super::delete_conversation_item(app, parts.headers, path).await
    }
}

impl Files for Server {
    type Context = Parts;

    async fn list_files(app: State<Arc<App>>, mut parts: Parts) -> Response {
        match extract::<Query<files::ListQuery>>(&app, &mut parts).await {
            Ok(query) => files::list(app, parts.headers, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn upload_file(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        files::upload(app, parts.headers, body).await
    }

    async fn get_file(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        files::get(app, parts.headers, id).await
    }

    async fn delete_file(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        files::delete(app, parts.headers, id).await
    }

    async fn download_file(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        files::download(app, parts.headers, id).await
    }
}

impl VectorStores for Server {
    type Context = Parts;

    async fn list_vector_stores(app: State<Arc<App>>, mut parts: Parts) -> Response {
        match extract::<Query<ListItemsQuery>>(&app, &mut parts).await {
            Ok(query) => vector_stores::list(app, parts.headers, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn create_vector_store(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        vector_stores::create(app, parts.headers, body).await
    }

    async fn get_vector_store(app: State<Arc<App>>, parts: Parts, path: Path<String>) -> Response {
        vector_stores::get(app, parts.headers, path).await
    }

    async fn update_vector_store(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<String>,
        body: Body,
    ) -> Response {
        vector_stores::update(app, parts.headers, path, body).await
    }

    async fn delete_vector_store(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<String>,
    ) -> Response {
        vector_stores::delete(app, parts.headers, path).await
    }

    async fn search_vector_store(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<String>,
        body: Body,
    ) -> Response {
        vector_stores::find(app, parts.headers, path, body).await
    }

    async fn list_vector_store_files(
        app: State<Arc<App>>,
        mut parts: Parts,
        path: Path<String>,
    ) -> Response {
        match extract::<Query<vector_stores::FilesQuery>>(&app, &mut parts).await {
            Ok(query) => vector_stores::list_files(app, parts.headers, path, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn add_vector_store_file(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<String>,
        body: Body,
    ) -> Response {
        vector_stores::add_file(app, parts.headers, path, body).await
    }

    async fn get_vector_store_file(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        vector_stores::get_file(app, parts.headers, path).await
    }

    async fn update_vector_store_file(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
        body: Body,
    ) -> Response {
        vector_stores::update_file(app, parts.headers, path, body).await
    }

    async fn remove_vector_store_file(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        vector_stores::remove_file(app, parts.headers, path).await
    }

    async fn get_vector_store_file_content(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        vector_stores::file_content(app, parts.headers, path).await
    }

    async fn create_vector_store_file_batch(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<String>,
        body: Body,
    ) -> Response {
        vector_stores::create_batch(app, parts.headers, path, body).await
    }

    async fn get_vector_store_file_batch(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        vector_stores::get_batch(app, parts.headers, path).await
    }

    async fn cancel_vector_store_file_batch(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        vector_stores::cancel_batch(app, parts.headers, path).await
    }

    async fn list_vector_store_file_batch_files(
        app: State<Arc<App>>,
        mut parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        match extract::<Query<vector_stores::FilesQuery>>(&app, &mut parts).await {
            Ok(query) => vector_stores::list_batch_files(app, parts.headers, path, query).await,
            Err(rejection) => rejection,
        }
    }
}

impl Containers for Server {
    type Context = Parts;

    async fn list_containers(app: State<Arc<App>>, mut parts: Parts) -> Response {
        match extract::<Query<ListItemsQuery>>(&app, &mut parts).await {
            Ok(query) => containers::list(app, parts.headers, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn create_container(app: State<Arc<App>>, parts: Parts, body: Body) -> Response {
        containers::create(app, parts.headers, body).await
    }

    async fn get_container(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        containers::get(app, parts.headers, id).await
    }

    async fn delete_container(app: State<Arc<App>>, parts: Parts, id: Path<String>) -> Response {
        containers::delete(app, parts.headers, id).await
    }

    async fn list_container_files(
        app: State<Arc<App>>,
        mut parts: Parts,
        id: Path<String>,
    ) -> Response {
        match extract::<Query<ListItemsQuery>>(&app, &mut parts).await {
            Ok(query) => containers::list_files(app, parts.headers, id, query).await,
            Err(rejection) => rejection,
        }
    }

    async fn create_container_file(
        app: State<Arc<App>>,
        parts: Parts,
        id: Path<String>,
        body: Body,
    ) -> Response {
        containers::create_file(app, parts.headers, id, body).await
    }

    async fn get_container_file(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        containers::get_file(app, parts.headers, path).await
    }

    async fn delete_container_file(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        containers::delete_file(app, parts.headers, path).await
    }

    async fn download_container_file(
        app: State<Arc<App>>,
        parts: Parts,
        path: Path<(String, String)>,
    ) -> Response {
        containers::download(app, parts.headers, path).await
    }
}
