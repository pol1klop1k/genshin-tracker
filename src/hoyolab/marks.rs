//! Отметки «найдено» пользователя на карте HoYoLAB (требуют cookie аккаунта).

use std::fmt;
use std::io::Read;
use std::time::Duration;

use serde::Deserialize;
use serde_json::json;

use super::api::APP_SN;

pub const AUTH_BASE: &str = "https://sg-public-api.hoyolab.com/common/map_user/ys_obc/v1/map/point";
/// Версия клиента карты, которую сайт шлёт в `x-rpc-map_version`.
pub const DEFAULT_MAP_VERSION_HEADER: &str = "4.5";

/// Cookie HoYoLAB, нужные для отметок. Значения никогда не пишутся в лог.
#[derive(Clone, PartialEq)]
pub struct Credentials {
    pub ltuid_v2: String,
    pub ltoken_v2: String,
    pub ltmid_v2: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials").field("ltuid_v2", &self.ltuid_v2).finish_non_exhaustive()
    }
}

impl Credentials {
    /// Разбирает строку cookie в любом из привычных видов: заголовок
    /// `Cookie: a=b; c=d`, вывод `document.cookie` или строки таблицы DevTools
    /// («имя<TAB>значение…»).
    pub fn parse(text: &str) -> Option<Self> {
        let mut ltuid = None;
        let mut ltoken = None;
        let mut ltmid = None;
        let text = text.trim().strip_prefix("Cookie:").unwrap_or(text);
        for part in text.split(['\n', ';']) {
            let part = part.trim();
            let (name, value) = match part.split_once('=') {
                Some((n, v)) if !n.contains('\t') => (n.trim(), v.trim()),
                _ => match part.split_once('\t') {
                    Some((n, rest)) => (n.trim(), rest.split('\t').next().unwrap_or("").trim()),
                    None => continue,
                },
            };
            let value = value.trim_matches('"').to_string();
            if value.is_empty() {
                continue;
            }
            match name {
                "ltuid_v2" => ltuid = Some(value),
                "ltoken_v2" => ltoken = Some(value),
                "ltmid_v2" => ltmid = Some(value),
                _ => {}
            }
        }
        Some(Self { ltuid_v2: ltuid?, ltoken_v2: ltoken?, ltmid_v2: ltmid })
    }

    pub fn cookie_header(&self) -> String {
        let mut s = format!("ltuid_v2={}; ltoken_v2={}", self.ltuid_v2, self.ltoken_v2);
        if let Some(m) = &self.ltmid_v2 {
            s.push_str(&format!("; ltmid_v2={m}"));
        }
        s
    }

    /// Компактная сериализация для хранения под DPAPI.
    pub fn to_storage(&self) -> String {
        self.cookie_header()
    }
}

#[derive(Debug)]
pub enum MarkError {
    /// Cookie устарели или не подходят.
    LoggedOut,
    /// HoYoLAB требует пройти капчу на сайте.
    Captcha,
    Api { retcode: i64, message: String },
    Network(String),
}

impl fmt::Display for MarkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoggedOut => write!(f, "HoYoLAB не принял cookie: обновите их через меню в трее"),
            Self::Captcha => write!(f, "HoYoLAB просит капчу: откройте карту на сайте и отметьте любую точку вручную"),
            Self::Api { retcode, message } => write!(f, "HoYoLAB ответил ошибкой {retcode}: {message}"),
            Self::Network(e) => write!(f, "нет связи с HoYoLAB: {e}"),
        }
    }
}

impl std::error::Error for MarkError {}

#[derive(Debug, Deserialize)]
struct Envelope {
    retcode: i64,
    #[serde(default)]
    message: String,
    data: Option<serde_json::Value>,
}

fn classify(retcode: i64, message: String) -> MarkError {
    match retcode {
        -100 | -2004 | 10001 => MarkError::LoggedOut,
        -5001 => MarkError::Captcha,
        _ => MarkError::Api { retcode, message },
    }
}

/// `data.list[].point_id`; пустая карта может прийти без `list`.
pub fn parse_mark_list(body: &str) -> Result<Vec<u64>, MarkError> {
    let env: Envelope = serde_json::from_str(body).map_err(|e| MarkError::Network(format!("непонятный ответ: {e}")))?;
    if env.retcode != 0 {
        return Err(classify(env.retcode, env.message));
    }
    let list = env.data.as_ref().and_then(|d| d.get("list")).and_then(|l| l.as_array());
    Ok(list
        .map(|items| items.iter().filter_map(|m| m.get("point_id")?.as_u64()).collect())
        .unwrap_or_default())
}

pub fn parse_ack(body: &str) -> Result<(), MarkError> {
    let env: Envelope = serde_json::from_str(body).map_err(|e| MarkError::Network(format!("непонятный ответ: {e}")))?;
    if env.retcode != 0 {
        return Err(classify(env.retcode, env.message));
    }
    Ok(())
}

pub fn batch_body(map_id: u32, ids: &[u64], unmark: bool) -> String {
    let list: Vec<_> = ids.iter().map(|id| json!({ "point_id": id, "is_delete": unmark })).collect();
    json!({ "map_id": map_id, "list": list }).to_string()
}

pub struct MarkClient {
    agent: ureq::Agent,
    lang: String,
    map_version_header: String,
}

impl MarkClient {
    pub fn new(lang: impl Into<String>, map_version_header: impl Into<String>) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(10))
            .timeout_read(Duration::from_secs(20))
            .timeout_write(Duration::from_secs(20))
            .user_agent(concat!("genshin-tracker/", env!("CARGO_PKG_VERSION")))
            .build();
        Self { agent, lang: lang.into(), map_version_header: map_version_header.into() }
    }

    fn with_headers(&self, req: ureq::Request, creds: &Credentials) -> ureq::Request {
        req.set("Cookie", &creds.cookie_header())
            .set("Origin", "https://act.hoyolab.com")
            .set("Referer", "https://act.hoyolab.com/")
            .set("x-rpc-map_version", &self.map_version_header)
            .query("app_sn", APP_SN)
            .query("lang", &self.lang)
    }

    fn read(resp: Result<ureq::Response, ureq::Error>) -> Result<String, MarkError> {
        let resp = match resp {
            Ok(r) => r,
            // HoYoLAB отвечает JSON-ом с retcode и на ошибочных статусах.
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => return Err(MarkError::Network(e.to_string())),
        };
        let mut body = String::new();
        resp.into_reader()
            .take(16 * 1024 * 1024)
            .read_to_string(&mut body)
            .map_err(|e| MarkError::Network(e.to_string()))?;
        Ok(body)
    }

    /// Все отмеченные точки карты.
    pub fn marked(&self, creds: &Credentials, map_id: u32) -> Result<Vec<u64>, MarkError> {
        let req = self.with_headers(self.agent.get(&format!("{AUTH_BASE}/mark_map_point_list")), creds).query("map_id", &map_id.to_string());
        parse_mark_list(&Self::read(req.call())?)
    }

    /// Ставит (`marked = true`) или снимает отметки.
    pub fn set_marked(&self, creds: &Credentials, map_id: u32, ids: &[u64], marked: bool) -> Result<(), MarkError> {
        let req = self
            .with_headers(self.agent.post(&format!("{AUTH_BASE}/batch_mark_map_point")), creds)
            .set("Content-Type", "application/json");
        parse_ack(&Self::read(req.send_string(&batch_body(map_id, ids, !marked)))?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cookie_header() {
        let c = Credentials::parse("Cookie: mi18nLang=ru-ru; ltuid_v2=123456; ltoken_v2=v2_ABC==; ltmid_v2=mid_1").unwrap();
        assert_eq!(c.ltuid_v2, "123456");
        assert_eq!(c.ltoken_v2, "v2_ABC==");
        assert_eq!(c.ltmid_v2.as_deref(), Some("mid_1"));
        assert_eq!(c.cookie_header(), "ltuid_v2=123456; ltoken_v2=v2_ABC==; ltmid_v2=mid_1");
    }

    #[test]
    fn parses_devtools_rows() {
        let rows = "ltoken_v2\tv2_XYZ\t.hoyolab.com\t/\t2027-01-01\n ltuid_v2\t987\t.hoyolab.com\t/";
        let c = Credentials::parse(rows).unwrap();
        assert_eq!((c.ltuid_v2.as_str(), c.ltoken_v2.as_str()), ("987", "v2_XYZ"));
        assert_eq!(c.ltmid_v2, None);
    }

    #[test]
    fn missing_token_is_none() {
        assert!(Credentials::parse("ltuid_v2=1; other=2").is_none());
        assert!(Credentials::parse("").is_none());
    }

    #[test]
    fn debug_hides_token() {
        let c = Credentials::parse("ltuid_v2=1; ltoken_v2=secret").unwrap();
        assert!(!format!("{c:?}").contains("secret"));
    }

    #[test]
    fn mark_list_variants() {
        assert_eq!(parse_mark_list(r#"{"retcode":0,"message":"OK","data":{"list":[{"point_id":5},{"point_id":7}]}}"#).unwrap(), vec![5, 7]);
        assert_eq!(parse_mark_list(r#"{"retcode":0,"message":"OK","data":{"list":null}}"#).unwrap(), Vec::<u64>::new());
        assert!(matches!(parse_mark_list(r#"{"retcode":-100,"message":"not login","data":null}"#), Err(MarkError::LoggedOut)));
        assert!(matches!(parse_ack(r#"{"retcode":-5001,"message":"captcha","data":null}"#), Err(MarkError::Captcha)));
        assert!(matches!(parse_ack(r#"{"retcode":-1,"message":"x","data":null}"#), Err(MarkError::Api { retcode: -1, .. })));
    }

    #[test]
    fn batch_body_format() {
        let v: serde_json::Value = serde_json::from_str(&batch_body(2, &[106933], false)).unwrap();
        assert_eq!(v, json!({"map_id": 2, "list": [{"point_id": 106933, "is_delete": false}]}));
    }
}
