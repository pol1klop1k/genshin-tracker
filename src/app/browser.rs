//! Окно интерактивной карты HoYoLAB, которым управляет трекер: Edge (или другой
//! Chromium) в режиме приложения со своим профилем и DevTools-протоколом на
//! 127.0.0.1. Через протокол окно перезагружается после отметки, чтобы новая
//! метка сразу появилась, и выводится вперёд из меню трея.
//!
//! Порт выбирает сам браузер (`--remote-debugging-port=0`) и пишет его в
//! `DevToolsActivePort` в профиле. Отдельный профиль обязателен: на основном
//! профиле Chromium протокол не включает. Вход в HoYoLAB в этом профиле свой.
//!
//! Связь короткая: на каждую команду — запрос списка страниц и одно
//! WebSocket-соединение, в простое трекер с браузером не общается.

use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use serde::Deserialize;
use serde_json::json;
use tungstenite::Message;

/// По этой части адреса страница считается картой.
const MAP_URL_PART: &str = "act.hoyolab.com/ys/app/interactive-map";
const TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub struct MapWindow {
    exe: PathBuf,
    profile: PathBuf,
    url: String,
}

#[derive(Debug, Deserialize)]
struct Target {
    #[serde(rename = "type")]
    kind: String,
    url: String,
    #[serde(rename = "webSocketDebuggerUrl", default)]
    ws: String,
}

impl MapWindow {
    /// `browser` — путь к exe из настроек, `None` — Edge из стандартной папки.
    pub fn new(browser: Option<&str>, profile: PathBuf, url: String) -> Result<Self> {
        let exe = match browser {
            Some(p) => PathBuf::from(p),
            None => find_edge().context("Microsoft Edge не найден: укажите browser_path в config.toml")?,
        };
        if !exe.is_file() {
            bail!("браузер не найден: {}", exe.display());
        }
        Ok(Self { exe, profile, url })
    }

    /// Открывает окно карты, если его нет. Уже открытое при `front` выводится
    /// вперёд, иначе остаётся как есть (при запуске трекера не уводим фокус).
    pub fn open(&self, front: bool) -> Result<()> {
        if let Some(page) = self.map_pages().into_iter().next() {
            if front {
                call(&page.ws, "Page.bringToFront")?;
            }
            return Ok(());
        }
        Command::new(&self.exe)
            .arg(format!("--user-data-dir={}", self.profile.display()))
            .args(["--remote-debugging-port=0", "--no-first-run", "--no-default-browser-check"])
            .arg(format!("--app={}", self.url))
            // Браузер живёт дольше трекера: не держим его на наших дескрипторах.
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("запуск {}", self.exe.display()))?;
        Ok(())
    }

    /// Перезагружает открытые страницы карты (адрес с центром и масштабом
    /// сохраняется). Возвращает их число: 0 — окно закрыто.
    pub fn reload(&self) -> Result<usize> {
        let pages = self.map_pages();
        for p in &pages {
            call(&p.ws, "Page.reload")?;
        }
        Ok(pages.len())
    }

    /// Страницы карты в браузере этого профиля; пусто, если он не запущен.
    fn map_pages(&self) -> Vec<Target> {
        let Some(port) = std::fs::read_to_string(self.profile.join("DevToolsActivePort")).ok().and_then(|t| parse_port(&t)) else {
            return Vec::new();
        };
        // Файл остаётся и после закрытия браузера: недоступный порт — «не запущен».
        let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
        match agent.get(&format!("http://127.0.0.1:{port}/json/list")).call().map(|r| r.into_string()) {
            Ok(Ok(body)) => parse_map_pages(&body),
            _ => Vec::new(),
        }
    }
}

/// Первая строка `DevToolsActivePort` — порт.
fn parse_port(text: &str) -> Option<u16> {
    text.lines().next()?.trim().parse().ok()
}

fn parse_map_pages(body: &str) -> Vec<Target> {
    let targets: Vec<Target> = serde_json::from_str(body).unwrap_or_default();
    targets.into_iter().filter(|t| t.kind == "page" && t.url.contains(MAP_URL_PART) && !t.ws.is_empty()).collect()
}

/// `ws://127.0.0.1:9222/devtools/page/…` → `127.0.0.1:9222`.
fn ws_host(ws_url: &str) -> Option<&str> {
    let rest = ws_url.strip_prefix("ws://")?;
    let host = rest.split('/').next()?;
    (!host.is_empty()).then_some(host)
}

/// Команда DevTools без параметров; ждёт ответа на неё.
fn call(ws_url: &str, method: &str) -> Result<()> {
    let host = ws_host(ws_url).with_context(|| format!("непонятный адрес DevTools: {ws_url}"))?;
    let addr = host.to_socket_addrs()?.next().with_context(|| format!("адрес не разрешился: {host}"))?;
    let stream = TcpStream::connect_timeout(&addr, TIMEOUT)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let (mut ws, _) = tungstenite::client(ws_url, stream).map_err(|e| anyhow!("WebSocket DevTools: {e}"))?;
    ws.send(Message::text(json!({ "id": 1, "method": method }).to_string()))?;
    let result = loop {
        match ws.read()? {
            Message::Text(t) => {
                let v: serde_json::Value = serde_json::from_str(t.as_str()).unwrap_or_default();
                if v.get("id").and_then(|i| i.as_u64()) == Some(1) {
                    break match v.get("error") {
                        Some(e) => Err(anyhow!("{method}: {e}")),
                        None => Ok(()),
                    };
                }
            }
            Message::Close(_) => break Err(anyhow!("{method}: браузер закрыл соединение")),
            _ => {}
        }
    };
    let _ = ws.close(None);
    let _ = ws.flush();
    result
}

fn find_edge() -> Option<PathBuf> {
    ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .iter()
        .filter_map(|v| std::env::var_os(v))
        .map(|dir| PathBuf::from(dir).join(r"Microsoft\Edge\Application\msedge.exe"))
        .find(|p| p.is_file())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_file() {
        assert_eq!(parse_port("50377\n/devtools/browser/dd93\n"), Some(50377));
        assert_eq!(parse_port(""), None);
        assert_eq!(parse_port("x\n"), None);
    }

    #[test]
    fn only_map_pages() {
        let body = r#"[
            {"type":"background_page","url":"chrome-extension://abc/bg.html","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/A"},
            {"type":"page","url":"https://act.hoyolab.com/ys/app/interactive-map/index.html?lang=ru-ru#/map/2","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/B"},
            {"type":"page","url":"https://www.hoyolab.com/","webSocketDebuggerUrl":"ws://127.0.0.1:1/devtools/page/C"},
            {"type":"page","url":"https://act.hoyolab.com/ys/app/interactive-map/index.html"}
        ]"#;
        let pages = parse_map_pages(body);
        assert_eq!(pages.len(), 1, "страница без webSocketDebuggerUrl (уже под отладкой) пропускается");
        assert!(pages[0].ws.ends_with("/B"));
        assert!(parse_map_pages("not json").is_empty());
    }

    #[test]
    fn ws_host_parse() {
        assert_eq!(ws_host("ws://127.0.0.1:9222/devtools/page/X"), Some("127.0.0.1:9222"));
        assert_eq!(ws_host("wss://h/x"), None);
        assert_eq!(ws_host("ws:///x"), None);
    }
}
