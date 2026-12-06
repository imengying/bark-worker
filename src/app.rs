//! HTTP 路由、白名单鉴权、设备注册与批量推送。

use futures_util::{StreamExt, stream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use worker::{Env, Error, Method, Request, Response};

use crate::apns::{self, DeviceType, unix_now};
use crate::payload::PushPayload;

const BATCH_CONCURRENCY: usize = 4;
const MAX_REQUEST_BYTES: usize = 64 * 1024;

type Params = Map<String, Value>;

#[derive(Debug)]
struct AppError(u16, String);

impl AppError {
    fn new(code: u16, message: impl Into<String>) -> Self {
        Self(code, message.into())
    }
}

impl From<Error> for AppError {
    fn from(err: Error) -> Self {
        Self(500, err.to_string())
    }
}

#[derive(Serialize)]
struct ApiEnvelope<'a, T> {
    code: u16,
    message: &'a str,
    timestamp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
}

fn respond<T: Serialize>(code: u16, message: &str, data: Option<T>) -> Result<Response, Error> {
    let mut response = Response::from_json(&ApiEnvelope {
        code,
        message,
        timestamp: unix_now(),
        data,
    })?
    .with_status(code);
    response
        .headers_mut()
        .set("content-type", "application/json; charset=utf-8")?;
    Ok(response)
}

fn message(code: u16, text: &str) -> Result<Response, Error> {
    respond(code, text, None::<()>)
}

fn authorize<'a>(env: &Env, keys: impl IntoIterator<Item = &'a str>) -> Result<(), AppError> {
    let configured = env
        .secret("DEVICE_KEY")
        .map_err(|_| AppError::new(500, "DEVICE_KEY secret is missing"))?
        .to_string();
    let allowed: Vec<_> = configured
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .collect();
    if allowed.is_empty() {
        return Err(AppError::new(500, "DEVICE_KEY secret is empty"));
    }
    if keys.into_iter().any(|key| !allowed.contains(&key)) {
        return Err(AppError::new(403, "forbidden"));
    }
    Ok(())
}

/// Query -> 路径 -> JSON；路径中的密钥由调用方最后覆盖。
async fn request_params(req: &mut Request, path: Params) -> Result<Params, AppError> {
    let mut params: Params = req
        .url()?
        .query_pairs()
        .map(|(key, value)| (key.into_owned(), Value::String(value.into_owned())))
        .collect();
    if let Some(Value::String(badge)) = params.get("badge") {
        let badge: u32 = badge
            .parse()
            .map_err(|_| AppError::new(400, "badge must be a non-negative integer"))?;
        params.insert("badge".into(), json!(badge));
    }
    params.extend(path);
    if req.inner().body().is_none() {
        return Ok(params);
    }
    let content_type = req.headers().get("content-type")?.unwrap_or_default();
    if !content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .eq_ignore_ascii_case("application/json")
    {
        return Err(AppError::new(415, "request body must be application/json"));
    }
    let mut stream = req.stream()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|e| AppError::new(400, format!("failed to read request body: {e}")))?;
        if chunk.len() > MAX_REQUEST_BYTES - bytes.len() {
            return Err(AppError::new(413, "request body exceeds 64 KiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: Params = serde_json::from_slice(&bytes)
        .map_err(|e| AppError::new(400, format!("request bind failed: {e}")))?;
    params.extend(body);
    Ok(params)
}

fn bind<T: DeserializeOwned>(params: Params) -> Result<T, AppError> {
    serde_json::from_value(Value::Object(params))
        .map_err(|e| AppError::new(400, format!("request bind failed: {e}")))
}

#[derive(Deserialize)]
struct Registration {
    // Bark 1.6.6 的 App 仍以 key / devicetoken 发起注册。
    #[serde(alias = "key")]
    device_key: String,
    #[serde(alias = "devicetoken")]
    device_token: String,
    #[serde(default)]
    device_type: DeviceType,
}

#[derive(Deserialize, Serialize)]
struct DeviceRecord {
    token: String,
    device_type: DeviceType,
    updated_at: u64,
}

async fn register(
    mut params: Params,
    env: &Env,
    path_key: Option<&str>,
) -> Result<Response, AppError> {
    if let Some(key) = path_key {
        params.remove("key");
        params.insert("device_key".into(), json!(key));
    }
    let registration: Registration = bind(params)?;
    let key = &registration.device_key;
    authorize(env, [key.as_str()])?;
    let token = registration.device_token;
    if token.is_empty()
        || token.len() > 160
        || !token.len().is_multiple_of(2)
        || !token.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err(AppError::new(400, "device token is invalid"));
    }
    let record = DeviceRecord {
        token,
        device_type: registration.device_type,
        updated_at: unix_now(),
    };
    env.kv("bark")?
        .put(&format!("token:{key}"), &record)
        .map_err(|e| AppError::new(500, format!("KV write failed: {e}")))?
        .execute()
        .await
        .map_err(|e| AppError::new(500, format!("KV write failed: {e}")))?;
    Ok(respond(
        200,
        "success",
        Some(json!({
            "key": key,
            "device_key": key,
            "device_token": record.token,
            "device_type": record.device_type,
        })),
    )?)
}

#[derive(Serialize)]
struct BatchResult {
    code: u16,
    message: String,
    device_key: String,
}

async fn push(mut params: Params, env: &Env, path_key: Option<&str>) -> Result<Response, AppError> {
    if let Some(key) = path_key {
        params.insert("device_key".into(), json!(key));
    }
    if let Some(Value::String(keys)) = params.get("device_keys") {
        let keys: Vec<_> = keys
            .split(',')
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .collect();
        params.insert("device_keys".into(), json!(keys));
    }
    let mut payload: PushPayload = bind(params)?;
    let batch = payload.device_keys.is_some();
    let targets = payload
        .device_keys
        .take()
        .unwrap_or_else(|| payload.device_key.take().into_iter().collect());
    if targets.is_empty() || targets.iter().any(String::is_empty) {
        return Err(AppError::new(400, "device key is empty"));
    }
    // 整批鉴权后才访问 KV 或发送通知。
    authorize(env, targets.iter().map(String::as_str))?;
    let priority = if payload.is_passive() { 5 } else { 10 };
    let body = payload.build_apns_body()?;
    if body.len() > 4096 {
        return Err(AppError::new(413, "APNs payload exceeds 4096 bytes"));
    }
    if !batch {
        send_one(env, &targets[0], &body, priority).await?;
        return Ok(message(200, "success")?);
    }
    // 完成一项就调度下一项，最后按输入顺序返回结果。
    let mut results: Vec<_> = stream::iter(targets.into_iter().enumerate())
        .map(|(index, key)| {
            let body = &body;
            async move {
                let (code, message) = match send_one(env, &key, body, priority).await {
                    Ok(()) => (200, "success".to_owned()),
                    Err(AppError(code, message)) => (code, message),
                };
                (
                    index,
                    BatchResult {
                        code,
                        message,
                        device_key: key,
                    },
                )
            }
        })
        .buffer_unordered(BATCH_CONCURRENCY)
        .collect()
        .await;
    results.sort_unstable_by_key(|(index, _)| *index);
    let results: Vec<_> = results.into_iter().map(|(_, result)| result).collect();
    Ok(respond(200, "success", Some(results))?)
}

async fn send_one(env: &Env, key: &str, body: &str, priority: u8) -> Result<(), AppError> {
    let device = env
        .kv("bark")?
        .get(&format!("token:{key}"))
        .json::<DeviceRecord>()
        .await
        .map_err(|e| AppError::new(500, format!("KV read failed; re-register the device: {e}")))?
        .ok_or_else(|| {
            AppError::new(
                400,
                format!("device token not registered for `{key}`; call /register first"),
            )
        })?;
    let (status, text) = apns::push(&device.token, device.device_type, body, priority).await?;
    if (200..300).contains(&status) {
        return Ok(());
    }
    let reason = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|value| {
            value
                .get("reason")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or(text);
    Err(AppError::new(status, format!("push failed: {reason}")))
}

async fn route(req: &mut Request, env: &Env) -> Result<Response, AppError> {
    if !matches!(req.method(), Method::Get | Method::Post) {
        let mut response = message(405, "method not allowed")?;
        response.headers_mut().set("allow", "GET, POST")?;
        return Ok(response);
    }
    let path = req.path();
    let segments: Vec<_> = path
        .strip_prefix('/')
        .unwrap_or(&path)
        .split('/')
        .map(|part| urlencoding::decode(part).map(|part| part.into_owned()))
        .collect::<Result<_, _>>()
        .map_err(|_| AppError::new(400, "url path parse failed"))?;
    let parts: Vec<_> = segments.iter().map(String::as_str).collect();
    match parts.as_slice() {
        ["ping"] => Ok(message(200, "pong")?),
        [key, "ping"] => {
            authorize(env, [*key])?;
            Ok(message(200, "pong")?)
        }
        ["register"] => register(request_params(req, Params::new()).await?, env, None).await,
        [key, "register"] => {
            register(request_params(req, Params::new()).await?, env, Some(key)).await
        }
        ["push"] => push(request_params(req, Params::new()).await?, env, None).await,
        [key, rest @ ..] if !key.is_empty() && parts.len() <= 4 => {
            let names: &[&str] = match rest.len() {
                0 => &[],
                1 => &["body"],
                2 => &["title", "body"],
                _ => &["title", "subtitle", "body"],
            };
            let params = names
                .iter()
                .zip(rest)
                .map(|(name, value)| ((*name).into(), json!(value)))
                .collect();
            push(request_params(req, params).await?, env, Some(key)).await
        }
        _ => Ok(message(404, "not found")?),
    }
}

pub async fn handle(mut req: Request, env: &Env) -> Result<Response, Error> {
    match route(&mut req, env).await {
        Ok(response) => Ok(response),
        Err(AppError(code, text)) => message(code, &text),
    }
}
