//! Отправка сообщений в Telegram Bot API целиком из оперативной памяти.
//! Скриншот кодируется в JPEG в памяти и отправляется как multipart/form-data;
//! никакие временные файлы не создаются.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use image::codecs::jpeg::JpegEncoder;
use serde_json::{json, Value};

use crate::monitor::UiEvent;
use crate::win;

static REQUEST_ID: AtomicU64 = AtomicU64::new(1);

/// Уникальный номер запроса для сопоставления ответа Telegram.
pub fn next_request_id() -> u64 {
    REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TgKind {
    /// Реальная тревога от монитора (с фото, если удалось снять экран).
    LiveAlert,
    /// Реальный дисконнект: окно «Переподключение» Lineage II.
    Disconnect,
    /// Дополнительное сообщение с результатом OCR убийцы.
    KillerFollowUp,
    /// Кнопка «Тест привязки к боту».
    TestTelegram,
    /// Кнопка «Тест смерти».
    TestDeath,
    /// Кнопка «Тест дисконнекта».
    TestDisconnect,
}

/// Полный кадр клиента L2 в BGRA (top-down), находящийся только в памяти.
#[derive(Clone)]
pub struct RawFrame {
    pub width: usize,
    pub height: usize,
    pub bgra: Vec<u8>,
}

#[derive(Clone)]
pub struct TelegramRequest {
    pub id: u64,
    pub kind: TgKind,
    pub token: String,
    pub chat_id: String,
    pub text: String,
    pub notify_monitor: bool,
    pub client_key: Option<usize>,
    pub photo: Option<Arc<RawFrame>>,
}

#[derive(Clone, Debug)]
pub struct TelegramResult {
    pub id: u64,
    pub kind: TgKind,
    pub ok: bool,
    pub error: Option<String>,
    pub retry_after: Option<u64>,
    pub notify_monitor: bool,
    pub client_key: Option<usize>,
}

/// Запускает фоновый поток отправки. Сообщения обрабатываются по очереди.
pub fn spawn_telegram_worker(
    rx: mpsc::Receiver<TelegramRequest>,
    ui_tx: mpsc::Sender<UiEvent>,
    ack_tx: mpsc::Sender<TelegramResult>,
    ctx: eframe::egui::Context,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("telegram-worker".into())
        .spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .connect_timeout(Duration::from_secs(8))
                .timeout(Duration::from_secs(35))
                .user_agent("L2DeathNotifier/1.0 (Rust)")
                .build();
            let client = match client {
                Ok(c) => c,
                Err(e) => {
                    // Клиент не собрался — отвечаем ошибкой на каждый запрос.
                    while let Ok(req) = rx.recv() {
                        let result = TelegramResult {
                            id: req.id,
                            kind: req.kind,
                            ok: false,
                            error: Some(format!("Не удалось инициализировать сеть: {e}")),
                            retry_after: None,
                            notify_monitor: req.notify_monitor,
                            client_key: req.client_key,
                        };
                        deliver(&result, &ui_tx, &ack_tx, &ctx);
                    }
                    return;
                }
            };

            while let Ok(req) = rx.recv() {
                let outcome = send_request(&client, &req);
                let (ok, error, retry_after) = match outcome {
                    Ok(()) => (true, None, None),
                    Err(error) => {
                        let retry_after = error.retry_after();
                        (false, Some(error.into_message()), retry_after)
                    }
                };
                let result = TelegramResult {
                    id: req.id,
                    kind: req.kind,
                    ok,
                    error,
                    retry_after,
                    notify_monitor: req.notify_monitor,
                    client_key: req.client_key,
                };
                deliver(&result, &ui_tx, &ack_tx, &ctx);
            }
        })
}

fn deliver(
    result: &TelegramResult,
    ui_tx: &mpsc::Sender<UiEvent>,
    ack_tx: &mpsc::Sender<TelegramResult>,
    ctx: &eframe::egui::Context,
) {
    let _ = ui_tx.send(UiEvent::Telegram(result.clone()));
    if result.notify_monitor {
        let _ = ack_tx.send(result.clone());
    }
    ctx.request_repaint();
}

fn send_request(client: &reqwest::blocking::Client, req: &TelegramRequest) -> Result<(), TgError> {
    let token = req.token.trim();
    let chat_id = req.chat_id.trim();
    if token.is_empty() {
        return Err(TgError::Rejected("Не указан токен бота.".into()));
    }
    if !token.contains(':') {
        return Err(TgError::Rejected(
            "Токен выглядит некорректно: ожидается формат 123456:ABC…".into(),
        ));
    }
    if chat_id.is_empty() {
        return Err(TgError::Rejected("Не указан Chat ID.".into()));
    }

    // 1. Если есть кадр — пробуем отправить фото с подписью (sendPhoto).
    if let Some(frame) = &req.photo {
        if let Ok(jpeg) = encode_frame_jpeg(frame) {
            let caption = format!(
                "{}\n📸 Скриншот снят из памяти, без сохранения на диск.",
                req.text
            );
            match send_photo(client, token, chat_id, &caption, jpeg) {
                Ok(()) => return Ok(()),
                // Сеть недоступна — текстовое сообщение тоже не дойдёт, не ждём второй таймаут.
                Err(error @ TgError::Network(_)) => return Err(error),
                // Лимит действует и на текстовый запрос, поэтому сохраняем паузу сервера.
                Err(error @ TgError::RateLimited(_)) => return Err(error),
                // Telegram отклонил фото (размер/формат) — отправляем хотя бы текст.
                Err(TgError::Rejected(_)) => {}
            }
        }
    }

    // 2. Обычное текстовое сообщение (sendMessage).
    send_text(client, token, chat_id, &req.text)
}

/// Причина неудачи запроса к Telegram.
enum TgError {
    /// Сеть/таймаут: повторять другой запрос к Telegram бессмысленно.
    Network(String),
    /// Telegram ответил и отклонил запрос.
    Rejected(String),
    /// Telegram ограничил частоту запросов и указал задержку до повтора.
    RateLimited(u64),
}

impl TgError {
    fn into_message(self) -> String {
        match self {
            TgError::Network(m) | TgError::Rejected(m) => m,
            TgError::RateLimited(seconds) => {
                format!("Telegram ограничил частоту запросов. Повтор через {seconds} с.")
            }
        }
    }

    fn retry_after(&self) -> Option<u64> {
        match self {
            TgError::RateLimited(seconds) => Some(*seconds),
            TgError::Network(_) | TgError::Rejected(_) => None,
        }
    }
}

/// Лимит размера фото для Telegram Bot API (10 МБ). При превышении запрос
/// отклоняется, и вызывающий код откатывается на текстовое уведомление.
const MAX_JPEG_SIZE: usize = 10 * 1024 * 1024;

fn encode_frame_jpeg(frame: &RawFrame) -> Result<Vec<u8>, String> {
    let (w, h) = (frame.width, frame.height);
    if w == 0 || h == 0 || frame.bgra.len() < w * h * 4 {
        return Err("пустой кадр".into());
    }
    let mut rgb = Vec::with_capacity(w * h * 3);
    for px in frame.bgra.chunks_exact(4) {
        rgb.extend_from_slice(&[px[2], px[1], px[0]]);
    }
    let mut out = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut out, 82);
    encoder
        .encode(&rgb, w as u32, h as u32, image::ExtendedColorType::Rgb8)
        .map_err(|e| format!("ошибка кодирования JPEG: {e}"))?;
    if out.len() > MAX_JPEG_SIZE {
        return Err(format!(
            "JPEG слишком большой ({} байт). Уменьшите разрешение окна или область захвата.",
            out.len()
        ));
    }
    Ok(out)
}

fn send_text(
    client: &reqwest::blocking::Client,
    token: &str,
    chat_id: &str,
    text: &str,
) -> Result<(), TgError> {
    let url = format!("https://api.telegram.org/bot{token}/sendMessage");
    let body = json!({
        "chat_id": chat_id,
        "text": text,
        "disable_web_page_preview": true,
    });
    let resp = client
        .post(&url)
        .json(&body)
        .send()
        .map_err(|e| TgError::Network(describe_send_error(&e, token)))?;
    check_response(resp, token)
}

fn send_photo(
    client: &reqwest::blocking::Client,
    token: &str,
    chat_id: &str,
    caption: &str,
    jpeg: Vec<u8>,
) -> Result<(), TgError> {
    use reqwest::blocking::multipart::{Form, Part};

    let url = format!("https://api.telegram.org/bot{token}/sendPhoto");
    let part = Part::bytes(jpeg)
        .file_name("l2-death.jpg")
        .mime_str("image/jpeg")
        .map_err(|e| TgError::Rejected(format!("ошибка подготовки фото: {e}")))?;
    let form = Form::new()
        .text("chat_id", chat_id.to_string())
        .text("caption", caption.to_string())
        .part("photo", part);
    let resp = client
        .post(&url)
        .multipart(form)
        .send()
        .map_err(|e| TgError::Network(describe_send_error(&e, token)))?;
    check_response(resp, token)
}

fn check_response(resp: reqwest::blocking::Response, token: &str) -> Result<(), TgError> {
    let status = resp.status();
    let body = resp.text().unwrap_or_default();
    if let Ok(value) = serde_json::from_str::<Value>(&body) {
        if value.get("ok").and_then(|v| v.as_bool()) == Some(true) {
            return Ok(());
        }
        if value.get("error_code").and_then(Value::as_u64) == Some(429) {
            if let Some(retry_after) = parse_retry_after(&body) {
                return Err(TgError::RateLimited(retry_after));
            }
        }
        let desc = value
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("Telegram отклонил запрос");
        return Err(TgError::Rejected(format!(
            "Telegram: {}",
            sanitize(desc, token)
        )));
    }
    Err(TgError::Rejected(format!(
        "Telegram вернул HTTP {} без JSON-ответа",
        status.as_u16()
    )))
}

fn parse_retry_after(body_json: &str) -> Option<u64> {
    let value: Value = serde_json::from_str(body_json).ok()?;
    if value.get("error_code").and_then(Value::as_u64) != Some(429) {
        return None;
    }
    value.get("parameters")?.get("retry_after")?.as_u64()
}

fn describe_send_error(err: &reqwest::Error, token: &str) -> String {
    if err.is_timeout() {
        "Таймаут соединения с Telegram. Проверьте интернет и повторите.".into()
    } else if err.is_connect() {
        "Не удалось подключиться к Telegram. Проверьте интернет/VPN.".into()
    } else if err.is_body() || err.is_decode() {
        "Ошибка передачи данных в Telegram.".into()
    } else {
        format!(
            "Ошибка сети при обращении к Telegram: {}",
            sanitize(&err.to_string(), token)
        )
    }
}

/// Убирает токен из любого текста ошибки, чтобы он не попал в интерфейс.
fn sanitize(text: &str, token: &str) -> String {
    if token.is_empty() {
        return text.to_string();
    }
    let mut out = text.replace(token, "***");
    // Иногда токен в URL может быть в percent-кодированном виде — на всякий случай.
    if out.contains("bot") {
        if let Some(pos) = out.find("/bot") {
            let rest = &out[pos + 4..];
            if let Some(end) = rest.find('/') {
                let secret = &rest[..end];
                if secret.len() > 8 {
                    out = out.replace(secret, "***");
                }
            }
        }
    }
    out
}

pub fn format_hp(hp_percent: f32) -> String {
    if hp_percent < 0.05 {
        "0%".into()
    } else if hp_percent >= 99.95 {
        "100%".into()
    } else {
        format!("{hp_percent:.1}%")
    }
}

pub fn msg_test_binding() -> String {
    format!(
        "✅ L2 Death Notifier\nСвязь с Telegram работает, привязка к боту настроена верно.\nВремя: {}",
        win::local_time_hms()
    )
}

pub fn msg_test_death() -> String {
    format!(
        "💀 L2 Death Notifier — ТЕСТ\nПерсонаж погиб (имитация). HP: 0%.\nЕсли вы получили это сообщение, уведомления о смерти работают.\nВремя: {}",
        win::local_time_hms()
    )
}

/// Реальные данные для подписи тестовой «смерти»: что показал детектор,
/// какая область/окно сканировались, приложен ли скриншот, соблюдён ли кулдаун.
pub struct TestDeathInfo {
    pub hp_line: String,
    pub detector: String,
    pub region: String,
    pub window: String,
    pub photo: String,
    pub cooldown: String,
}

/// Подпись тестовой «смерти», прошедшей боевой конвейер монитора.
/// Содержит только реальные данные: значения приходят от детектора на
/// настоящем скриншоте, а не захардкожены.
pub fn msg_test_death_caption(info: &TestDeathInfo) -> String {
    format!(
        "🧪 [ТЕСТ] L2: персонаж погиб (имитация смерти)\n{}\n{}\n{}\n{}\n{}\n{}\nВремя: {}",
        info.hp_line,
        info.detector,
        info.region,
        info.window,
        info.photo,
        info.cooldown,
        win::local_time_hms()
    )
}

/// Текст реальной тревоги о смерти. При `killer == Some` строка «Убийца: …»
/// вставляется сразу после строки HP (до строки «Клиент L2 PID»); при None
/// сообщение байт-в-байт прежнее.
pub fn msg_live_alert(hp_percent: f32, pid: u32, killer: Option<&str>) -> String {
    let hp = format_hp(hp_percent);
    let now = win::local_time_hms();
    let killer_line = match killer {
        Some(name) => format!("\nУбийца: {name}"),
        None => String::new(),
    };
    if hp_percent < 0.5 {
        format!(
            "💀 L2: персонаж погиб!\nHP: {hp}{killer_line}\nКлиент L2 PID {pid} • {now}"
        )
    } else {
        format!(
            "⚠️ L2: HP персонажа ниже 15%!\nHP: {hp} (порог 15%){killer_line}\nКлиент L2 PID {pid} • {now}"
        )
    }
}

/// Реальные данные для подписи уведомления о дисконнекте: окно, область
/// сканирования и приложенный кадр.
pub struct DisconnectInfo {
    pub window: String,
    pub region: String,
    pub photo: String,
}

/// Подпись реального дисконнекта (окно «Переподключение» Lineage II).
pub fn msg_disconnect(info: &DisconnectInfo) -> String {
    format!(
        "🔌 [DISCONNECT] L2: обнаружено окно переподключения\nОбнаружен дисконнект / окно переподключения Lineage II\n{}\n{}\n{}\nНажмите «Переподключение» в игре (автоматическое нажатие не выполняется).\nВремя: {}",
        info.window,
        info.region,
        info.photo,
        win::local_time_hms()
    )
}

/// Реальные данные для подписи тестового дисконнекта: детектор, область,
/// окно, фото и кулдаун.
pub struct TestDisconnectInfo {
    pub detector: String,
    pub region: String,
    pub window: String,
    pub photo: String,
    pub cooldown: String,
}

/// Подпись тестового дисконнекта, прошедшего боевой конвейер монитора.
pub fn msg_test_disconnect_caption(info: &TestDisconnectInfo) -> String {
    format!(
        "🧪 [TEST] Дисконнект распознан (симуляция)\n{}\n{}\n{}\n{}\n{}\nВремя: {}",
        info.detector,
        info.region,
        info.window,
        info.photo,
        info.cooldown,
        win::local_time_hms()
    )
}

#[cfg(test)]
mod tests {
    use super::parse_retry_after;

    #[test]
    fn parse_retry_after_reads_telegram_rate_limit_parameter() {
        assert_eq!(
            parse_retry_after(r#"{"ok":false,"error_code":429,"parameters":{"retry_after":30}}"#),
            Some(30)
        );
        assert_eq!(parse_retry_after(r#"{"ok":false,"error_code":429}"#), None);
        assert_eq!(
            parse_retry_after(r#"{"ok":false,"error_code":400,"parameters":{"retry_after":30}}"#),
            None
        );
    }
}
