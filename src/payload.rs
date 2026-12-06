//! 推送参数与 APNs 载荷。客户端扩展字段保持在 JSON 顶层。

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
enum Level {
    #[default]
    Active,
    TimeSensitive,
    Critical,
    Passive,
}

#[derive(Debug, Deserialize)]
pub struct PushPayload {
    pub device_key: Option<String>,
    pub device_keys: Option<Vec<String>>,
    title: Option<String>,
    subtitle: Option<String>,
    body: Option<String>,
    sound: Option<String>,
    badge: Option<u32>,
    #[serde(default)]
    level: Level,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

impl PushPayload {
    pub fn is_passive(&self) -> bool {
        matches!(self.level, Level::Passive)
    }

    pub fn build_apns_body(self) -> Result<String, worker::Error> {
        let mut alert = Map::new();
        for (name, value) in [
            ("title", &self.title),
            ("subtitle", &self.subtitle),
            ("body", &self.body),
        ] {
            if let Some(value) = value.as_deref().filter(|value| !value.is_empty()) {
                alert.insert(name.into(), json!(value));
            }
        }
        // 加密、Markdown 等仅含扩展字段的推送也需要可见 alert，才能触发通知扩展。
        if alert.is_empty() {
            alert.insert("body".into(), json!("Empty Message"));
        }
        let sound = self
            .sound
            .as_deref()
            .filter(|sound| !sound.is_empty())
            .unwrap_or("1107");
        let sound = if sound.ends_with(".caf") {
            sound.to_owned()
        } else {
            format!("{sound}.caf")
        };
        let interruption = match self.level {
            Level::Active => "active",
            Level::TimeSensitive => "time-sensitive",
            Level::Critical => "critical",
            Level::Passive => "passive",
        };
        let mut aps = json!({
            "alert": alert,
            "sound": sound,
            "badge": self.badge.unwrap_or(1),
            "mutable-content": 1,
            "interruption-level": interruption,
            "category": "myNotificationCategory",
        });
        if let Some(Value::String(group)) = self.extra.get("group") {
            aps["thread-id"] = json!(group);
        }
        let mut root = self.extra;
        root.retain(|key, _| {
            !matches!(
                key.as_str(),
                "aps" | "device_token" | "devicetoken" | "key" | "device_type"
            )
        });
        root.insert("aps".into(), aps);
        // Bark 的 LevelProcessor 读取顶层 level 来设置重要警告铃声。
        root.insert("level".into(), json!(self.level));
        serde_json::to_string(&root)
            .map_err(|e| worker::Error::RustError(format!("APNs body encode failed: {e}")))
    }
}
