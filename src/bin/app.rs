use anyhow::Context;
use aws_config::BehaviorVersion;
use aws_sdk_s3::{
    error::{ProvideErrorMetadata, SdkError},
    presigning::PresigningConfig,
    types::MetadataDirective,
};
use axum::{
    Json, Router,
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Redirect, Response},
    routing::{get, patch, post},
};
use chrono::Utc;
use ig_queue::{
    config,
    session::{self, Sessions},
    store::{Account, Folder, Image, MAIN, Store},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

const MAX_IMAGE_BYTES: i64 = 20 * 1024 * 1024;
const MAX_THUMB_BYTES: i64 = 300 * 1024;
const MAX_NAME: usize = 200;
/// Instagram's own caption limit.
const MAX_CAPTION: usize = 2200;
/// Of folders and accounts.
const MAX_SHORT_NAME: usize = 40;
const PAGE: &str = include_str!("../../ui/index.html");
const ICON: &str = include_str!("../../ui/icon.svg");
/// The user guide. Its pictures are made with sample data.
const GUIDE: &str = include_str!("../../ui/guia/index.html");
macro_rules! pictures {
    ($($name:literal),* $(,)?) => { &[$(($name, include_bytes!(concat!("../../ui/guia/", $name)))),*] };
}
const GUIDE_PICTURES: &[(&str, &[u8])] = pictures![
    "carpeta-editar.jpg",
    "carpeta.jpg",
    "cola-abrir.jpg",
    "cola-carpeta.jpg",
    "cola.jpg",
    "confirmar.jpg",
    "cuenta-boton.jpg",
    "cuenta-datos.jpg",
    "cuentas-nueva.jpg",
    "cuentas.jpg",
    "editar.jpg",
    "entrar.jpg",
    "historial.jpg",
    "mover.jpg",
    "orden.jpg",
    "subiendo.jpg",
    "subir.jpg",
];

/// The history shows this many images. Older ones stay in the table.
const HISTORY: i32 = 30;

struct App {
    store: Store,
    s3: aws_sdk_s3::Client,
    bucket: String,
    ses: aws_sdk_sesv2::Client,
    main_email: String,
    sessions: Sessions,
}

/// The account a request is about: `?account=<id>`. Without it, the main one.
#[derive(Deserialize)]
struct Scope {
    #[serde(default = "main_account")]
    account: String,
}

fn main_account() -> String {
    MAIN.into()
}

type Ctx = State<Arc<App>>;

enum ApiError {
    Bad(StatusCode, &'static str),
    Internal(anyhow::Error),
}

impl<E: Into<anyhow::Error>> From<E> for ApiError {
    fn from(e: E) -> Self {
        Self::Internal(e.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (code, msg) = match self {
            Self::Bad(code, msg) => (code, msg),
            Self::Internal(e) => {
                tracing::error!("{e:#}");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Algo ha fallado. Revisa los registros.",
                )
            }
        };
        (code, Json(json!({ "error": msg }))).into_response()
    }
}

type Api<T = Json<Value>> = Result<T, ApiError>;

fn bad<T>(msg: &'static str) -> Api<T> {
    Err(ApiError::Bad(StatusCode::BAD_REQUEST, msg))
}

const GONE: ApiError = ApiError::Bad(
    StatusCode::CONFLICT,
    "Esa imagen ya se ha enviado o eliminado.",
);

impl App {
    async fn get_url(&self, key: &str) -> anyhow::Result<String> {
        let ttl = PresigningConfig::expires_in(Duration::from_secs(3600))?;
        Ok(self
            .s3
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .presigned(ttl)
            .await?
            .uri()
            .to_string())
    }

    /// Type and length are part of the signature, so S3 rejects anything else.
    async fn put_url(&self, key: &str, content_type: &str, size: i64) -> anyhow::Result<String> {
        let ttl = PresigningConfig::expires_in(Duration::from_secs(900))?;
        let req = self
            .s3
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .content_length(size)
            .presigned(ttl)
            .await?;
        Ok(req.uri().to_string())
    }

    async fn view(&self, images: Vec<Image>) -> anyhow::Result<Vec<Value>> {
        let mut out = Vec::with_capacity(images.len());
        for i in images {
            out.push(json!({
                "id": i.id,
                "name": i.name,
                "caption": i.caption,
                "folder": i.folder,
                "sent_at": i.sent_at,
                "thumb": self.get_url(&i.thumb_key).await?,
                "full": self.get_url(&i.s3_key).await?,
            }));
        }
        Ok(out)
    }

    async fn account(&self, id: &str) -> Api<Account> {
        self.store
            .accounts(&self.main_email)
            .await?
            .into_iter()
            .find(|a| a.id == id)
            .ok_or(NO_ACCOUNT)
    }

    /// Whether AWS lets the app send to and from an address: its owner has clicked the link in AWS's email.
    /// None if there's no way to know.
    async fn confirmed(&self, email: &str) -> Option<bool> {
        match self
            .ses
            .get_email_identity()
            .email_identity(email)
            .send()
            .await
        {
            Ok(r) => Some(r.verified_for_sending_status()),
            Err(e)
                if e.as_service_error()
                    .is_some_and(|e| e.is_not_found_exception()) =>
            {
                Some(false)
            }
            Err(e) => {
                tracing::warn!("could not check an address: {}", code(&e));
                None
            }
        }
    }

    /// Makes AWS send the email with the link, again if it was already sent.
    async fn ask_confirmation(&self, email: &str) -> Api<()> {
        if self.confirmed(email).await == Some(true) {
            return Ok(());
        }
        // AWS only sends it when the address is new.
        if let Err(e) = self
            .ses
            .delete_email_identity()
            .email_identity(email)
            .send()
            .await
            && !e
                .as_service_error()
                .is_some_and(|e| e.is_not_found_exception())
        {
            return Err(ses_error(&e));
        }
        self.ses
            .create_email_identity()
            .email_identity(email)
            .send()
            .await
            .map_err(|e| ses_error(&e))?;
        Ok(())
    }

    /// Creates an account or changes one.
    async fn save_account(&self, id: String, e: AccountEdit) -> Api<()> {
        let (name, email) = (e.name.trim(), e.email.trim());
        if !short_name(name) {
            return bad("El nombre de la cuenta debe tener entre 1 y 40 caracteres.");
        }
        if !looks_like_email(email) {
            return bad("Esa dirección de correo no es válida.");
        }
        let accounts = self.store.accounts(&self.main_email).await?;
        if accounts
            .iter()
            .any(|a| a.id != id && a.name.to_lowercase() == name.to_lowercase())
        {
            return bad("Ya hay una cuenta con ese nombre.");
        }
        if !accounts.iter().any(|a| a.id == id && a.email == email) {
            self.ask_confirmation(email).await?;
        }
        self.store
            .save_account(&Account {
                id,
                name: name.into(),
                email: email.into(),
            })
            .await?;
        Ok(())
    }

    async fn check_folder(&self, account: &str, id: &str) -> Api<()> {
        self.account(account).await?;
        if self
            .store
            .folders(account)
            .await?
            .iter()
            .any(|f| f.id == id)
        {
            Ok(())
        } else {
            Err(NO_FOLDER)
        }
    }

    /// Creates a folder or renames one.
    async fn save_folder(&self, account: &str, id: String, e: FolderEdit) -> Api<()> {
        let name = e.name.trim();
        if !short_name(name) {
            return bad("El nombre de la carpeta debe tener entre 1 y 40 caracteres.");
        }
        if self
            .store
            .folders(account)
            .await?
            .iter()
            .any(|f| f.id != id && f.name.to_lowercase() == name.to_lowercase())
        {
            return bad("Ya hay una carpeta con ese nombre.");
        }
        self.store
            .save_folder(
                account,
                &Folder {
                    id,
                    name: name.into(),
                },
            )
            .await?;
        Ok(())
    }

    /// Uploads land in incoming/, which expires after a day. Saving moves them out.
    async fn promote(&self, from: &str, to: &str, content_type: &str) -> anyhow::Result<()> {
        self.s3
            .copy_object()
            .bucket(&self.bucket)
            .copy_source(format!("{}/{from}", self.bucket))
            .key(to)
            .metadata_directive(MetadataDirective::Replace)
            .content_type(content_type)
            .send()
            .await
            .with_context(|| format!("copying {from}"))?;
        Ok(())
    }
}

const NO_FOLDER: ApiError = ApiError::Bad(
    StatusCode::CONFLICT,
    "Esa carpeta ya no existe. Recarga la página.",
);

const NO_ACCOUNT: ApiError = ApiError::Bad(
    StatusCode::CONFLICT,
    "Esa cuenta ya no existe. Recarga la página.",
);

fn short_name(name: &str) -> bool {
    (1..=MAX_SHORT_NAME).contains(&name.chars().count()) && !name.chars().any(char::is_control)
}

/// A rough check: the owner has to click a link anyway.
fn looks_like_email(email: &str) -> bool {
    let Some((user, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= 254
        && email
            .chars()
            .all(|c| c.is_ascii_graphic() && !"<>()[],;:\\\"/*".contains(c))
        && !user.is_empty()
        && !domain.contains('@')
        && domain.split('.').count() > 1
        && domain.split('.').all(|part| !part.is_empty())
}

fn code<E: ProvideErrorMetadata, R>(e: &SdkError<E, R>) -> &str {
    e.code().unwrap_or("no answer")
}

fn ses_error<E: ProvideErrorMetadata, R>(e: &SdkError<E, R>) -> ApiError {
    // The message can hold the address, so only the code is logged.
    tracing::error!("SES: {}", code(e));
    ApiError::Bad(
        StatusCode::BAD_GATEWAY,
        match code(e) {
            "AccessDeniedException" | "AccessDenied" => {
                "Falta un permiso en AWS para añadir correos. Mira infra/README.md."
            }
            "BadRequestException" => "AWS no acepta esa dirección de correo.",
            _ => "AWS no ha podido enviar el correo de confirmación. Inténtalo más tarde.",
        },
    )
}

fn check_length(text: &str) -> Api<()> {
    if text.chars().count() > MAX_CAPTION {
        return bad("El texto supera el límite de Instagram de 2200 caracteres.");
    }
    Ok(())
}

fn check_text(name: &str, caption: &str) -> Api<()> {
    if name.is_empty() || name.chars().count() > MAX_NAME {
        return bad("El nombre debe tener entre 1 y 200 caracteres.");
    }
    if name.chars().any(char::is_control) {
        return bad("El nombre contiene caracteres no permitidos.");
    }
    check_length(caption)
}

fn image_type(t: &str) -> bool {
    matches!(t, "image/jpeg" | "image/png" | "image/webp")
}

fn page(html: &'static str) -> impl IntoResponse {
    let headers = [
        (header::CACHE_CONTROL, "no-cache"),
        (header::X_FRAME_OPTIONS, "DENY"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::REFERRER_POLICY, "no-referrer"),
    ];
    (headers, Html(html))
}

/// The service worker. The version makes browsers install it again when the page changes.
async fn guide_picture(Path(name): Path<String>) -> Response {
    match GUIDE_PICTURES.iter().find(|(n, _)| *n == name) {
        Some((_, bytes)) => file("image/jpeg", bytes).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn worker() -> impl IntoResponse {
    let version = hex::encode(
        Sha256::new()
            .chain_update(PAGE)
            .chain_update(ICON)
            .finalize(),
    );
    let headers = [
        (header::CONTENT_TYPE, "text/javascript; charset=utf-8"),
        (header::CACHE_CONTROL, "no-cache"),
    ];
    (
        headers,
        include_str!("../../ui/sw.js")
            .replace("shell-VERSION", &format!("shell-{}", &version[..16])),
    )
}

fn file(content_type: &'static str, body: &'static [u8]) -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "max-age=86400"),
        ],
        body,
    )
}

#[derive(Deserialize)]
struct Login {
    password: String,
}

fn cookie(value: &str, max_age: i64) -> [(header::HeaderName, String); 1] {
    let c = format!(
        "{}={value}; Path=/; Max-Age={max_age}; HttpOnly; Secure; SameSite=Strict",
        session::COOKIE
    );
    [(header::SET_COOKIE, c)]
}

async fn login(State(app): Ctx, Json(body): Json<Login>) -> Response {
    if app.sessions.password_ok(&body.password) {
        let token = app.sessions.issue(Utc::now().timestamp());
        return (cookie(&token, session::TTL_SECS), Json(json!({}))).into_response();
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    ApiError::Bad(StatusCode::UNAUTHORIZED, "Contraseña incorrecta.").into_response()
}

async fn logout() -> impl IntoResponse {
    (cookie("", 0), Json(json!({})))
}

async fn require_login(State(app): Ctx, headers: HeaderMap, req: Request, next: Next) -> Response {
    let now = Utc::now().timestamp();
    let ok = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().split_once('='))
        .any(|(k, v)| k == session::COOKIE && app.sessions.valid(v, now));
    if ok {
        next.run(req).await
    } else {
        ApiError::Bad(StatusCode::UNAUTHORIZED, "Inicia sesión primero.").into_response()
    }
}

async fn accounts(State(app): Ctx) -> Api {
    let accounts = app.store.accounts(&app.main_email).await?;
    let mut out = vec![];
    for a in accounts {
        out.push(json!({ "id": a.id, "name": a.name, "email": a.email, "confirmed": app.confirmed(&a.email).await }));
    }
    Ok(Json(json!({ "accounts": out })))
}

#[derive(Deserialize)]
struct AccountEdit {
    name: String,
    email: String,
}

async fn create_account(State(app): Ctx, Json(e): Json<AccountEdit>) -> Api {
    let id = Uuid::new_v4().to_string();
    app.save_account(id.clone(), e).await?;
    Ok(Json(json!({ "id": id })))
}

async fn edit_account(State(app): Ctx, Path(id): Path<String>, Json(e): Json<AccountEdit>) -> Api {
    app.account(&id).await?;
    app.save_account(id, e).await?;
    Ok(Json(json!({})))
}

async fn remove_account(State(app): Ctx, Path(id): Path<Uuid>) -> Api {
    let id = app.account(&id.to_string()).await?.id;
    for f in app.store.folders(&id).await? {
        if app.store.pending_count(&f.id).await? > 0 {
            return bad("Esta cuenta tiene imágenes en la cola. Elimínalas antes.");
        }
    }
    app.store.delete_account(&id).await?;
    Ok(Json(json!({})))
}

async fn resend_confirmation(State(app): Ctx, Path(id): Path<String>) -> Api {
    app.ask_confirmation(&app.account(&id).await?.email).await?;
    Ok(Json(json!({})))
}

async fn queue(State(app): Ctx, Query(scope): Query<Scope>) -> Api {
    let mut folders = vec![];
    for f in app.store.folders(&scope.account).await? {
        let images = app.view(app.store.queue(&f.id).await?).await?;
        folders.push(json!({ "id": f.id, "name": f.name, "images": images }));
    }
    Ok(Json(json!({ "folders": folders })))
}

async fn history(State(app): Ctx, Query(scope): Query<Scope>) -> Api {
    let images = app
        .view(app.store.history(&scope.account, HISTORY).await?)
        .await?;
    Ok(Json(json!({ "images": images })))
}

#[derive(Deserialize)]
struct FolderEdit {
    name: String,
}

async fn create_folder(
    State(app): Ctx,
    Query(scope): Query<Scope>,
    Json(e): Json<FolderEdit>,
) -> Api {
    app.account(&scope.account).await?;
    let id = Uuid::new_v4().to_string();
    app.save_folder(&scope.account, id.clone(), e).await?;
    Ok(Json(json!({ "id": id })))
}

async fn edit_folder(
    State(app): Ctx,
    Path(id): Path<Uuid>,
    Query(scope): Query<Scope>,
    Json(e): Json<FolderEdit>,
) -> Api {
    let id = id.to_string();
    app.check_folder(&scope.account, &id).await?;
    app.save_folder(&scope.account, id, e).await?;
    Ok(Json(json!({})))
}

async fn remove_folder(State(app): Ctx, Path(id): Path<Uuid>, Query(scope): Query<Scope>) -> Api {
    let id = id.to_string();
    app.check_folder(&scope.account, &id).await?;
    app.store.delete_folder(&scope.account, &id).await?;
    Ok(Json(json!({})))
}

#[derive(Deserialize)]
struct UploadRequest {
    content_type: String,
    size: i64,
    thumb_size: i64,
}

async fn start_upload(State(app): Ctx, Json(u): Json<UploadRequest>) -> Api {
    if !image_type(&u.content_type) {
        return bad("Usa imágenes JPEG, PNG o WebP.");
    }
    if !(1..=MAX_IMAGE_BYTES).contains(&u.size) {
        return bad("Las imágenes pueden ocupar hasta 20 MB.");
    }
    if !(1..=MAX_THUMB_BYTES).contains(&u.thumb_size) {
        return bad("La vista previa es demasiado grande.");
    }
    let id = Uuid::new_v4();
    Ok(Json(json!({
        "id": id,
        "image_url": app.put_url(&format!("incoming/{id}/image"), &u.content_type, u.size).await?,
        "thumb_url": app.put_url(&format!("incoming/{id}/thumb"), "image/jpeg", u.thumb_size).await?,
    })))
}

#[derive(Deserialize)]
struct NewImage {
    id: Uuid,
    name: String,
    folder: String,
    #[serde(default)]
    caption: String,
}

async fn create(State(app): Ctx, Query(scope): Query<Scope>, Json(n): Json<NewImage>) -> Api {
    let (name, caption) = (n.name.trim(), n.caption.trim());
    check_text(name, caption)?;
    app.check_folder(&scope.account, &n.folder).await?;
    let incoming = format!("incoming/{}/image", n.id);
    let head = match app
        .s3
        .head_object()
        .bucket(&app.bucket)
        .key(&incoming)
        .send()
        .await
    {
        Ok(h) => h,
        Err(e) if e.as_service_error().is_some_and(|e| e.is_not_found()) => {
            return bad("La subida no ha terminado. Inténtalo de nuevo.");
        }
        Err(e) => return Err(e.into()),
    };
    let content_type = head.content_type().unwrap_or_default().to_string();
    if !image_type(&content_type) {
        return bad("Usa imágenes JPEG, PNG o WebP.");
    }
    let img = Image {
        id: n.id.to_string(),
        name: name.into(),
        caption: caption.into(),
        s3_key: format!("images/{}", n.id),
        thumb_key: format!("thumbs/{}", n.id),
        content_type,
        folder: n.folder,
        sent_at: None,
    };
    app.promote(&incoming, &img.s3_key, &img.content_type)
        .await?;
    app.promote(
        &format!("incoming/{}/thumb", n.id),
        &img.thumb_key,
        "image/jpeg",
    )
    .await?;
    app.store.add(&img, Utc::now()).await?;
    Ok(Json(json!({ "id": img.id })))
}

#[derive(Deserialize)]
struct Edit {
    name: String,
    caption: String,
    folder: String,
}

async fn edit(
    State(app): Ctx,
    Path(id): Path<Uuid>,
    Query(scope): Query<Scope>,
    Json(e): Json<Edit>,
) -> Api {
    let (name, caption) = (e.name.trim(), e.caption.trim());
    check_text(name, caption)?;
    app.check_folder(&scope.account, &e.folder).await?;
    if !app
        .store
        .edit(&id.to_string(), name, caption, &e.folder)
        .await?
    {
        return Err(GONE);
    }
    Ok(Json(json!({})))
}

async fn remove(State(app): Ctx, Path(id): Path<Uuid>) -> Api {
    let img = app.store.delete(&id.to_string()).await?.ok_or(GONE)?;
    for key in [&img.s3_key, &img.thumb_key] {
        // The image is already out of the queue. A leftover file is not worth an error.
        if let Err(e) = app
            .s3
            .delete_object()
            .bucket(&app.bucket)
            .key(key)
            .send()
            .await
        {
            tracing::warn!("could not delete {key}: {e:?}");
        }
    }
    Ok(Json(json!({})))
}

#[tokio::main]
async fn main() -> Result<(), lambda_http::Error> {
    config::init_tracing();
    let aws = aws_config::load_defaults(BehaviorVersion::latest()).await;
    let password = aws_sdk_ssm::Client::new(&aws)
        .get_parameter()
        .name(config::var("PASSWORD_PARAM")?)
        .with_decryption(true)
        .send()
        .await
        .context("reading the password from SSM")?
        .parameter
        .and_then(|p| p.value)
        .context("the password parameter is empty")?;
    if password.len() < 16 {
        return Err("the password must have at least 16 characters".into());
    }

    // Browsers don't send the SDK's default checksum headers with a presigned PUT.
    let s3_config = aws_sdk_s3::config::Builder::from(&aws)
        .request_checksum_calculation(aws_sdk_s3::config::RequestChecksumCalculation::WhenRequired)
        .force_path_style(std::env::var("S3_PATH_STYLE").is_ok())
        .build();

    let app = Arc::new(App {
        store: Store::new(aws_sdk_dynamodb::Client::new(&aws), config::var("TABLE")?),
        s3: aws_sdk_s3::Client::from_conf(s3_config),
        bucket: config::var("BUCKET")?,
        ses: aws_sdk_sesv2::Client::new(&aws),
        main_email: config::var("EMAIL_TO")?,
        sessions: Sessions::new(&password),
    });

    let private = Router::new()
        .route("/api/accounts", get(accounts).post(create_account))
        .route(
            "/api/accounts/{id}",
            patch(edit_account).delete(remove_account),
        )
        .route("/api/accounts/{id}/confirmation", post(resend_confirmation))
        .route("/api/queue", get(queue))
        .route("/api/history", get(history))
        .route("/api/folders", post(create_folder))
        .route(
            "/api/folders/{id}",
            patch(edit_folder).delete(remove_folder),
        )
        .route("/api/uploads", post(start_upload))
        .route("/api/images", post(create))
        .route("/api/images/{id}", patch(edit).delete(remove))
        .layer(middleware::from_fn_with_state(app.clone(), require_login));
    let router = Router::new()
        .route("/", get(async || page(PAGE)))
        // Open to anyone: it also explains how to log in.
        .route("/guia", get(async || page(GUIDE)))
        .route("/guia/", get(async || Redirect::permanent("/guia")))
        .route("/guia/{picture}", get(guide_picture))
        .route("/sw.js", get(worker))
        .route(
            "/icon.svg",
            get(async || file("image/svg+xml", ICON.as_bytes())),
        )
        .route(
            "/manifest.webmanifest",
            get(async || {
                file(
                    "application/manifest+json",
                    include_bytes!("../../ui/manifest.webmanifest"),
                )
            }),
        )
        .route(
            "/icon-192.png",
            get(async || file("image/png", include_bytes!("../../ui/icon-192.png"))),
        )
        .route(
            "/icon-512.png",
            get(async || file("image/png", include_bytes!("../../ui/icon-512.png"))),
        )
        .route(
            "/icon-maskable.png",
            get(async || file("image/png", include_bytes!("../../ui/icon-maskable.png"))),
        )
        .route(
            "/icon-apple.png",
            get(async || file("image/png", include_bytes!("../../ui/icon-apple.png"))),
        )
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .merge(private)
        .with_state(app);
    lambda_http::run(router).await
}
