//! HTTP 路由、白名单鉴权、设备 Token 存取与统一 JSON 响应。

use futures_util::{StreamExt, stream};

use serde::Serialize;
use serde_json::Value;
use worker::{
    Env, Error, Headers, KvStore, Request, Response, ResponseBuilder, RouteContext, Router, Url,
};

use crate::apns::{self, unix_now};
use crate::payload::{PushPayload, RegisterData};

/// KV 中设备 Token 的键前缀，实际键为 `token:{device_key}`。
const KV_TOKEN_PREFIX: &str = "token:";
/// 设备白名单密钥的环境变量名。
const ENV_DEVICE_KEY: &str = "DEVICE_KEY";
/// KV 命名空间绑定名（必需）。
const KV_BINDING: &str = "bark";

// 为 KV 读取和 APNs fetch 限制并发，预留 Worker 的连接配额。
const BATCH_CONCURRENCY: usize = 4;
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// 应用层错误：`(HTTP 状态码, 消息)`，统一转换为标准 JSON 响应。
#[derive(Debug)]
pub struct AppError(u16, String);

/// 批量推送中单个设备的结果。
#[derive(Serialize)]
struct BatchResult {
    code: u16,
    message: String,
    device_key: String,
}

impl AppError {
    fn new(code: u16, message: impl Into<String>) -> Self {
        Self(code, message.into())
    }

    /// 转换为标准 JSON 错误响应。
    fn into_response(self) -> Result<Response, Error> {
        json_response(self.0, &self.1)
    }
}

impl From<Error> for AppError {
    fn from(err: Error) -> Self {
        Self(500, err.to_string())
    }
}

/// 标准响应体骨架：`{"code","message","timestamp"[,"data"]}`。
#[derive(Serialize)]
struct ApiEnvelope<'a, T> {
    code: u16,
    message: &'a str,
    timestamp: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<T>,
}

/// 序列化为 JSON 响应（`Content-Type: application/json; charset=utf-8`）。
fn respond<T: Serialize>(status: u16, message: &str, data: Option<T>) -> Result<Response, Error> {
    let body = ApiEnvelope {
        code: status,
        message,
        timestamp: unix_now(),
        data,
    };
    let payload = serde_json::to_string(&body)
        .map_err(|e| Error::RustError(format!("response encode failed: {e}")))?;
    let headers = Headers::new();
    headers.set("content-type", "application/json; charset=utf-8")?;
    Ok(ResponseBuilder::new()
        .with_status(status)
        .with_headers(headers)
        .fixed(payload.into_bytes()))
}

/// 不带 `data` 的 JSON 响应。
fn json_response(status: u16, message: &str) -> Result<Response, Error> {
    respond(status, message, None::<()>)
}

/// 将 `Result<_, AppError>` 落地为 `Result<Response, worker::Error>`。
fn settle(result: Result<Response, AppError>) -> Result<Response, Error> {
    match result {
        Ok(resp) => Ok(resp),
        Err(err) => err.into_response(),
    }
}

/// 白名单：环境变量 `DEVICE_KEY`，支持逗号分隔多个设备密钥。
fn device_keys(env: &Env) -> Result<Vec<String>, AppError> {
    let raw = match env.var(ENV_DEVICE_KEY) {
        Ok(v) => v.to_string(),
        Err(_) => {
            return Err(AppError::new(
                500,
                format!(
                    "server misconfigured: binding `{ENV_DEVICE_KEY}` is absent. Add it under \
                     Settings -> Variables and Secrets as a Secret (build-time variables are \
                     not visible at runtime)."
                ),
            ));
        }
    };
    let keys: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(str::to_string)
        .collect();
    if keys.is_empty() {
        return Err(AppError::new(
            500,
            format!("server misconfigured: binding `{ENV_DEVICE_KEY}` is empty"),
        ));
    }
    Ok(keys)
}

/// 校验 `key` 是否在白名单内。
fn is_allowed(allowed: &[String], key: &str) -> bool {
    allowed.iter().any(|k| k == key)
}

/// 校验路径首段是否为白名单内的设备密钥。
///
/// 供 `/:device_key/ping` 使用：避免未持有密钥者通过该路由探测服务。
fn path_key_allowed(req: &Request, env: &Env) -> Result<(), AppError> {
    let path = req.path();
    let key = decode_path_segment(&segment(&path, 0).unwrap_or_default())?;
    let allowed = device_keys(env)?;
    if is_allowed(&allowed, &key) {
        Ok(())
    } else {
        Err(AppError::new(403, "forbidden"))
    }
}

/// 获取 KV 绑定（`bark`）。KV 是必需依赖，未绑定即视为配置错误。
fn kv_store(env: &Env) -> Result<KvStore, AppError> {
    env.kv(KV_BINDING).map_err(|_| {
        AppError::new(
            500,
            "server misconfigured: KV binding `bark` is required; \
             add it to kv_namespaces in wrangler.jsonc",
        )
    })
}

/// 从 KV 读取 Token，不再额外维护永不过期的 isolate 缓存。
/// KV 本身仍是最终一致性的，其他区域更新可能延迟可见。
async fn device_token(env: &Env, key: &str) -> Result<String, AppError> {
    let stored = kv_store(env)?
        .get(&format!("{KV_TOKEN_PREFIX}{key}"))
        .text()
        .await
        .map_err(|e| AppError::new(500, format!("KV read failed: {e}")))?;
    let Some(token) = stored.filter(|t| !t.trim().is_empty()) else {
        return Err(AppError::new(
            400,
            format!("device token not registered for `{key}`; call /register first"),
        ));
    };
    let token = token.trim().to_string();
    Ok(token)
}

/// 写入成功后才返回；失败时不会留下与 KV 不一致的内存值。
async fn save_device_token(env: &Env, key: &str, token: &str) -> Result<(), AppError> {
    kv_store(env)?
        .put(&format!("{KV_TOKEN_PREFIX}{key}"), token)
        .map_err(|e| AppError::new(500, format!("KV write failed: {e}")))?
        .execute()
        .await
        .map_err(|e| AppError::new(500, format!("KV write failed: {e}")))
}

/// 解析 URL Query 键值对。
fn query_pairs(url: &Url) -> Vec<(String, String)> {
    url.query_pairs()
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect()
}

/// 将键值对解释为推送参数（`badge` 数字化，未知参数进入 `extra`）。
fn push_payload_from_pairs(pairs: &[(String, String)]) -> Result<PushPayload, AppError> {
    let mut payload = PushPayload::default();
    for (key, value) in pairs {
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "device_key" => payload.device_key = Some(value.clone()),
            "device_keys" => {
                payload.device_keys = Some(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|k| !k.is_empty())
                        .map(str::to_string)
                        .collect(),
                );
            }
            "title" => payload.title = Some(value.clone()),
            "subtitle" => payload.subtitle = Some(value.clone()),
            "body" => payload.body = Some(value.clone()),
            "sound" => payload.sound = Some(value.clone()),
            "level" => payload.level = Some(value.clone()),
            "badge" => {
                payload.badge = Some(value.parse::<u32>().map_err(|_| {
                    AppError::new(400, format!("`badge` must be a number, got `{value}`"))
                })?);
            }
            _ => {
                payload
                    .extra
                    .insert(key.clone(), Value::from(value.as_str()));
            }
        }
    }
    Ok(payload)
}

/// 流式读取并限制 JSON 请求体，避免大请求占满 Worker 内存。
async fn read_json_text(req: &mut Request) -> Result<String, AppError> {
    if req.inner().body().is_none() {
        return Ok(String::new());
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
    String::from_utf8(bytes).map_err(|_| AppError::new(400, "request body must be UTF-8"))
}

/// 从 POST JSON Body 解析推送参数；Body 缺失或非 JSON 时静默忽略。
///
/// 读取失败（连接中断、编码异常）必须上报，
/// 否则会静默推送一条空通知。
async fn push_payload_from_json(req: &mut Request) -> Result<PushPayload, AppError> {
    if !is_json_request(req) {
        return Ok(PushPayload::default());
    }
    let text = read_json_text(req).await?;
    if text.trim().is_empty() {
        return Ok(PushPayload::default());
    }
    serde_json::from_str::<PushPayload>(&text)
        .map_err(|e| AppError::new(400, format!("request bind failed: {e}")))
}

/// `GET /ping`
async fn ping() -> Result<Response, Error> {
    json_response(200, "pong")
}

/// 判断请求是否声明了 JSON 内容类型。
fn is_json_request(req: &Request) -> bool {
    req.headers()
        .get("content-type")
        .ok()
        .flatten()
        .is_some_and(|v| {
            v.split(';')
                .next()
                .unwrap_or_default()
                .trim()
                .eq_ignore_ascii_case("application/json")
        })
}

/// 把 JSON 对象里的字符串字段按小写键名写回 `(key, token)`。
///
/// JSON 解析失败会如实上报：客户端传了坏 JSON 却收到 `403`/`400 key is empty`
/// 会非常难排查。
fn absorb_register_json(
    text: &str,
    key: &mut Option<String>,
    token: &mut Option<String>,
) -> Result<(), AppError> {
    if text.trim().is_empty() {
        return Ok(());
    }
    let Value::Object(obj) = serde_json::from_str::<Value>(text)
        .map_err(|e| AppError::new(400, format!("request bind failed: {e}")))?
    else {
        return Err(AppError::new(
            400,
            "registration body must be a JSON object",
        ));
    };
    for (k, v) in obj {
        let target = match k.as_str() {
            "device_key" | "key" => &mut *key,
            "device_token" | "devicetoken" => &mut *token,
            _ => continue,
        };
        let value = v
            .as_str()
            .ok_or_else(|| AppError::new(400, format!("`{k}` must be a string")))?;
        *target = Some(value.to_owned());
    }
    Ok(())
}

/// `GET|POST /register`：仅白名单 `DEVICE_KEY` 允许注册/刷新设备 Token。
///
/// `path_key` 来自 Bark App 的路由风格：App 把服务器地址 `https://host/<KEY>`
/// 当作 baseURL，再拼 `/register`，因此 key 落在路径里而非 query。
async fn register(
    req: &mut Request,
    env: &Env,
    path_key: Option<String>,
) -> Result<Response, AppError> {
    let url = req.url()?;
    let mut key: Option<String> = None;
    let mut token: Option<String> = None;

    for (k, v) in query_pairs(&url) {
        // 两套参数名对应两个调用方，都不是历史遗留：
        //   device_key / device_token —— 本服务 /push 的 JSON 契约与文档
        //   key / devicetoken        —— Bark 官方 App 注册（BarkApi.swift）
        match k.as_str() {
            "device_key" | "key" => key = Some(v),
            "device_token" | "devicetoken" => token = Some(v),
            _ => {}
        }
    }

    if is_json_request(req) {
        let text = read_json_text(req).await?;
        absorb_register_json(&text, &mut key, &mut token)?;
    }

    if path_key.is_some() {
        key = path_key;
    }
    let allowed = device_keys(env)?;
    let Some(key) = key.filter(|k| is_allowed(&allowed, k)) else {
        return Err(AppError::new(403, "forbidden"));
    };

    // 未传 token 时沿用该设备已存的 token。
    let current = match token.as_deref().map(str::trim) {
        Some(passed) => passed.to_string(),
        None => device_token(env, &key).await?,
    };

    if current.is_empty()
        || !current.len().is_multiple_of(2)
        || current.len() > 160
        || !current.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(AppError::new(400, "device token is invalid"));
    }

    save_device_token(env, &key, &current).await?;

    Ok(respond(
        200,
        "success",
        Some(RegisterData {
            key: &key,
            device_key: &key,
            device_token: &current,
        }),
    )?)
}

/// 推送处理：合并 Query / JSON / 路径参数，白名单校验后调用 APNs。
async fn push(req: &mut Request, env: &Env, params: PushParams) -> Result<Response, AppError> {
    let url = req.url()?;
    // 合并优先级：Query -> 路径参数 -> JSON Body；路径 device_key 最高。
    let mut payload = push_payload_from_pairs(&query_pairs(&url))?;
    if let Some(title) = params.title {
        payload.title = Some(title);
    }
    if let Some(subtitle) = params.subtitle {
        payload.subtitle = Some(subtitle);
    }
    if let Some(body) = params.body {
        payload.body = Some(body);
    }
    payload.merge(push_payload_from_json(req).await?);
    if !params.key.is_empty() {
        payload.device_key = Some(params.key);
    }

    let allowed = device_keys(env)?;
    // 目标设备：显式 device_keys 优先，否则用 device_key / 路径 key。
    let batch = payload.device_keys.clone().unwrap_or_default();
    let targets: Vec<String> = if !batch.is_empty() {
        batch
    } else {
        let key = payload.device_key.clone().unwrap_or_default();
        if key.is_empty() {
            return Err(AppError::new(400, "device key is empty"));
        }
        vec![key]
    };
    if targets.iter().any(|k| !is_allowed(&allowed, k)) {
        return Err(AppError::new(403, "forbidden"));
    }

    let priority: u8 = if payload.is_passive() { 5 } else { 10 };
    let body = payload.build_apns_body()?;
    if body.len() > 4096 {
        return Err(AppError::new(413, "APNs payload exceeds 4096 bytes"));
    }

    // 单设备：直接返回 APNs 结果，保持原有响应形态。
    if let [only] = targets.as_slice() {
        send_one(env, only, &body, priority).await?;
        return Ok(json_response(200, "success")?);
    }

    // 完成一项就开始下一项；最终按输入顺序汇总，单设备失败不影响其它设备。
    let mut results: Vec<_> = stream::iter(targets.into_iter().enumerate())
        .map(|(index, key)| {
            let body = &body;
            async move {
                let (code, message) = match send_one(env, &key, body, priority).await {
                    Ok(()) => (200, "success".to_string()),
                    Err(AppError(code, msg)) => (code, msg),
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

/// 向单个设备发送，成功返回 `Ok(())`，失败带上 APNs 状态码与原因。
async fn send_one(env: &Env, key: &str, body: &str, priority: u8) -> Result<(), AppError> {
    let device_token = device_token(env, key).await?;
    // APNs device token 必须是十六进制串，否则会拼出畸形 URL。
    if !device_token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(AppError::new(
            500,
            "stored device token is not a hex string; re-register a valid token",
        ));
    }

    let (status, text) = apns::push(&device_token, body, priority).await?;
    if (200..300).contains(&status) {
        return Ok(());
    }
    let reason = serde_json::from_str::<Value>(&text)
        .ok()
        .and_then(|v| v.get("reason").and_then(Value::as_str).map(str::to_string))
        .filter(|r| !r.is_empty())
        .unwrap_or_else(|| {
            if text.is_empty() {
                "unknown error".to_string()
            } else {
                text
            }
        });
    Err(AppError::new(status, format!("push failed: {reason}")))
}

/// 对路径段做 URL 解码：`+` 视作空格，`%xx` 还原。
fn decode_path_segment(segment: &str) -> Result<String, AppError> {
    urlencoding::decode(&segment.replace('+', " "))
        .map(|cow| cow.into_owned())
        .map_err(|_| AppError::new(400, "url path parse failed"))
}

/// 提取非空路径段。
fn segment(path: &str, index: usize) -> Option<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .nth(index)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// 解析路径段为 `(key, title, subtitle, body)`，按已有段数决定哪些字段生效。
///
/// 路径形如 `/:key[/:body[/:title/:body...]]`；`populated` 是有意义的段数
/// （已排除前导空段），解码失败返回 400。
fn route_segments(path: &str, populated: usize) -> Result<PushParams, AppError> {
    let decoded = |i: usize| -> Result<Option<String>, AppError> {
        match segment(path, i) {
            Some(raw) => decode_path_segment(&raw).map(Some),
            None => Ok(None),
        }
    };
    let key = decoded(0)?.unwrap_or_default();
    let (title, subtitle, body) = match populated {
        0 | 1 => (None, None, None),
        2 => (None, None, decoded(1)?),
        3 => (decoded(1)?, None, decoded(2)?),
        _ => (decoded(1)?, decoded(2)?, decoded(3)?),
    };
    Ok(PushParams {
        key,
        title,
        subtitle,
        body,
    })
}

/// 路径参数。
#[derive(Default)]
struct PushParams {
    key: String,
    title: Option<String>,
    subtitle: Option<String>,
    body: Option<String>,
}

/// 构建路由表。
pub fn router() -> Router<'static, ()> {
    Router::new()
        .get_async("/ping", |_req, _ctx| ping())
        .get_async("/register", |mut req, ctx: RouteContext<()>| async move {
            settle(register(&mut req, &ctx.env, None).await)
        })
        .post_async("/register", |mut req, ctx: RouteContext<()>| async move {
            settle(register(&mut req, &ctx.env, None).await)
        })
        .post_async("/push", |mut req, ctx: RouteContext<()>| async move {
            settle(push(&mut req, &ctx.env, PushParams::default()).await)
        })
        .get_async("/push", |mut req, ctx: RouteContext<()>| async move {
            settle(push(&mut req, &ctx.env, PushParams::default()).await)
        })
        // Bark App 的服务器地址形如 https://host/<KEY>，它会在此基础上拼
        // /ping 与 /register。这两个必须优先于 /:device_key/:body 的推送路由，
        // 否则会被当成内容为 "ping"/"register" 的推送发出去。
        .or_else_any_method_async(
            "/:device_key/ping",
            |req, ctx: RouteContext<()>| async move {
                match path_key_allowed(&req, &ctx.env) {
                    Ok(()) => ping().await,
                    Err(err) => err.into_response(),
                }
            },
        )
        .or_else_any_method_async(
            "/:device_key/register",
            |mut req, ctx: RouteContext<()>| async move {
                let path = req.path();
                let key = match segment(&path, 0)
                    .map(|key| decode_path_segment(&key))
                    .transpose()
                {
                    Ok(key) => key,
                    Err(err) => return err.into_response(),
                };
                settle(register(&mut req, &ctx.env, key).await)
            },
        )
        .or_else_any_method_async(
            "/:device_key",
            |mut req, ctx: RouteContext<()>| async move {
                let path = req.path();
                settle(dispatch(&mut req, &ctx.env, &path, 1).await)
            },
        )
        .or_else_any_method_async(
            "/:device_key/:body",
            |mut req, ctx: RouteContext<()>| async move {
                let path = req.path();
                settle(dispatch(&mut req, &ctx.env, &path, 2).await)
            },
        )
        .or_else_any_method_async(
            "/:device_key/:title/:body",
            |mut req, ctx: RouteContext<()>| async move {
                let path = req.path();
                settle(dispatch(&mut req, &ctx.env, &path, 3).await)
            },
        )
        .or_else_any_method_async(
            "/:device_key/:title/:subtitle/:body",
            |mut req, ctx: RouteContext<()>| async move {
                let path = req.path();
                settle(dispatch(&mut req, &ctx.env, &path, 4).await)
            },
        )
        // 5 段及以上路径：JSON 404。
        .or_else_any_method_async(
            "/:a/:b/:c/:d/:e",
            |req, _ctx: RouteContext<()>| async move {
                json_response(404, &format!("Cannot {} {}", req.method(), req.path()))
            },
        )
        .or_else_any_method_async("/", |_req, _ctx| async { Response::ok("ok") })
}

/// 按路径段数解析参数并执行推送。
async fn dispatch(
    req: &mut Request,
    env: &Env,
    path: &str,
    populated: usize,
) -> Result<Response, AppError> {
    let params = route_segments(path, populated)?;
    push(req, env, params).await
}
