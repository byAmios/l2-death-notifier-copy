//! Фоновый монитор окна Lineage II.
//!
//! Раз в ~0.5 с находит видимое окно клиента, снимает в оперативную память
//! только верхнюю левую область (где расположен HUD), ищет полосы CP/HP/MP и
//! считает процент HP. Если HP ниже 15% два скана подряд — ставит тревогу в
//! очередь Telegram. Повторно не отправляет, пока HP не восстановится (два
//! скана >= 15%) или HUD не пропадёт с экрана. При ошибке отправки — повторяет
//! с нарастающей паузой, пока HP остаётся низким. На диск ничего не пишется.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{HudRegion, ScanRegion};
use crate::detector::{
    analyze_disconnect, detect_disconnect, detect_hud, simulate_death_hp_zero,
    simulate_disconnect_dialog, BarRect, HudDetection,
};
use crate::telegram::{self, RawFrame, TelegramRequest, TelegramResult, TgKind};
use crate::win::{self, L2Window};

/// Порог тревоги: уведомление при HP строго ниже 15%.
pub const HP_ALERT_PERCENT: f32 = 15.0;

const SCAN_INTERVAL: Duration = Duration::from_millis(500);
/// Сколько сканов подряд нужно для подтверждения низкого HP / восстановления.
const CONFIRM_SCANS: u32 = 2;
const RESURRECTION_FAIL_OPEN: u32 = 5;
/// Безопасный порог HP для снятия защёлки тревоги смерти: защёлка снимается,
/// только пока HP стабильно держится выше этого порога несколько сканов подряд.
const HP_SAFE_PERCENT: f32 = 30.0;
/// Сколько сканов подряд с HP > HP_SAFE_PERCENT нужно, чтобы снять защёлку
/// тревоги смерти (защита от спама при мигании HUD и окне переподключения).
const LATCH_RECOVERY_SCANS: u32 = 3;
/// Сколько сканов окно должно отсутствовать (закрыто), чтобы снова взвести тревогу.
const CLOSED_REARM_SCANS: u32 = 4;
/// Сколько сканов HUD может быть не виден при существующем окне (загрузка, перекрытие),
/// прежде чем тревога снова взведётся. Короткий alt-tab не приводит к повторной отправке.
const HIDDEN_REARM_SCANS: u32 = 40;
/// Сколько сканов без окна хранить состояние, прежде чем забыть его.
const PRUNE_SCANS: u32 = 12;

/// Сентинельный «HWND» тестовой смерти: настоящий handle окна никогда не равен 0.
const TEST_SENTINEL: usize = 0;

/// Кулдаун тестовой «смерти» после успешной доставки: не даёт спамить канал
/// повторными тестами. В окне TEST_COOLDOWN новое нажатие отклоняется (если
/// не включена галочка «игнорировать кулдаун»).
const TEST_COOLDOWN: Duration = Duration::from_secs(60);
const TEST_RETRY_TTL: Duration = Duration::from_secs(120);

fn retry_delay(retry_after: Option<u64>, attempts: u32) -> Duration {
    match retry_after {
        Some(seconds) => Duration::from_secs(seconds.max(1)),
        None => Duration::from_secs(u64::from((3 * attempts).min(15))),
    }
}

/// Кулдаун тестового дисконнекта после успешной доставки (как TEST_COOLDOWN).
const TEST_DISCONNECT_COOLDOWN: Duration = Duration::from_secs(60);

fn test_retry_expired(created: Instant, now: Instant) -> bool {
    now.duration_since(created) > TEST_RETRY_TTL
}

fn state_should_retain(
    window_present: bool,
    missing_streak: u32,
    awaiting_ack: bool,
    disconnect_awaiting: bool,
) -> bool {
    window_present
        || missing_streak < PRUNE_SCANS
        || disconnect_awaiting
        || (awaiting_ack && missing_streak < PRUNE_SCANS * 10)
}

fn region_title_matches(region_title: &str, window_title: &str) -> bool {
    region_title.is_empty() || window_title.eq_ignore_ascii_case(region_title)
}

/// Сколько сканов окно переподключения должно исчезнуть, чтобы состояние
/// сбросилось и следующее появление снова вызвало уведомление.
const DISCONNECT_REARM_SCANS: u32 = 2;

/// Интервал перепроверки окна «Воскрешение», пока тревога о смерти ждёт
/// подтверждения: OCR дорогой (~0.4 c), поэтому при отсутствии окна его не
/// дёргаем на каждом скане, а ждём этот интервал. Первая проверка — сразу.
const RESURRECTION_RECHECK: Duration = Duration::from_millis(1000);
static KILLER_OCR_REQUEST_ID: AtomicU64 = AtomicU64::new(1);

fn alert_requires_resurrection(hp: f32) -> bool {
    hp < 1.0
}

fn next_killer_ocr_request_id() -> u64 {
    KILLER_OCR_REQUEST_ID.fetch_add(1, Ordering::Relaxed)
}

fn killer_follow_up_text(name: &str, pid: u32) -> String {
    format!("Убийца: {name} (клиент L2 PID {pid})")
}

fn killer_response_matches(
    expected_request_id: Option<u64>,
    response_request_id: u64,
    expected_pid: u32,
    current_pid: Option<u32>,
) -> bool {
    expected_request_id == Some(response_request_id) && current_pid == Some(expected_pid)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ResurrectionAction {
    Confirmed,
    Hold(u32),
    FailOpen,
}

fn resurrection_response_action(result: Result<bool, ()>, fail_streak: u32) -> ResurrectionAction {
    if result == Ok(true) {
        ResurrectionAction::Confirmed
    } else {
        let next_streak = fail_streak.saturating_add(1);
        if next_streak >= RESURRECTION_FAIL_OPEN {
            ResurrectionAction::FailOpen
        } else {
            ResurrectionAction::Hold(next_streak)
        }
    }
}

/// Захватываемая часть клиента: 60% ширины и 50% высоты (верхний левый угол).
const CAPTURE_W_PERCENT: i32 = 60;
const CAPTURE_H_PERCENT: i32 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Severity {
    Ok,
    Info,
    Warn,
    Danger,
}

/// Краткое состояние монитора для значка в трее и его подсказки.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonitorState {
    /// Первый скан ещё не завершён.
    Starting,
    /// Ни одного окна Lineage II не найдено.
    NoGameWindow,
    /// Окно игры есть, но полосы HUD не видны (перекрытие/загрузка).
    HudNotFound,
    /// HP ниже порога: ждём подтверждающий скан.
    LowHpConfirming,
    /// Тревога отправляется в Telegram и ждёт ответа.
    SendingAlert,
    /// Отправка тревоги не удалась — ожидается повтор.
    AlertSendFailed,
    /// HP ниже порога, тревога взведена и ждёт своей отправки.
    AlertArmed,
    /// Тревога доставлена; повторно не отправляется до восстановления HP.
    AlertSent,
    /// HUD найден, HP в норме, мониторинг работает.
    Monitoring,
}

/// Кадр полностью чёрный/почти однотонный (exclusive fullscreen: GDI-захват
/// даёт чёрный буфер)? Средняя яркость < 3 и разброс яркости ≤ 8 — детектору
/// такой кадр ничего не скажет, не крутим вхолостую и предупреждаем UI.
fn is_black_frame(img: &win::CapturedImage) -> bool {
    let mut sum = 0u64;
    let mut n = 0u64;
    let mut min = 255i32;
    let mut max = 0i32;
    let mut y = 0usize;
    while y < img.height {
        let mut x = 0usize;
        while x < img.width {
            let i = (y * img.width + x) * 4;
            let l = (img.bgra[i + 2] as i32 + img.bgra[i + 1] as i32 + img.bgra[i] as i32) / 3;
            sum += l as u64;
            n += 1;
            if l < min {
                min = l;
            }
            if l > max {
                max = l;
            }
            x += 4;
        }
        y += 4;
    }
    if n == 0 {
        return false;
    }
    (sum as f32 / n as f32) < 3.0 && (max - min) <= 8
}

/// Состояние мониторинга для отображения в интерфейсе.
#[derive(Clone, Debug)]
pub struct MonitorStatus {
    pub severity: Severity,
    /// Машинное состояние (для значка трея и подсказки).
    pub state: MonitorState,
    pub headline: String,
    pub detail: String,
    /// Текущий HP в процентах, если HUD найден на экране.
    pub hp_percent: Option<f32>,
    pub pid: Option<u32>,
    pub updated: String,
}

impl Default for MonitorStatus {
    fn default() -> Self {
        Self {
            severity: Severity::Info,
            state: MonitorState::Starting,
            headline: "Запуск мониторинга…".into(),
            detail: "Программа ищет окно Lineage II.".into(),
            hp_percent: None,
            pid: None,
            updated: String::new(),
        }
    }
}

/// События фоновых потоков для интерфейса.
#[derive(Clone, Debug)]
pub enum UiEvent {
    Telegram(TelegramResult),
    Monitor(MonitorStatus),
    /// Тестовая «смерть» отклонена кулдауном монитора или отсутствием данных
    /// (текст для UI).
    TestDeathRejected(String),
    /// Тестовая «смерть» запущена: снят реальный скриншот, прогнан детектор,
    /// запрос поставлен в очередь Telegram.
    TestDeathFired(TestDeathNotice),
    /// Тестовый дисконнект отклонён (кулдаун, нет окна, нет настроек).
    TestDisconnectRejected(String),
    /// Тестовый дисконнект запущен: имитация нарисована на копии кадра,
    /// детектор распознал её сам, запрос поставлен в очередь Telegram.
    TestDisconnectFired(TestDeathNotice),
    /// Результат кнопки «Тест OCR»: распознанный текст (или причина) +
    /// итоговая строка убийцы/причины + опциональный кроп области чата
    /// (BGRA-байты, ширина, высота) для мини-превью + время распознавания
    /// в миллисекундах + выбранные теги языков OCR + размер кадра
    /// до/после предобработки («WxH → WxH», пусто если нет).
    TestOcrResult(
        String,
        Option<(Vec<u8>, usize, usize)>,
        u128,
        String,
        String,
        String,
    ),
}

/// Детали запущенной тестовой «смерти» — для статуса «последний тест» в UI.
#[derive(Clone, Debug)]
pub struct TestDeathNotice {
    /// Что показал детектор на реальном скриншоте области сканирования.
    pub detector: String,
    /// Какая область сканировалась (ручная или автоматическая).
    pub region: String,
    /// Окно игры (размер клиента, PID).
    pub window: String,
    /// Приложен ли скриншот к сообщению в Telegram.
    pub photo_attached: bool,
    /// Состояние кулдауна: «соблюдён», «обойдён» или «не применялся».
    pub cooldown: String,
}

/// Тестовое событие «смерти» от интерфейса: монитор прогоняет полный боевой
/// конвейер — реальный скриншот области сканирования, детектор, кулдаун и
/// отправку в Telegram через ту же функцию, что и реальная тревога.
#[derive(Clone, Debug)]
pub struct TestDeathEvent {
    /// Название окна для лога (например, «TEST WINDOW (симуляция)»).
    pub window_title: String,
    /// Время нажатия кнопки в интерфейсе.
    pub requested_at: SystemTime,
    pub created: Instant,
    /// Обойти кулдаун (галочка «игнорировать кулдаун»): тест отправляется и
    /// внутри окна кулдауна, с пометкой в сообщении и логе.
    pub bypass_cooldown: bool,
}

/// Тестовое событие «дисконнекта» от интерфейса: монитор рисует имитацию окна
/// «Переподключение» на копии кадра области сканирования, прогоняет настоящий
/// детектор (без force) и отправляет через общий конвейер Telegram.
#[derive(Clone, Debug)]
pub struct TestDisconnectEvent {
    /// Название окна для лога.
    pub window_title: String,
    /// Время нажатия кнопки в интерфейсе.
    pub requested_at: SystemTime,
    /// Обойти кулдаун (галочка «игнорировать кулдаун»).
    pub bypass_cooldown: bool,
}

/// Актуальные данные подключения (общие для GUI и фонового монитора).
#[derive(Clone, Debug)]
pub struct MonitorConfig {
    pub token: String,
    pub chat_id: String,
    /// Ручная область сканирования, привязанная к окну: доли от текущего
    /// размера клиента (None = авто-поиск в левом верхнем углу).
    pub scan_region: Option<ScanRegion>,
    /// Устаревшая область в пикселях (ключ `"HpRegion"` старых config.json).
    pub hp_region: Option<HudRegion>,
    /// Детектор окна «Переподключение» (включён по умолчанию).
    pub enable_disconnect_detection: bool,
    /// Минимальный интервал между тревогами в секундах (защита от спама):
    /// перед отправкой любой тревоги (смерть/дисконнект) проверяется, сколько
    /// времени прошло с последней отправки.
    pub min_alert_interval_sec: u32,
    /// Определение убийцы по области чата (OCR): при false путь OCR не
    /// выполняется вовсе (ни захвата, ни процесса PowerShell), текст тревоги
    /// о смерти не меняется.
    pub enable_killer_ocr: bool,
    /// Область чата для OCR убийцы: доли клиентской области окна L2
    /// (None — область не выбрана, OCR не вызывается).
    pub chat_region: Option<ScanRegion>,
    /// Предпочтительный язык OCR убийцы («Авто»/«Русский»/«English»;
    /// старые теги «ru»/«en» тоже нормализуются в ocr.rs).
    pub ocr_language: String,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            token: String::new(),
            chat_id: String::new(),
            scan_region: None,
            hp_region: None,
            enable_disconnect_detection: true,
            min_alert_interval_sec: 300,
            enable_killer_ocr: false,
            chat_region: None,
            ocr_language: "Авто".to_string(),
        }
    }
}

/// Результат одного сканирования окна L2.
#[derive(Clone, Debug)]
pub struct WindowScan {
    pub capture_ok: bool,
    pub capture_w: usize,
    pub capture_h: usize,
    /// HUD найден на снимке (независимо от перекрытия).
    pub detected: Option<HudDetection>,
    /// В точках HUD верхним окном является именно это окно L2.
    pub on_top: bool,
}

/// Разрешает область сканирования в пиксели клиентской области окна L2:
/// доли, привязанные к окну (`region`) → пиксели старого формата (`legacy`)
/// → авто (левый верхний угол 60%×50%). Область применяется, только если
/// заголовок окна совпадает с заголовком области (пустой заголовок = любое
/// окно); при несовпадении — откат на legacy/авто. Используется и боевым
/// сканом (scan_window), и тестом смерти — захват всегда одной и той же
/// области.
fn resolve_scan_rect(
    w: &L2Window,
    region: Option<&ScanRegion>,
    legacy: Option<HudRegion>,
) -> (i32, i32, i32, i32) {
    let region = region.filter(|r| region_title_matches(&r.window_title, &w.title));
    match (region, legacy) {
        (Some(r), _) => {
            // Доли → пиксели текущего размера клиента: область не «съезжает»
            // при ресайзе окна и смене масштаба Windows.
            let (x, y, pw, ph) = r.to_px(w.client_w, w.client_h);
            let x = x.clamp(0, w.client_w.saturating_sub(1));
            let y = y.clamp(0, w.client_h.saturating_sub(1));
            // Минимальный размер 20×20 px — defensive на случай битого конфига.
            let cw = pw.clamp(20, (w.client_w - x).max(20));
            let ch = ph.clamp(20, (w.client_h - y).max(20));
            (x, y, cw, ch)
        }
        (None, Some(r)) => {
            let x = r.x.clamp(0, w.client_w.saturating_sub(1));
            let y = r.y.clamp(0, w.client_h.saturating_sub(1));
            let cw = r.w.clamp(1, (w.client_w - x).max(1));
            let ch = r.h.clamp(1, (w.client_h - y).max(1));
            (x, y, cw, ch)
        }
        (None, None) => {
            let cw = (w.client_w * CAPTURE_W_PERCENT / 100)
                .max(120)
                .min(w.client_w);
            let ch = (w.client_h * CAPTURE_H_PERCENT / 100)
                .max(60)
                .min(w.client_h);
            (0, 0, cw, ch)
        }
    }
}

/// Точки проверки перекрытия в координатах клиентской области.
fn hud_check_points(hp: &BarRect, mp: &BarRect, client_w: i32, client_h: i32) -> Vec<(i32, i32)> {
    let max_x = client_w.saturating_sub(1).max(0);
    let max_y = client_h.saturating_sub(1).max(0);
    let clamp_point = |x: i32, y: i32| (x.clamp(0, max_x), y.clamp(0, max_y));

    let mut points = Vec::with_capacity(6);
    for rect in [hp, mp] {
        let (x, y) = rect.center();
        points.push(clamp_point(x, y));
    }
    for rect in [hp, mp] {
        let y = (rect.y0 + rect.y1) / 2;
        points.push(clamp_point(rect.x0.saturating_add(2), y));
        points.push(clamp_point(rect.x1.saturating_sub(2), y));
    }
    points
}

/// Центральный кроп клиентской области для детектора дисконнекта: 60% ширины
/// и 55% высоты по центру (x: 20%..80%, y: 20%..75%). Окно «Переподключение»
/// появляется в центре клиента, поэтому детектор НЕ зависит от ручной области
/// HUD (она может быть в углу). Захват отдельный от `scan_window`/области HUD.
/// Ошибка — если окно слишком маленькое (кроп меньше минимума 200×120 px).
fn resolve_disconnect_rect(client_w: i32, client_h: i32) -> Result<(i32, i32, i32, i32), String> {
    let x0 = client_w * 20 / 100;
    let x1 = client_w * 80 / 100;
    let y0 = client_h * 20 / 100;
    let y1 = client_h * 75 / 100;
    let cw = x1 - x0;
    let ch = y1 - y0;
    if cw < 200 || ch < 120 {
        return Err(format!(
            "окно {}×{} px слишком маленькое для детектора дисконнекта: центральный кроп {}×{} px меньше минимума 200×120 px",
            client_w, client_h, cw, ch
        ));
    }
    Ok((x0, y0, cw, ch))
}

/// Разрешает область чата для OCR в пиксели клиентской области окна L2:
/// Доли `region` → пиксели текущего размера клиента, срезка по границам окна.
/// `None`, если заголовок не совпадает или область меньше 8×8 px.
fn resolve_chat_rect(w: &L2Window, region: &ScanRegion) -> Option<(i32, i32, i32, i32)> {
    if !region_title_matches(&region.window_title, &w.title) {
        return None;
    }
    let (x, y, pw, ph) = region.to_px(w.client_w, w.client_h);
    let x = x.clamp(0, w.client_w.saturating_sub(1));
    let y = y.clamp(0, w.client_h.saturating_sub(1));
    let cw = pw.clamp(1, (w.client_w - x).max(1));
    let ch = ph.clamp(1, (w.client_h - y).max(1));
    if cw < 8 || ch < 8 {
        return None;
    }
    Some((x, y, cw, ch))
}

/// Снимает область HUD окна L2 и ищет в ней полоски. Только чтение экрана.
///
/// Приоритет: `region` (доли клиентской области, привязанные к заголовку окна)
/// → `legacy` (пиксели из старого config.json) → авто (левый верхний угол
/// 60%×50%). Область применяется, только если заголовок окна совпадает с
/// заголовком области (пустой заголовок = любое окно). Пороги `detect_hud`
/// привязаны к `client_w`, поэтому вырезанная подобласть анализируется так же,
/// как полный снимок.
pub fn scan_window(
    w: &L2Window,
    region: Option<&ScanRegion>,
    legacy: Option<HudRegion>,
) -> WindowScan {
    // Начало захвата (смещение от левого верхнего угла клиента) и размеры
    // кадра — то же разрешение области, что и у теста смерти.
    let (ox, oy, cw, ch) = resolve_scan_rect(w, region, legacy);
    let Some(img) = win::capture_screen_region(w.origin_x + ox, w.origin_y + oy, cw, ch) else {
        return WindowScan {
            capture_ok: false,
            capture_w: 0,
            capture_h: 0,
            detected: None,
            on_top: false,
        };
    };
    let detected = detect_hud(&img.bgra, img.width, img.height, w.client_w as usize);
    let on_top = match &detected {
        Some(d) => {
            let hp = BarRect {
                x0: d.hp_rect.x0.saturating_add(ox),
                y0: d.hp_rect.y0.saturating_add(oy),
                x1: d.hp_rect.x1.saturating_add(ox),
                y1: d.hp_rect.y1.saturating_add(oy),
            };
            let mp = BarRect {
                x0: d.mp_rect.x0.saturating_add(ox),
                y0: d.mp_rect.y0.saturating_add(oy),
                x1: d.mp_rect.x1.saturating_add(ox),
                y1: d.mp_rect.y1.saturating_add(oy),
            };
            hud_check_points(&hp, &mp, w.client_w, w.client_h)
                .into_iter()
                .all(|(x, y)| win::is_l2_on_top_at(w.hwnd, w.origin_x + x, w.origin_y + y))
        }
        None => false,
    };
    WindowScan {
        capture_ok: true,
        capture_w: img.width,
        capture_h: img.height,
        detected,
        on_top,
    }
}

/// Симулирует смерть на копии реального кадра области сканирования (в памяти):
/// закрашивает заливку HP так, как это выглядит при 0%, и прогоняет
/// изменённый кадр через настоящий детектор. Реальный экран, окно игры и
/// состояние монитора не затрагиваются — копия живёт только в рамках теста.
fn make_simulated_death_frame(
    real_crop: &RawFrame,
    client_w: usize,
) -> Result<(RawFrame, HudDetection), String> {
    let mut data = real_crop.bgra.clone();
    let det = simulate_death_hp_zero(&mut data, real_crop.width, real_crop.height, client_w)?;
    Ok((
        RawFrame {
            width: real_crop.width,
            height: real_crop.height,
            bgra: data,
        },
        det,
    ))
}

/// Симулирует окно «Переподключение» на копии реального кадра области
/// сканирования (в памяти): рисует имитацию тёмного диалога с зелёной и
/// тёмно-красной кнопками. Реальный экран, окно игры и состояние монитора не
/// затрагиваются — копия живёт только в рамках теста. Распознавание имитации
/// настоящим детектором (`detect_disconnect`) выполняет вызывающий код.
fn make_simulated_disconnect_frame(real_crop: &RawFrame) -> Result<RawFrame, String> {
    let mut data = real_crop.bgra.clone();
    simulate_disconnect_dialog(&mut data, real_crop.width, real_crop.height)?;
    Ok(RawFrame {
        width: real_crop.width,
        height: real_crop.height,
        bgra: data,
    })
}

/// Состояние тревоги для одного клиента L2 (по HWND).
struct ClientState {
    low_streak: u32,
    high_streak: u32,
    missing_streak: u32,
    /// Тревога взведена: при HP < 15% можно отправлять уведомление.
    armed: bool,
    /// Уведомление отправлено в очередь Telegram и ждёт ответа.
    awaiting_ack: bool,
    /// Последняя отправка не удалась — нужен повтор, когда HP всё ещё низкий.
    retry_pending: bool,
    attempts: u32,
    next_retry: Option<Instant>,
    last_ack_ok: Option<bool>,
    last_error: Option<String>,
    last_alert_hms: Option<String>,
    // --- Дисконнект (окно «Переподключение») — отдельное состояние, не
    // --- смешивается с тревогой смерти.
    /// Сколько сканов подряд окно переподключения не видно (для сброса взвода).
    disconnect_missing: u32,
    /// Сколько сканов подряд окно переподключения видно.
    disconnect_seen_streak: u32,
    /// Уведомление о дисконнекте взведено: при появлении окна можно отправлять.
    disconnect_armed: bool,
    /// Уведомление о дисконнекте отправлено в очередь и ждёт ответа.
    disconnect_awaiting: bool,
    /// Повторная отправка дисконнекта не удалась — нужен повтор, пока окно висит.
    disconnect_retry_pending: bool,
    disconnect_attempts: u32,
    disconnect_next_retry: Option<Instant>,
    disconnect_last_error: Option<String>,
    last_alert_at: Option<Instant>,
    /// Последний известный PID окна: смена PID = персонаж/окно сменились.
    last_pid: u32,
    /// Защёлка тревоги смерти: пока true, повторные уведомления о смерти не
    /// отправляются, даже если HP снова 0% (HUD мигает при смерти/дисконнекте,
    /// состояние перевзводится — без защёлки канал заспамливается).
    death_latched: bool,
    /// Сколько сканов подряд HP держится выше HP_SAFE_PERCENT (снятие защёлки).
    latch_recovery_streak: u32,
    /// Когда в последний раз проверялось окно «Воскрешение» для подтверждения
    /// смерти (троттлинг дорогого OCR). `None` — проверки ещё не было.
    resurrection_check_at: Option<Instant>,
    /// Смерть «зависла» в ожидании подтверждения окном «Воскрешение»: HP 0%,
    /// но окна нет (баг/телепорт/ресинк — персонаж жив). Тревога не стреляет,
    /// и дисконнект не объединяется с «зависшей» тревогой смерти.
    death_hold: bool,
    resurrection_fail_streak: u32,
    resurrection_fail_open: bool,
    resurrection_in_flight: bool,
    resurrection_stale_responses: u32,
    resurrection_disc_seen: bool,
    last_hp_percent: Option<f32>,
    killer_ocr_started: bool,
    killer_ocr_pending: Option<KillerOcrPending>,
}

#[derive(Clone, Copy)]
struct KillerOcrPending {
    request_id: u64,
    pid: u32,
}

impl ClientState {
    fn new() -> Self {
        Self {
            low_streak: 0,
            high_streak: 0,
            missing_streak: 0,
            armed: true,
            awaiting_ack: false,
            retry_pending: false,
            attempts: 0,
            next_retry: None,
            last_ack_ok: None,
            last_error: None,
            last_alert_hms: None,
            disconnect_missing: 0,
            disconnect_seen_streak: 0,
            disconnect_armed: true,
            disconnect_awaiting: false,
            disconnect_retry_pending: false,
            disconnect_attempts: 0,
            disconnect_next_retry: None,
            disconnect_last_error: None,
            last_alert_at: None,
            last_pid: 0,
            death_latched: false,
            latch_recovery_streak: 0,
            resurrection_check_at: None,
            death_hold: false,
            resurrection_fail_streak: 0,
            resurrection_fail_open: false,
            resurrection_in_flight: false,
            resurrection_stale_responses: 0,
            resurrection_disc_seen: false,
            last_hp_percent: None,
            killer_ocr_started: false,
            killer_ocr_pending: None,
        }
    }

    /// Считает серии HP и снимает защёлку тревоги смерти, когда HP стабильно
    /// выше безопасного порога LATCH_RECOVERY_SCANS сканов подряд. Пропавший
    /// HUD и окно переподключения защёлку НЕ снимают: метод вызывается только
    /// при видимом HUD.
    fn track_hp(&mut self, hp: f32) {
        self.last_hp_percent = Some(hp);
        if hp < HP_ALERT_PERCENT {
            self.low_streak = self.low_streak.saturating_add(1);
            self.high_streak = 0;
            self.latch_recovery_streak = 0;
        } else {
            self.high_streak = self.high_streak.saturating_add(1);
            self.low_streak = 0;
            // Персонаж снова жив (HP восстановился после бага/ресинка):
            // сняаем удержание ложной смерти и таймер перепроверки окна.
            self.death_hold = false;
            self.resurrection_fail_streak = 0;
            self.resurrection_fail_open = false;
            self.resurrection_check_at = None;
            self.reset_resurrection_in_flight();
            self.killer_ocr_started = false;
            self.killer_ocr_pending = None;
            if hp > HP_SAFE_PERCENT {
                self.latch_recovery_streak = self.latch_recovery_streak.saturating_add(1);
                if self.latch_recovery_streak >= LATCH_RECOVERY_SCANS && self.death_latched {
                    self.death_latched = false;
                    self.latch_recovery_streak = 0;
                }
            } else {
                self.latch_recovery_streak = 0;
            }
        }
    }

    /// Фиксирует PID окна: смена PID (персонаж/окно сменились) снимает защёлку
    /// тревоги смерти. Первый вызов только запоминает PID.
    fn note_pid(&mut self, pid: u32) {
        if self.last_pid != 0 && self.last_pid != pid {
            self.death_latched = false;
            self.latch_recovery_streak = 0;
            self.death_hold = false;
            self.resurrection_fail_streak = 0;
            self.resurrection_fail_open = false;
            self.resurrection_check_at = None;
            self.reset_resurrection_in_flight();
            self.killer_ocr_started = false;
            self.killer_ocr_pending = None;
            self.disconnect_seen_streak = 0;
        }
        self.last_pid = pid;
    }

    fn rearm(&mut self) {
        self.armed = true;
        self.retry_pending = false;
        self.attempts = 0;
        self.next_retry = None;
        self.last_error = None;
        self.last_ack_ok = None;
        self.last_alert_hms = None;
        self.death_hold = false;
        self.resurrection_fail_streak = 0;
        self.resurrection_fail_open = false;
        self.resurrection_check_at = None;
        self.reset_resurrection_in_flight();
        self.killer_ocr_started = false;
        self.killer_ocr_pending = None;
    }

    /// Пора ли проверять окно «Воскрешение» в этом скане: удержания нет —
    /// проверка идёт сразу; при удержании OCR дорого (~0.4 c), поэтому
    /// ждём `resurrection_check_at` (троттлинг раз в RESURRECTION_RECHECK).
    fn resurrection_check_due(&self, now: Instant) -> bool {
        !self.death_hold || self.resurrection_check_at.is_none_or(|t| now >= t)
    }

    fn reset_resurrection_in_flight(&mut self) {
        if self.resurrection_in_flight {
            self.resurrection_stale_responses = self.resurrection_stale_responses.saturating_add(1);
        }
        self.resurrection_in_flight = false;
    }

    /// Сбрасывает взвод уведомления о дисконнекте (окно исчезло — следующее
    /// появление снова вызовёт уведомление).
    fn rearm_disconnect(&mut self) {
        self.disconnect_seen_streak = 0;
        self.disconnect_armed = true;
        self.disconnect_retry_pending = false;
        self.disconnect_attempts = 0;
        self.disconnect_next_retry = None;
        self.disconnect_last_error = None;
    }

    fn track_disconnect_seen(&mut self, seen: bool) -> bool {
        if seen {
            self.disconnect_seen_streak = self.disconnect_seen_streak.saturating_add(1);
        } else {
            self.disconnect_seen_streak = 0;
        }
        self.disconnect_seen_streak >= CONFIRM_SCANS
    }
}

/// Боевой пайплайн «выстрела» — используется и реальной тревогой (scan_once),
/// и тестовой «смертью» (run_test_death): ставит запрос в очередь Telegram,
/// снимает взвод и ждёт ответа; при недоступности очереди — повтор с бэкоффом.
fn fire_alert(
    tg_tx: &mpsc::Sender<TelegramRequest>,
    st: &mut ClientState,
    kind: TgKind,
    client_key: usize,
    token: String,
    chat_id: String,
    text: String,
    photo: Option<Arc<RawFrame>>,
    now: Instant,
) -> bool {
    let req = TelegramRequest {
        id: telegram::next_request_id(),
        kind,
        token,
        chat_id,
        text,
        notify_monitor: true,
        client_key: Some(client_key),
        photo,
    };
    let sent = tg_tx.send(req).is_ok();
    st.armed = false;
    st.attempts = st.attempts.saturating_add(1);
    st.last_ack_ok = None;
    if sent {
        st.awaiting_ack = true;
        st.retry_pending = false;
        st.next_retry = None;
        st.last_error = None;
        st.last_alert_hms = Some(win::local_time_hms());
        if kind == TgKind::LiveAlert {
            // Защёлка смерти: пока персонаж не восстановится (HP стабильно
            // выше порога), повторные уведомления о смерти не отправляются.
            st.death_latched = true;
        }
    } else {
        st.retry_pending = true;
        st.next_retry = Some(now + Duration::from_secs(5));
        st.last_error = Some("Очередь Telegram недоступна".into());
    }
    sent
}

fn fire_death_alert(
    tg_tx: &mpsc::Sender<TelegramRequest>,
    ocr_request_tx: &mpsc::Sender<OcrRequest>,
    st: &mut ClientState,
    w: &L2Window,
    enable_killer_ocr: bool,
    chat_region: Option<&ScanRegion>,
    ocr_language: &str,
    hp: f32,
    disc_seen_any: bool,
    token: String,
    chat_id: String,
    now: Instant,
) -> bool {
    let text = merged_death_text(hp, w.pid, disc_seen_any, None);
    let photo =
        win::capture_screen_region(w.origin_x, w.origin_y, w.client_w, w.client_h).map(|img| {
            Arc::new(RawFrame {
                width: img.width,
                height: img.height,
                bgra: img.bgra,
            })
        });
    let sent = fire_alert(
        tg_tx,
        st,
        TgKind::LiveAlert,
        w.hwnd,
        token,
        chat_id,
        text,
        photo,
        now,
    );
    if sent && hp < 1.0 && enable_killer_ocr && !st.killer_ocr_started {
        st.killer_ocr_started = true;
        match chat_region {
            Some(region) => match resolve_chat_rect(w, region) {
                Some((cx, cy, cw, ch)) => {
                    match win::capture_screen_region(w.origin_x + cx, w.origin_y + cy, cw, ch) {
                        Some(img) => {
                            let request_id = next_killer_ocr_request_id();
                            let request = OcrRequest::Killer {
                                hwnd: w.hwnd,
                                request_id,
                                bgra: img.bgra,
                                w: img.width,
                                h: img.height,
                                lang: ocr_language.to_string(),
                            };
                            match ocr_request_tx.send(request) {
                                Ok(()) => {
                                    st.killer_ocr_pending = Some(KillerOcrPending {
                                        request_id,
                                        pid: w.pid,
                                    });
                                }
                                Err(error) => {
                                    eprintln!("[OCR] не удалось поставить распознавание убийцы в очередь: {error}");
                                }
                            }
                        }
                        None => {
                            eprintln!("[OCR] захват области чата не удался");
                        }
                    }
                }
                None => {
                    eprintln!("[OCR] область чата не подходит окну или меньше 8×8 px");
                }
            },
            None => {
                eprintln!("[OCR] область чата не выбрана");
            }
        }
    }
    sent
}

/// Минимальный интервал между тревогами: true, если новая тревога подавлена
/// (прошло меньше `min_sec` секунд с последней отправки).
fn alert_interval_suppressed(last: Option<Instant>, now: Instant, min_sec: u32) -> bool {
    match last {
        None => false,
        Some(t) => now.duration_since(t).as_secs() < u64::from(min_sec),
    }
}

/// Фиксирует подавление тревоги по интервалу: лог + заметка для интерфейса.
fn suppress_alert(
    note: &mut Option<String>,
    last: Option<Instant>,
    now: Instant,
    min_sec: u32,
    what: &str,
) {
    let ago = last.map(|t| now.duration_since(t).as_secs()).unwrap_or(0);
    eprintln!(
        "[ALERT] тревога «{what}» подавлена по интервалу: предыдущее уведомление {ago} сек назад, минимум {min_sec} сек"
    );
    *note = Some(format!(
        "Тревога «{what}» подавлена по интервалу: предыдущее уведомление {ago} сек назад (минимум {min_sec} сек)."
    ));
}

/// Предикат «смерть к отправке»: защёлка не висит, удержания по окну
/// «Воскрешение» нет, подтверждения Telegram не ждём, взвод есть (или
/// повтор). Вынесено из `death_due_now` для юнит-тестов.
fn death_state_due(st: &ClientState) -> bool {
    !st.death_latched
        // Зависшая смерть (окно «Воскрешение» не подтверждено) не считается
        // «смертью к отправке»: дисконнект в этом случае уходит отдельно.
        && !st.death_hold
        && !st.awaiting_ack
        && (st.armed || st.retry_pending)
}

fn death_due_now(states: &HashMap<usize, ClientState>, hwnd: usize) -> bool {
    states
        .get(&hwnd)
        .is_some_and(|st| death_state_due(st) && st.low_streak.saturating_add(1) >= CONFIRM_SCANS)
}

fn apply_resurrection_result(
    st: &mut ClientState,
    result: Result<bool, ()>,
    error: Option<&str>,
    hp: f32,
    now: Instant,
) -> bool {
    if let Some(error) = error {
        eprintln!("[RESURRECTION] проверка окна «Воскрешение» не удалась: {error}");
    }
    match resurrection_response_action(result, st.resurrection_fail_streak) {
        ResurrectionAction::Confirmed => {
            st.resurrection_fail_streak = 0;
            st.resurrection_fail_open = false;
            st.death_hold = false;
            true
        }
        ResurrectionAction::Hold(fail_streak) => {
            st.resurrection_fail_streak = fail_streak;
            st.resurrection_fail_open = false;
            st.death_hold = true;
            st.resurrection_check_at = Some(now + RESURRECTION_RECHECK);
            eprintln!(
                "[RESURRECTION] HP {:.1}%, но окно «Воскрешение» не подтверждено — тревога отложена, перепроверка через 1 с",
                hp
            );
            false
        }
        ResurrectionAction::FailOpen => {
            st.death_hold = false;
            st.resurrection_fail_streak = 0;
            st.resurrection_fail_open = true;
            eprintln!("[RESURRECTION] окно Воскрешение не подтверждено (OCR недоступен), отправляю без подтверждения");
            true
        }
    }
}

enum OcrRequest {
    Resurrection {
        hwnd: usize,
        bgra: Vec<u8>,
        w: usize,
        h: usize,
        lang: String,
    },
    Killer {
        hwnd: usize,
        request_id: u64,
        bgra: Vec<u8>,
        w: usize,
        h: usize,
        lang: String,
    },
}

enum OcrResponse {
    Resurrection {
        hwnd: usize,
        confirmed: bool,
        error: Option<String>,
    },
    Killer {
        hwnd: usize,
        request_id: u64,
        name: Option<String>,
        reason: Option<String>,
    },
}

fn resurrection_ocr_worker(
    request_rx: mpsc::Receiver<OcrRequest>,
    response_tx: mpsc::Sender<OcrResponse>,
) {
    while let Ok(request) = request_rx.recv() {
        match request {
            OcrRequest::Resurrection {
                hwnd,
                bgra,
                w,
                h,
                lang,
            } => {
                let response = match crate::ocr::recognize_text(&bgra, w, h, &lang) {
                    Ok(out) => OcrResponse::Resurrection {
                        hwnd,
                        confirmed: crate::ocr::resurrection_text_found(&out.text),
                        error: None,
                    },
                    Err(error) => OcrResponse::Resurrection {
                        hwnd,
                        confirmed: false,
                        error: Some(error),
                    },
                };
                if response_tx.send(response).is_err() {
                    break;
                }
            }
            OcrRequest::Killer {
                hwnd,
                request_id,
                bgra,
                w,
                h,
                lang,
            } => {
                let (name, reason) = crate::ocr::detect_killer(true, &bgra, w, h, &lang);
                let response = OcrResponse::Killer {
                    hwnd,
                    request_id,
                    name,
                    reason,
                };
                if response_tx.send(response).is_err() {
                    break;
                }
            }
        }
    }
}

/// Захватывает центральную область окна для последующего распознавания в OCR-воркере.
fn capture_resurrection_frame(w: &L2Window) -> Result<(Vec<u8>, usize, usize), String> {
    let (cx, cy, cw, ch) = resolve_disconnect_rect(w.client_w, w.client_h)?;
    let img = win::capture_screen_region(w.origin_x + cx, w.origin_y + cy, cw, ch)
        .ok_or_else(|| "захват центральной области клиента не удался".to_string())?;
    Ok((img.bgra, img.width, img.height))
}

/// Подпись тревоги смерти: когда в том же скане видно окно «Переподключение»,
/// смерть и дисконнект объединяются в ОДНО сообщение (а не два подряд).
/// `killer` — имя убийцы из OCR чата (None — строка «Убийца» не добавляется,
/// сообщение остаётся прежним).
fn merged_death_text(hp: f32, pid: u32, disc_seen: bool, killer: Option<&str>) -> String {
    let mut text = telegram::msg_live_alert(hp, pid, killer);
    if disc_seen {
        text.push_str("\nТакже обнаружено окно «Переподключение» — связь с сервером потеряна.");
    }
    text
}

/// Сообщает интерфейсу об отклонении теста (кулдаун, нет окна, нет настроек).
fn reject_test(ui_tx: &mpsc::Sender<UiEvent>, text: &str) {
    let _ = ui_tx.send(UiEvent::TestDeathRejected(text.to_string()));
}

/// Боевой пайплайн «выстрела» дисконнекта — зеркало `fire_alert`, но пишет
/// только disconnect-поля состояния (тревога смерти не затрагивается).
/// `kind` — `Disconnect` (реальная тревога) или `TestDisconnect` (тест).
fn fire_disconnect(
    tg_tx: &mpsc::Sender<TelegramRequest>,
    st: &mut ClientState,
    kind: TgKind,
    client_key: usize,
    token: String,
    chat_id: String,
    text: String,
    photo: Option<Arc<RawFrame>>,
    now: Instant,
) -> bool {
    let req = TelegramRequest {
        id: telegram::next_request_id(),
        kind,
        token,
        chat_id,
        text,
        notify_monitor: true,
        client_key: Some(client_key),
        photo,
    };
    let sent = tg_tx.send(req).is_ok();
    st.disconnect_attempts = st.disconnect_attempts.saturating_add(1);
    st.disconnect_last_error = None;
    if sent {
        st.disconnect_armed = false;
        st.disconnect_awaiting = true;
        st.disconnect_retry_pending = false;
        st.disconnect_next_retry = None;
    } else {
        st.disconnect_retry_pending = true;
        st.disconnect_next_retry = Some(now + Duration::from_secs(5));
        st.disconnect_last_error = Some("Очередь Telegram недоступна".into());
    }
    sent
}

/// Сообщает интерфейсу об отклонении теста дисконнекта.
fn reject_test_discord(ui_tx: &mpsc::Sender<UiEvent>, text: &str) {
    let _ = ui_tx.send(UiEvent::TestDisconnectRejected(text.to_string()));
}

/// Сообщает интерфейсу результат кнопки «Тест OCR»: распознанный текст или
/// причину отклонения + опциональный кроп области чата для мини-превью +
/// время распознавания (мс) + выбранные теги языков + размер кадра.
fn send_test_ocr(
    ui_tx: &mpsc::Sender<UiEvent>,
    text: String,
    preview: Option<(Vec<u8>, usize, usize)>,
    millis: u128,
    langs: String,
    frame: String,
    stats: String,
) {
    let _ = ui_tx.send(UiEvent::TestOcrResult(
        text, preview, millis, langs, frame, stats,
    ));
}

struct MonitorEngine {
    states: HashMap<usize, ClientState>,
    /// Кулдаун тестовой «смерти»: отдельное состояние, не смешивается с окнами.
    test_state: Option<ClientState>,
    /// Момент, после которого тест можно запускать снова (ставится после
    /// успешной доставки — вместо прежнего мгновенного «перевзвода»).
    test_cooldown_until: Option<Instant>,
    /// Последнее тестовое событие — для автоповтора неудачной доставки.
    last_test_event: Option<TestDeathEvent>,
    /// Отдельное состояние теста дисконнекта (не смешивается со смертью).
    test_disc_state: Option<ClientState>,
    /// Кулдаун теста дисконнекта после успешной доставки.
    test_disc_cooldown_until: Option<Instant>,
    /// Последнее тестовое событие дисконнекта — для автоповтора доставки.
    last_test_disc_event: Option<TestDisconnectEvent>,
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::Sender<TelegramRequest>,
    ack_rx: mpsc::Receiver<TelegramResult>,
    ui_tx: mpsc::Sender<UiEvent>,
    ctx: eframe::egui::Context,
    /// Канал тестовых событий из интерфейса (кнопка «Тест смерти»).
    test_rx: mpsc::Receiver<TestDeathEvent>,
    /// Канал тестовых событий дисконнекта из интерфейса (кнопка «Тест дисконнекта»).
    test_disc_rx: mpsc::Receiver<TestDisconnectEvent>,
    /// Канал кнопки «Тест OCR» из интерфейса: сигнал без данных — кулдауна
    /// у этого теста нет, монитор просто снимает область чата и распознаёт её.
    test_ocr_rx: mpsc::Receiver<()>,
    ocr_request_tx: mpsc::Sender<OcrRequest>,
    ocr_response_rx: mpsc::Receiver<OcrResponse>,
    /// Чёрный кадр (exclusive fullscreen): предупреждение отправлено при
    /// ПОЯВЛении состояния и снято при возврате к обычному кадру — не спамим.
    black_frame_warned: bool,
    /// Заметка «подавлено по интервалу» для статуса интерфейса (строится
    /// заново каждым сканом).
    alert_suppressed_note: Option<String>,
}

/// Запускает фоновый поток мониторинга. Поток живёт до установки `stop` в true.
pub fn spawn_monitor(
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::Sender<TelegramRequest>,
    ack_rx: mpsc::Receiver<TelegramResult>,
    ui_tx: mpsc::Sender<UiEvent>,
    ctx: eframe::egui::Context,
    stop: Arc<AtomicBool>,
    test_rx: mpsc::Receiver<TestDeathEvent>,
    test_disc_rx: mpsc::Receiver<TestDisconnectEvent>,
    test_ocr_rx: mpsc::Receiver<()>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("l2-monitor".into())
        .spawn(move || {
            let (ocr_request_tx, ocr_request_rx) = mpsc::channel();
            let (ocr_response_tx, ocr_response_rx) = mpsc::channel();
            std::thread::spawn(move || {
                resurrection_ocr_worker(ocr_request_rx, ocr_response_tx);
            });
            let mut engine = MonitorEngine {
                states: HashMap::new(),
                test_state: None,
                test_cooldown_until: None,
                last_test_event: None,
                test_disc_state: None,
                test_disc_cooldown_until: None,
                last_test_disc_event: None,
                shared,
                tg_tx,
                ack_rx,
                ui_tx,
                ctx,
                test_rx,
                test_disc_rx,
                test_ocr_rx,
                ocr_request_tx,
                ocr_response_rx,
                black_frame_warned: false,
                alert_suppressed_note: None,
            };
            let mut next_tick = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let now = Instant::now();
                engine.handle_acks(now);
                engine.poll_ocr_responses(now);
                engine.poll_test_event(now);
                engine.poll_test_disc_event(now);
                engine.poll_test_ocr();
                if now >= next_tick {
                    engine.scan_once(now);
                    next_tick = Instant::now() + SCAN_INTERVAL;
                }
                // Короткий сон, чтобы быстро забирать ответы Telegram и реагировать на выход.
                std::thread::sleep(Duration::from_millis(40));
            }
        })
}

impl MonitorEngine {
    fn poll_ocr_responses(&mut self, now: Instant) {
        while let Ok(response) = self.ocr_response_rx.try_recv() {
            let (hwnd, confirmed, error) = match response {
                OcrResponse::Resurrection {
                    hwnd,
                    confirmed,
                    error,
                } => (hwnd, confirmed, error),
                OcrResponse::Killer {
                    hwnd,
                    request_id,
                    name,
                    reason,
                } => {
                    self.handle_killer_response(hwnd, request_id, name, reason);
                    continue;
                }
            };
            let Some(st) = self.states.get_mut(&hwnd) else {
                continue;
            };
            if st.resurrection_stale_responses > 0 {
                st.resurrection_stale_responses -= 1;
                continue;
            }
            if !st.resurrection_in_flight {
                continue;
            }
            st.resurrection_in_flight = false;

            let Some(hp) = st.last_hp_percent else {
                continue;
            };
            if !st.armed
                || st.death_latched
                || st.awaiting_ack
                || st.low_streak < CONFIRM_SCANS
                || hp >= HP_ALERT_PERCENT
            {
                continue;
            }
            let disc_seen = st.resurrection_disc_seen;
            let last_alert_at = st.last_alert_at;
            let windows = win::find_l2_windows();
            let Some(w) = windows.into_iter().find(|w| w.hwnd == hwnd) else {
                continue;
            };
            if st.last_pid != 0 && st.last_pid != w.pid {
                st.note_pid(w.pid);
                continue;
            }

            let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
            if alert_interval_suppressed(last_alert_at, now, cfg.min_alert_interval_sec) {
                suppress_alert(
                    &mut self.alert_suppressed_note,
                    last_alert_at,
                    now,
                    cfg.min_alert_interval_sec,
                    "смерть",
                );
                continue;
            }

            let result = if error.is_some() {
                Err(())
            } else {
                Ok(confirmed)
            };
            let should_send = if alert_requires_resurrection(hp) {
                apply_resurrection_result(st, result, error.as_deref(), hp, now)
            } else {
                st.death_hold = false;
                st.resurrection_fail_streak = 0;
                st.resurrection_fail_open = false;
                true
            };
            if !should_send {
                continue;
            }

            let token = cfg.token.trim().to_string();
            let chat_id = cfg.chat_id.trim().to_string();
            if token.is_empty() || chat_id.is_empty() {
                st.armed = false;
                st.retry_pending = true;
                st.next_retry = Some(now + Duration::from_secs(5));
                st.last_ack_ok = None;
                st.last_error =
                    Some("Не заданы токен бота или Chat ID — уведомление не отправлено".into());
                continue;
            }

            fire_death_alert(
                &self.tg_tx,
                &self.ocr_request_tx,
                st,
                &w,
                cfg.enable_killer_ocr,
                cfg.chat_region.as_ref(),
                &cfg.ocr_language,
                hp,
                disc_seen,
                token,
                chat_id,
                now,
            );
        }
    }

    fn handle_killer_response(
        &mut self,
        hwnd: usize,
        request_id: u64,
        name: Option<String>,
        reason: Option<String>,
    ) {
        let Some(st) = self.states.get_mut(&hwnd) else {
            return;
        };
        let Some(pending) = st.killer_ocr_pending else {
            return;
        };
        if pending.request_id != request_id {
            return;
        }
        st.killer_ocr_pending = None;

        let current_pid = win::find_l2_windows()
            .into_iter()
            .find(|window| window.hwnd == hwnd)
            .map(|window| window.pid);
        if !killer_response_matches(
            Some(pending.request_id),
            request_id,
            pending.pid,
            current_pid,
        ) || st.last_pid != pending.pid
        {
            return;
        }

        let Some(name) = name else {
            let reason = reason.unwrap_or_else(|| "причина неизвестна".into());
            eprintln!("[OCR] убийца не определён ({reason})");
            return;
        };

        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let token = cfg.token.trim().to_string();
        let chat_id = cfg.chat_id.trim().to_string();
        if token.is_empty() || chat_id.is_empty() {
            eprintln!("[OCR] имя убийцы распознано, но follow-up не отправлен: не заданы токен бота или Chat ID");
            return;
        }
        let request = TelegramRequest {
            id: telegram::next_request_id(),
            kind: TgKind::KillerFollowUp,
            token,
            chat_id,
            text: killer_follow_up_text(&name, pending.pid),
            notify_monitor: false,
            client_key: None,
            photo: None,
        };
        if let Err(error) = self.tg_tx.send(request) {
            eprintln!("[OCR] не удалось поставить follow-up об убийце в очередь Telegram: {error}");
        }
    }

    fn handle_acks(&mut self, now: Instant) {
        while let Ok(res) = self.ack_rx.try_recv() {
            match (res.kind, res.client_key) {
                (TgKind::LiveAlert, Some(hwnd)) => {
                    let st = self.states.entry(hwnd).or_insert_with(ClientState::new);
                    st.awaiting_ack = false;
                    if res.ok {
                        st.retry_pending = false;
                        st.attempts = 0;
                        st.next_retry = None;
                        st.last_error = None;
                        st.last_ack_ok = Some(true);
                        st.last_alert_at = Some(now);
                    } else {
                        st.retry_pending = true;
                        st.last_ack_ok = Some(false);
                        let attempts = st.attempts.max(1);
                        st.next_retry = Some(now + retry_delay(res.retry_after, attempts));
                        st.last_error = Some(
                            res.error
                                .clone()
                                .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                        );
                    }
                }
                (TgKind::TestDeath, Some(TEST_SENTINEL)) => {
                    // Результат доставки теста: логика ретраев как у реальной
                    // тревоги. После успеха — кулдаун на TEST_COOLDOWN (прежняя
                    // версия мгновенно «переводила взвод», из-за чего второе
                    // нажатие проходило через секунду).
                    let ok = res.ok;
                    {
                        let Some(st) = self.test_state.as_mut() else {
                            continue;
                        };
                        st.awaiting_ack = false;
                        if ok {
                            st.retry_pending = false;
                            st.attempts = 0;
                            st.next_retry = None;
                            st.last_error = None;
                            st.last_ack_ok = Some(true);
                        } else {
                            st.retry_pending = true;
                            st.last_ack_ok = Some(false);
                            let attempts = st.attempts.max(1);
                            st.next_retry = Some(now + retry_delay(res.retry_after, attempts));
                            st.last_error = Some(
                                res.error
                                    .clone()
                                    .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                            );
                        }
                    }
                    if ok {
                        self.test_cooldown_until = Some(now + TEST_COOLDOWN);
                    }
                }
                (TgKind::Disconnect, Some(hwnd)) => {
                    // Результат доставки реального дисконнекта: ретраи только
                    // по disconnect-полям (тревога смерти не затрагивается).
                    let st = self.states.entry(hwnd).or_insert_with(ClientState::new);
                    st.disconnect_awaiting = false;
                    if res.ok {
                        st.disconnect_retry_pending = false;
                        st.disconnect_attempts = 0;
                        st.disconnect_next_retry = None;
                        st.disconnect_last_error = None;
                        st.last_alert_at = Some(now);
                        eprintln!("[DISCONNECT] delivered (hwnd 0x{:X})", hwnd);
                    } else {
                        st.disconnect_retry_pending = true;
                        let attempts = st.disconnect_attempts.max(1);
                        let delay = retry_delay(res.retry_after, attempts);
                        let secs = delay.as_secs();
                        let err = res
                            .error
                            .clone()
                            .unwrap_or_else(|| "неизвестная ошибка Telegram".into());
                        st.disconnect_next_retry = Some(now + delay);
                        st.disconnect_last_error = Some(err.clone());
                        eprintln!(
                            "[DISCONNECT] delivery failed (hwnd 0x{:X}): {err} — retry in {secs}s",
                            hwnd
                        );
                    }
                }
                (TgKind::TestDisconnect, Some(TEST_SENTINEL)) => {
                    // Результат доставки теста дисконнекта: логика ретраев как у
                    // реальной тревоги. После успеха — кулдаун на
                    // TEST_DISCONNECT_COOLDOWN.
                    let ok = res.ok;
                    {
                        let Some(st) = self.test_disc_state.as_mut() else {
                            continue;
                        };
                        st.disconnect_awaiting = false;
                        if ok {
                            st.disconnect_retry_pending = false;
                            st.disconnect_attempts = 0;
                            st.disconnect_next_retry = None;
                            st.disconnect_last_error = None;
                        } else {
                            st.disconnect_retry_pending = true;
                            let attempts = st.disconnect_attempts.max(1);
                            st.disconnect_next_retry =
                                Some(now + retry_delay(res.retry_after, attempts));
                            st.disconnect_last_error = Some(
                                res.error
                                    .clone()
                                    .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                            );
                        }
                    }
                    if ok {
                        self.test_disc_cooldown_until = Some(now + TEST_DISCONNECT_COOLDOWN);
                    }
                }
                _ => {}
            }
        }
    }

    /// Забирает тестовые события из интерфейса и повторяет неудачную доставку
    /// (тот же бэкофф 3×attempts, максимум 15 с, что у реальных тревог):
    /// повтор прогоняет весь конвейер заново, со свежим скриншотом.
    fn poll_test_event(&mut self, now: Instant) {
        let retry_due = self
            .test_state
            .as_ref()
            .map(|st| {
                st.retry_pending && !st.awaiting_ack && st.next_retry.is_none_or(|t| now >= t)
            })
            .unwrap_or(false);
        if retry_due {
            if let Some(event) = self.last_test_event.clone() {
                if test_retry_expired(event.created, now) {
                    let message = "Тест не доставлен: истёк лимит повторов (2 мин)";
                    if let Some(st) = self.test_state.as_mut() {
                        st.retry_pending = false;
                        st.next_retry = None;
                        st.attempts = 0;
                        st.last_ack_ok = Some(false);
                        st.last_error = Some(message.into());
                    }
                    eprintln!("[TEST] {message}");
                    reject_test(&self.ui_tx, message);
                } else {
                    self.run_test_death(event, now, true);
                }
            }
        }

        while let Ok(event) = self.test_rx.try_recv() {
            self.run_test_death(event, now, false);
        }
    }

    /// Забирает тестовые события дисконнекта из интерфейса и повторяет
    /// неудачную доставку (тот же бэкофф, что у смерти): повтор прогоняет
    /// конвейер заново со свежим скриншотом.
    fn poll_test_disc_event(&mut self, now: Instant) {
        let retry_due = self
            .test_disc_state
            .as_ref()
            .map(|st| {
                st.disconnect_retry_pending
                    && !st.disconnect_awaiting
                    && st.disconnect_next_retry.is_none_or(|t| now >= t)
            })
            .unwrap_or(false);
        if retry_due {
            if let Some(event) = self.last_test_disc_event.clone() {
                self.run_test_disconnect(event, now, true);
            }
        }

        while let Ok(event) = self.test_disc_rx.try_recv() {
            self.run_test_disconnect(event, now, false);
        }
    }

    /// Забирает сигналы кнопки «Тест OCR» из интерфейса. Кулдауна у теста
    /// нет: каждый сигнал — один захват области чата и один прогон OCR.
    fn poll_test_ocr(&mut self) {
        while self.test_ocr_rx.try_recv().is_ok() {
            self.run_test_ocr();
        }
    }

    /// «Тест OCR»: снимает выбранную область чата первого окна L2 и
    /// распознаёт её текстом (без отправки в Telegram). Gate «OCR
    /// отключён переключателем» УБРАН: тест — диагностика, он работает и
    /// при enable_killer_ocr=false. Порядок проверок — как у остальных
    /// тестов: сначала «область не выбрана», затем поиск окна и захват.
    fn run_test_ocr(&mut self) {
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let Some(region) = cfg.chat_region.clone() else {
            send_test_ocr(
                &self.ui_tx,
                "Область чата не выбрана".to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        let windows = win::find_l2_windows();
        let Some(w) = windows.first() else {
            send_test_ocr(
                &self.ui_tx,
                "Окно Lineage II не найдено — запустите игру и попробуйте снова.".to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        let Some((cx, cy, cw, ch)) = resolve_chat_rect(&w, &region) else {
            send_test_ocr(
                &self.ui_tx,
                "Область чата не подходит этому окну или слишком мала (<8×8 px).".to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        let Some(img) = win::capture_screen_region(w.origin_x + cx, w.origin_y + cy, cw, ch) else {
            send_test_ocr(
                &self.ui_tx,
                "Не удалось снять область чата (окно вне экрана или GDI недоступен).".to_string(),
                None,
                0,
                String::new(),
                String::new(),
                String::new(),
            );
            self.ctx.request_repaint();
            return;
        };
        // Время распознавания меряем вокруг самого OCR (до/после вызова).
        let started = Instant::now();
        match crate::ocr::recognize_text(&img.bgra, img.width, img.height, &cfg.ocr_language) {
            Ok(crate::ocr::OcrOutcome {
                text,
                engines,
                langs,
                frame_src,
                frame_proc,
                preview,
                stats,
            }) => {
                let millis = started.elapsed().as_millis();
                eprintln!(
                    "[OCR] Тест: распознано {} символов за {} мс, язык [{}], кадр {}→{} px, движков {}",
                    text.chars().count(),
                    millis,
                    langs,
                    frame_src,
                    frame_proc,
                    engines.len()
                );
                // Сырой распознанный текст показываем ВСЕГДА (даже частичный
                // или пустой) — ПО ДВИЖКАМ ОТДЕЛЬНО: ru и en-US НЕ склеиваются
                // в один текст, у каждого свой блок [тег].
                let raw = if engines.is_empty() {
                    if text.trim().is_empty() {
                        "(пусто — OCR не прочёл ни символа)".to_string()
                    } else {
                        text.clone()
                    }
                } else {
                    engines
                        .iter()
                        .map(|(lg, t)| {
                            let body = if t.trim().is_empty() {
                                "(пусто — OCR не прочёл ни символа)".to_string()
                            } else {
                                t.trim().to_string()
                            };
                            format!("[{lg}]\n{body}")
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                // Итоговая строка убийцы: каждый движок разбирается отдельно
                // (pick_killer), выбирается лучший кандидат — с меньшим
                // количеством мусора, при равенстве — первый движок.
                let picked = if engines.is_empty() {
                    crate::ocr::parse_killer(&text).map(|n| (String::new(), n))
                } else {
                    crate::ocr::pick_killer(&engines)
                };
                let total_chars: usize = if engines.is_empty() {
                    text.chars().count()
                } else {
                    engines.iter().map(|(_, t)| t.chars().count()).sum()
                };
                let killer_line = match picked {
                    Some((lg, name)) => {
                        if lg.is_empty() {
                            format!("Убийца: {name}")
                        } else {
                            format!("Убийца: {name} (движок {lg})")
                        }
                    }
                    None => {
                        if total_chars == 0 {
                            "Убийца: не определён (OCR вернул пустой результат)".to_string()
                        } else {
                            format!("Убийца: не определён (шаблон не найден в {total_chars} симв.)")
                        }
                    }
                };
                // Размер кадра до/после предобработки для UI.
                let frame = if frame_src.is_empty() {
                    String::new()
                } else if frame_proc.is_empty() {
                    frame_src
                } else {
                    format!("{frame_src} → {frame_proc}")
                };
                let payload = format!("{raw}\n{killer_line}");
                // Превью — именно тот кадр, что ушёл в OCR (после grayscale/
                // инверсии/контраста/апскейла/padding), а не исходный кроп.
                send_test_ocr(
                    &self.ui_tx,
                    payload,
                    Some(preview),
                    millis,
                    langs,
                    frame,
                    stats,
                );
            }
            Err(e) => {
                let millis = started.elapsed().as_millis();
                eprintln!("[OCR] Тест: ошибка распознавания: {e}");
                // Доступные языки OCR из диагностики — в строку «Язык: …»,
                // чтобы в UI было видно и список, и что движок не создан.
                let avail = crate::ocr::available_langs_from_error(&e);
                let langs = if avail.is_empty() {
                    "движок не создан".to_string()
                } else {
                    format!("движок не создан; доступны: {avail}")
                };
                send_test_ocr(
                    &self.ui_tx,
                    format!("Ошибка OCR: {e}"),
                    None,
                    millis,
                    langs,
                    String::new(),
                    String::new(),
                );
            }
        }
        self.ctx.request_repaint();
    }

    /// Тестовая «смерть» через боевой конвейер: реальный скриншот области
    /// сканирования (тот же путь, что у монитора), прогон детектора, честная
    /// проверка кулдауна и отправка через ту же `fire_alert`, что и реальную
    /// тревогу.
    ///
    /// `retry` — автоповтор неудачной доставки: кулдаун не перепроверяется
    /// (отправка уже согласована нажатием), но скриншот и детектор
    /// выполняются заново.
    fn run_test_death(&mut self, event: TestDeathEvent, now: Instant, retry: bool) {
        // 1. Кулдаун — честная проверка (кроме автоповтора уже согласованной
        //    отправки).
        let mut cooldown_line = "Кулдаун: не применялся (первый запуск)".to_string();
        let mut cooldown_bypassed = false;
        if !retry {
            if let Some(st) = self.test_state.as_ref() {
                if st.awaiting_ack {
                    reject_test(
                        &self.ui_tx,
                        "Предыдущий тест ещё доставляется — дождитесь ответа Telegram.",
                    );
                    return;
                }
                if st.retry_pending {
                    reject_test(
                        &self.ui_tx,
                        "Предыдущий тест не доставлен — монитор повторит отправку автоматически. Подождите.",
                    );
                    return;
                }
            }
            if let Some(until) = self.test_cooldown_until {
                if now < until {
                    if !event.bypass_cooldown {
                        let left = until.saturating_duration_since(now).as_secs().max(1);
                        reject_test(
                            &self.ui_tx,
                            &format!(
                                "Кулдаун: тест заблокирован ещё на {left} с (окно {} с после доставки). Чтобы обойти — включите галочку «Игнорировать кулдаун».",
                                TEST_COOLDOWN.as_secs()
                            ),
                        );
                        return;
                    }
                    cooldown_bypassed = true;
                    cooldown_line = "Кулдаун: обойдён ([TEST] cooldown bypassed)".to_string();
                } else {
                    cooldown_line = "Кулдаун: соблюдён (окно после доставки истекло)".to_string();
                }
            }
        }

        // 2. Настройки Telegram.
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let token = cfg.token.trim().to_string();
        let chat_id = cfg.chat_id.trim().to_string();
        if !retry && (token.is_empty() || chat_id.is_empty()) {
            reject_test(
                &self.ui_tx,
                "Не заданы токен бота или Chat ID — заполните поля и нажмите тест ещё раз.",
            );
            return;
        }

        // 3. Реальный захват той же области, что сканирует монитор
        //    (resolve_scan_rect: доли, привязанные к окну → пиксели клиента).
        //    Экран только читаем: симуляция ниже живёт на копии кадра.
        let windows = win::find_l2_windows();
        let Some(w) = windows.first() else {
            if retry {
                // Повтор не крутим вхолостую: ждём 5 секунд.
                if let Some(st) = self.test_state.as_mut() {
                    st.next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test(
                &self.ui_tx,
                "Окно Lineage II не найдено — тесту нужен реальный скриншот окна игры. Запустите игру и попробуйте снова.",
            );
            return;
        };
        let region_used = cfg
            .scan_region
            .as_ref()
            .filter(|r| region_title_matches(&r.window_title, &w.title));
        let (ox, oy, cw, ch) = resolve_scan_rect(w, region_used, cfg.hp_region);
        let Some(crop) = win::capture_screen_region(w.origin_x + ox, w.origin_y + oy, cw, ch)
        else {
            if retry {
                if let Some(st) = self.test_state.as_mut() {
                    st.next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test(
                &self.ui_tx,
                "Не удалось снять область сканирования (окно вне экрана или GDI недоступен) — тест не отправлен.",
            );
            return;
        };

        // 4. Симуляция смерти на копии кадра области в памяти + НАСТОЯЩИЙ
        //    детектор на изменённом кадре. Никаких force-флагов: если
        //    детектор не распознал смерть — честная ошибка, а не подмена.
        let crop_frame = RawFrame {
            width: crop.width,
            height: crop.height,
            bgra: crop.bgra,
        };
        let (sim_frame, sim_det) =
            match make_simulated_death_frame(&crop_frame, w.client_w as usize) {
                Ok(v) => v,
                Err(e) => {
                    if retry {
                        if let Some(st) = self.test_state.as_mut() {
                            st.next_retry = Some(now + Duration::from_secs(5));
                        }
                    }
                    reject_test(&self.ui_tx, &format!("Симуляция не сработала: {e}"));
                    return;
                }
            };
        if sim_det.hp_percent >= HP_ALERT_PERCENT {
            if retry {
                if let Some(st) = self.test_state.as_mut() {
                    st.next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test(
                &self.ui_tx,
                &format!(
                    "Симуляция не сработала: детектор вернул HP {}% — полоса не распознана как смерть.",
                    telegram::format_hp(sim_det.hp_percent)
                ),
            );
            return;
        }

        // 5. Фото — изменённый кадр области (например, 354×160), а не весь экран.
        let photo = Arc::new(sim_frame);

        // 6. Честные данные для подписи, лога и статуса в интерфейсе.
        let hp_det = telegram::format_hp(sim_det.hp_percent);
        let hp_line = format!("HP: {} — детектор по изменённому кадру", hp_det);
        let detector_line = format!(
            "[TEST] Кадр области искусственно изменён под смерть; Детектор: смерть распознана (HP {} < {}%)",
            hp_det, HP_ALERT_PERCENT
        );
        let source = if region_used.is_some() {
            "ручная область"
        } else if cfg.hp_region.is_some() {
            "устаревший HpRegion"
        } else {
            "авто 60%×50%"
        };
        let region_line = format!(
            "Область: {}×{} @ ({}, {}) — {}, отправлено фото этой области",
            cw, ch, ox, oy, source
        );
        let window_line = format!("Окно: {}×{} px, PID {}", w.client_w, w.client_h, w.pid);
        let photo_line = format!(
            "Фото: изменённый кадр области {}×{} (не весь экран)",
            cw, ch
        );

        // 7. Лог: тест явно отличим от реальной смерти.
        eprintln!(
            "[TEST] Death event simulated for window \"{}\" — detector: {}, cooldown: {}, photo: изменённый кадр области {}×{}",
            event.window_title, detector_line, cooldown_line, cw, ch
        );
        if cooldown_bypassed {
            eprintln!("[TEST] cooldown bypassed");
        }

        // 8. Отправка через ту же функцию пайплайна, что и реальную тревогу.
        let st = self.test_state.get_or_insert_with(ClientState::new);
        let caption = telegram::msg_test_death_caption(&telegram::TestDeathInfo {
            hp_line,
            detector: detector_line.clone(),
            region: region_line.clone(),
            window: window_line.clone(),
            photo: photo_line,
            cooldown: cooldown_line.clone(),
        });
        fire_alert(
            &self.tg_tx,
            st,
            TgKind::TestDeath,
            TEST_SENTINEL,
            token,
            chat_id,
            caption,
            Some(photo),
            now,
        );
        self.last_test_event = Some(event);
        let _ = self.ui_tx.send(UiEvent::TestDeathFired(TestDeathNotice {
            detector: detector_line,
            region: region_line,
            window: window_line,
            photo_attached: true,
            cooldown: cooldown_line,
        }));
        self.ctx.request_repaint();
    }

    /// Тестовый дисконнект через боевой конвейер: реальный скриншот центра
    /// клиентской области (тот же кадр, что видит боевой детектор), имитация
    /// окна «Переподключение» на копии кадра, настоящий детектор (без force),
    /// честная проверка кулдауна и отправка через общий пайплайн. Состояние
    /// теста отдельное от тестовой «смерти».
    ///
    /// `retry` — автоповтор неудачной доставки: кулдаун не перепроверяется, но
    /// скриншот и детектор выполняются заново.
    fn run_test_disconnect(&mut self, event: TestDisconnectEvent, now: Instant, retry: bool) {
        // 1. Кулдаун — честная проверка (кроме автоповтора уже согласованной
        //    отправки).
        let mut cooldown_line = "Кулдаун: не применялся (первый запуск)".to_string();
        let mut cooldown_bypassed = false;
        if !retry {
            if let Some(st) = self.test_disc_state.as_ref() {
                if st.disconnect_awaiting {
                    reject_test_discord(
                        &self.ui_tx,
                        "Предыдущий тест ещё доставляется — дождитесь ответа Telegram.",
                    );
                    return;
                }
                if st.disconnect_retry_pending {
                    reject_test_discord(
                        &self.ui_tx,
                        "Предыдущий тест не доставлен — монитор повторит отправку автоматически. Подождите.",
                    );
                    return;
                }
            }
            if let Some(until) = self.test_disc_cooldown_until {
                if now < until {
                    if !event.bypass_cooldown {
                        let left = until.saturating_duration_since(now).as_secs().max(1);
                        reject_test_discord(
                            &self.ui_tx,
                            &format!(
                                "Кулдаун: тест заблокирован ещё на {left} с (окно {} с после доставки). Чтобы обойти — включите галочку «Игнорировать кулдаун».",
                                TEST_DISCONNECT_COOLDOWN.as_secs()
                            ),
                        );
                        return;
                    }
                    cooldown_bypassed = true;
                    cooldown_line = "Кулдаун: обойдён ([TEST] cooldown bypassed)".to_string();
                } else {
                    cooldown_line = "Кулдаун: соблюдён (окно после доставки истекло)".to_string();
                }
            }
        }

        // 2. Настройки Telegram.
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let token = cfg.token.trim().to_string();
        let chat_id = cfg.chat_id.trim().to_string();
        if !retry && (token.is_empty() || chat_id.is_empty()) {
            reject_test_discord(
                &self.ui_tx,
                "Не заданы токен бота или Chat ID — заполните поля и нажмите тест ещё раз.",
            );
            return;
        }

        // 3. Реальный захват ЦЕНТРА клиентской области — того же кадра, что
        //    видит боевой детектор дисконнекта (независимо от области HUD).
        //    Экран только читаем: имитация ниже живёт на копии кадра.
        let windows = win::find_l2_windows();
        let Some(w) = windows.first() else {
            if retry {
                if let Some(st) = self.test_disc_state.as_mut() {
                    st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test_discord(
                &self.ui_tx,
                "Окно Lineage II не найдено — тесту нужен реальный скриншот окна игры. Запустите игру и попробуйте снова.",
            );
            return;
        };
        let (cox, coy, ccw, cch) = match resolve_disconnect_rect(w.client_w, w.client_h) {
            Ok(v) => v,
            Err(e) => {
                if retry {
                    if let Some(st) = self.test_disc_state.as_mut() {
                        st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                    }
                }
                reject_test_discord(&self.ui_tx, &format!("Тест невозможен: {e}"));
                return;
            }
        };
        let Some(crop) = win::capture_screen_region(w.origin_x + cox, w.origin_y + coy, ccw, cch)
        else {
            if retry {
                if let Some(st) = self.test_disc_state.as_mut() {
                    st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test_discord(
                &self.ui_tx,
                "Не удалось снять центр окна (окно вне экрана или GDI недоступен) — тест не отправлен.",
            );
            return;
        };

        // 4. Имитация окна «Переподключение» на копии кадра + НАСТОЯЩИЙ
        //    детектор на изменённом кадре. Никаких force-флагов: если
        //    детектор не распознал имитацию — честная ошибка, а не подмена.
        let crop_frame = RawFrame {
            width: crop.width,
            height: crop.height,
            bgra: crop.bgra,
        };
        let sim_frame = match make_simulated_disconnect_frame(&crop_frame) {
            Ok(f) => f,
            Err(e) => {
                if retry {
                    if let Some(st) = self.test_disc_state.as_mut() {
                        st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                    }
                }
                reject_test_discord(&self.ui_tx, &format!("Симуляция не сработала: {e}"));
                return;
            }
        };
        if !detect_disconnect(&sim_frame.bgra, sim_frame.width, sim_frame.height) {
            // Диагностика: что именно не принял детектор — в UI и лог.
            let report = analyze_disconnect(&sim_frame.bgra, sim_frame.width, sim_frame.height);
            let diag = report.summary();
            eprintln!("[TEST] disconnect diagnose: {}", diag.replace('\n', " | "));
            if retry {
                if let Some(st) = self.test_disc_state.as_mut() {
                    st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                }
            }
            reject_test_discord(
                &self.ui_tx,
                &format!(
                    "Симуляция не сработала: детектор не распознал окно переподключения на изменённом кадре.\nДиагностика:\n{diag}"
                ),
            );
            return;
        }

        // 5. Фото — изменённый кадр центра клиента (с имитацией окна), а не весь экран.
        let photo = Arc::new(sim_frame);

        // 6. Честные данные для подписи, лога и статуса в интерфейсе.
        let detector_line =
            "Детектор: окно переподключения распознано на изменённом кадре (без force)".to_string();
        let region_line = format!(
            "Область: {}×{} @ ({}, {}) — центр клиента (60%×55%), отправлено фото этой области",
            ccw, cch, cox, coy
        );
        let window_line = format!("Окно: {}×{} px, PID {}", w.client_w, w.client_h, w.pid);
        let photo_line = format!(
            "Фото: изменённый кадр центра клиента {}×{} (имитация окна)",
            ccw, cch
        );

        // 7. Лог: тест явно отличим от реальной смерти и от боевого дисконнекта.
        eprintln!(
            "[TEST] Disconnect simulated for window \"{}\" — detector: {}, cooldown: {}, photo: изменённый кадр центра клиента {}×{}",
            event.window_title, detector_line, cooldown_line, ccw, cch
        );
        if cooldown_bypassed {
            eprintln!("[TEST] cooldown bypassed");
        }

        // 8. Отправка через общий пайплайн (disconnect-поля состояния теста).
        let st = self.test_disc_state.get_or_insert_with(ClientState::new);
        let caption = telegram::msg_test_disconnect_caption(&telegram::TestDisconnectInfo {
            detector: detector_line.clone(),
            region: region_line.clone(),
            window: window_line.clone(),
            photo: photo_line,
            cooldown: cooldown_line.clone(),
        });
        let sent = fire_disconnect(
            &self.tg_tx,
            st,
            TgKind::TestDisconnect,
            TEST_SENTINEL,
            token,
            chat_id,
            caption,
            Some(photo),
            now,
        );
        if !sent {
            eprintln!("[TEST] disconnect queue unavailable — retry in 5s");
        }
        self.last_test_disc_event = Some(event);
        let _ = self
            .ui_tx
            .send(UiEvent::TestDisconnectFired(TestDeathNotice {
                detector: detector_line,
                region: region_line,
                window: window_line,
                photo_attached: true,
                cooldown: cooldown_line,
            }));
        self.ctx.request_repaint();
    }

    fn scan_once(&mut self, now: Instant) {
        let windows = win::find_l2_windows();
        let cfg = self.shared.lock().map(|c| c.clone()).unwrap_or_default();
        let (scan_region, legacy_region) = (cfg.scan_region, cfg.hp_region);

        let mut detected: Vec<(L2Window, HudDetection)> = Vec::new();
        let enable_disc = cfg.enable_disconnect_detection;
        // HWND окон с видимым диалогом «Переподключение».
        let mut disc_seen: HashSet<usize> = HashSet::new();
        let mut disconnect_confirming = false;
        // Заметка «подавлено по интервалу» перестраивается каждым сканом.
        self.alert_suppressed_note = None;
        for w in &windows {
            let scan = scan_window(w, scan_region.as_ref(), legacy_region);
            if let Some(d) = scan.detected {
                if scan.on_top {
                    detected.push((w.clone(), d));
                }
            }
            // Детектор дисконнекта (окно «Переподключение») — ОТДЕЛЬНЫЙ захват
            // центра клиентской области (60%×55%), НЕ зависящий от ручной
            // области HUD: диалог появляется по центру окна, а маленькая
            // область в углу его не видит. Состояние отдельно от тревоги
            // смерти (disconnect_* поля ClientState), свой кулдаун и сброс взвода.
            if enable_disc {
                let (cox, coy, ccw, cch) = match resolve_disconnect_rect(w.client_w, w.client_h) {
                    Ok(v) => v,
                    // Окно слишком маленькое для центрального кропа — скан
                    // пропускаем, состояние окна не трогаем.
                    Err(_) => continue,
                };
                // Диалог рисуется самой игрой в центре клиента: если это окно
                // не верхнее в этой точке (игра свёрнута или перекрыта),
                // захват пропускаем — чужие пиксели детектору не отдаём.
                let on_top_center = win::is_l2_on_top_at(
                    w.hwnd,
                    w.origin_x + cox + ccw / 2,
                    w.origin_y + coy + cch / 2,
                );
                let img = if on_top_center {
                    win::capture_screen_region(w.origin_x + cox, w.origin_y + coy, ccw, cch)
                } else {
                    None
                };
                // Чёрный кадр (exclusive fullscreen): предупреждаем один раз
                // при появлении состояния; при возврате к обычному кадру
                // обычный статус следующего тика снимет предупреждение.
                if let Some(i) = &img {
                    let black = is_black_frame(i);
                    if black && !self.black_frame_warned {
                        self.black_frame_warned = true;
                        let mut status = MonitorStatus::default();
                        status.severity = Severity::Warn;
                        status.headline = "Чёрный кадр захвата".to_string();
                        status.detail = "Захват окна L2 возвращает чёрный кадр. Переключите игру в оконный или безрамочный режим, иначе детектор дисконнекта/смерти не работает.".to_string();
                        let _ = self.ui_tx.send(UiEvent::Monitor(status));
                    } else if !black {
                        self.black_frame_warned = false;
                    }
                }
                let seen = img
                    .as_ref()
                    .is_some_and(|i| detect_disconnect(&i.bgra, i.width, i.height));
                // Решения о подавлении принимаются ДО взятия мутабельного
                // доступа к состоянию (иначе конфликтовать borrow'ы).
                let death_due = death_due_now(&self.states, w.hwnd);
                let interval_ok = !alert_interval_suppressed(
                    self.states.get(&w.hwnd).and_then(|st| st.last_alert_at),
                    now,
                    cfg.min_alert_interval_sec,
                );
                let st = self.states.entry(w.hwnd).or_insert_with(ClientState::new);
                if seen {
                    disc_seen.insert(w.hwnd);
                    st.disconnect_missing = 0;
                    let disconnect_confirmed = st.track_disconnect_seen(true);
                    if !disconnect_confirmed && st.disconnect_armed && !st.disconnect_awaiting {
                        disconnect_confirming = true;
                    }
                    let retry_due = st.disconnect_retry_pending
                        && st.disconnect_next_retry.is_none_or(|t| now >= t);
                    if disconnect_confirmed
                        && !st.disconnect_awaiting
                        && (st.disconnect_armed || retry_due)
                    {
                        let token = cfg.token.trim().to_string();
                        let chat_id = cfg.chat_id.trim().to_string();
                        if token.is_empty() || chat_id.is_empty() {
                            // Настройки ещё не введены: не «сжигаем» взвод.
                            st.disconnect_armed = false;
                            st.disconnect_retry_pending = true;
                            st.disconnect_next_retry = Some(now + Duration::from_secs(5));
                            st.disconnect_last_error = Some(
                                "Не заданы токен бота или Chat ID — уведомление не отправлено"
                                    .into(),
                            );
                        } else if death_due {
                            // Смерть и дисконнект в одном скане: отправляется
                            // ОДНО объединённое сообщение из тревоги смерти
                            // (с пометкой о окне переподключения), дисконнект
                            // не дублируется.
                            suppress_alert(
                                &mut self.alert_suppressed_note,
                                st.last_alert_at,
                                now,
                                cfg.min_alert_interval_sec,
                                "дисконнект (объединён с тревогой смерти)",
                            );
                        } else if !interval_ok {
                            suppress_alert(
                                &mut self.alert_suppressed_note,
                                st.last_alert_at,
                                now,
                                cfg.min_alert_interval_sec,
                                "дисконнект",
                            );
                        } else if let Some(img) = img {
                            let text = telegram::msg_disconnect(&telegram::DisconnectInfo {
                                window: format!(
                                    "Окно: {}×{} px, PID {}",
                                    w.client_w, w.client_h, w.pid
                                ),
                                region: format!(
                                    "Область: {}×{} px (центр клиента 60%×55%)",
                                    ccw, cch
                                ),
                                photo: "Фото: кадр центра клиента с окном переподключения приложен"
                                    .to_string(),
                            });
                            let photo = Arc::new(RawFrame {
                                width: img.width,
                                height: img.height,
                                bgra: img.bgra,
                            });
                            fire_disconnect(
                                &self.tg_tx,
                                st,
                                TgKind::Disconnect,
                                w.hwnd,
                                token,
                                chat_id,
                                text,
                                Some(photo),
                                now,
                            );
                        }
                    }
                } else {
                    st.track_disconnect_seen(false);
                    // Окно перекрыто/свёрнуто, захват не удался или диалог
                    // исчез: через DISCONNECT_REARM_SCANS сканов взводим
                    // триггер, чтобы следующее появление снова вызвало
                    // уведомление.
                    st.disconnect_missing = st.disconnect_missing.saturating_add(1);
                    if st.disconnect_missing >= DISCONNECT_REARM_SCANS && !st.disconnect_awaiting {
                        st.rearm_disconnect();
                    }
                }
            }
        }

        let detected_hwnds: HashSet<usize> = detected.iter().map(|(w, _)| w.hwnd).collect();
        let all_hwnds: HashSet<usize> = windows.iter().map(|w| w.hwnd).collect();

        // Окна без видимого HUD: сбрасываем серии и перевзводим тревогу, только если окно
        // закрылось или HUD не виден долго. Кратковременное перекрытие/alt-tab не взводит
        // тревогу заново, поэтому по уже погибшему персонажу не будет повторных отправок.
        for (&hwnd, st) in self.states.iter_mut() {
            if !detected_hwnds.contains(&hwnd) {
                st.low_streak = 0;
                st.high_streak = 0;
                st.last_hp_percent = None;
                st.missing_streak = st.missing_streak.saturating_add(1);
                let window_gone = !all_hwnds.contains(&hwnd);
                if window_gone {
                    st.reset_resurrection_in_flight();
                    st.killer_ocr_pending = None;
                }
                let rearm_after = if window_gone {
                    CLOSED_REARM_SCANS
                } else {
                    HIDDEN_REARM_SCANS
                };
                if st.missing_streak >= rearm_after
                    && !st.awaiting_ack
                    && (!st.armed || st.retry_pending)
                {
                    st.rearm();
                }
            }
        }

        // Окна с видимым HUD: считаем серии и при необходимости ставим тревогу.
        for (w, d) in &detected {
            let hp = d.hp_percent;
            // Решение о подавлении по интервалу — до мутабельного доступа
            // к состоянию (иначе конфликтовать borrow'ы).
            let interval_ok = !alert_interval_suppressed(
                self.states.get(&w.hwnd).and_then(|st| st.last_alert_at),
                now,
                cfg.min_alert_interval_sec,
            );
            let st = self.states.entry(w.hwnd).or_insert_with(ClientState::new);
            st.missing_streak = 0;
            // Смена PID окна (персонаж/окно сменились) снимает защёлку смерти.
            st.note_pid(w.pid);
            st.track_hp(hp);
            if hp >= HP_ALERT_PERCENT
                && st.high_streak >= CONFIRM_SCANS
                && (!st.armed || st.retry_pending)
            {
                st.rearm();
            }

            let retry_due = st.retry_pending && st.next_retry.is_none_or(|t| now >= t);
            if st.low_streak >= CONFIRM_SCANS
                && !st.awaiting_ack
                && (st.armed || retry_due)
                // Защёлка смерти: пока персонаж не восстановился, повторные
                // уведомления о смерти не отправляются даже при HP 0%.
                && !st.death_latched
            {
                let token = cfg.token.trim().to_string();
                let chat_id = cfg.chat_id.trim().to_string();
                if token.is_empty() || chat_id.is_empty() {
                    // Настройки ещё не введены: не «сжигаем» тревогу, попробуем позже.
                    st.armed = false;
                    st.retry_pending = true;
                    st.next_retry = Some(now + Duration::from_secs(5));
                    st.last_ack_ok = None;
                    st.last_error =
                        Some("Не заданы токен бота или Chat ID — уведомление не отправлено".into());
                } else if !interval_ok {
                    // Минимальный интервал этого окна: тревога не отправляется,
                    // взвод остаётся — выстрелит, когда интервал истечёт.
                    suppress_alert(
                        &mut self.alert_suppressed_note,
                        st.last_alert_at,
                        now,
                        cfg.min_alert_interval_sec,
                        "смерть",
                    );
                } else {
                    let mut send_alert = true;
                    if alert_requires_resurrection(hp) && !retry_due {
                        send_alert = false;
                        if !st.resurrection_in_flight && st.resurrection_check_due(now) {
                            st.resurrection_check_at = Some(now + RESURRECTION_RECHECK);
                            st.resurrection_disc_seen = disc_seen.contains(&w.hwnd);
                            match capture_resurrection_frame(w) {
                                Ok((bgra, width, height)) => {
                                    let request = OcrRequest::Resurrection {
                                        hwnd: w.hwnd,
                                        bgra,
                                        w: width,
                                        h: height,
                                        lang: cfg.ocr_language.clone(),
                                    };
                                    if let Err(e) = self.ocr_request_tx.send(request) {
                                        let error = e.to_string();
                                        send_alert = apply_resurrection_result(
                                            st,
                                            Err(()),
                                            Some(&error),
                                            hp,
                                            now,
                                        );
                                    } else {
                                        st.resurrection_in_flight = true;
                                    }
                                }
                                Err(e) => {
                                    send_alert =
                                        apply_resurrection_result(st, Err(()), Some(&e), hp, now);
                                }
                            }
                        }
                    } else {
                        st.death_hold = false;
                        st.resurrection_fail_streak = 0;
                    }
                    if send_alert {
                        fire_death_alert(
                            &self.tg_tx,
                            &self.ocr_request_tx,
                            st,
                            w,
                            cfg.enable_killer_ocr,
                            cfg.chat_region.as_ref(),
                            &cfg.ocr_language,
                            hp,
                            disc_seen.contains(&w.hwnd),
                            token,
                            chat_id,
                            now,
                        );
                    }
                }
            }
        }

        // Забываем старые состояния; не удаляем окно с ожидающим дисконнектом.
        let states = &mut self.states;
        states.retain(|hwnd, st| {
            state_should_retain(
                all_hwnds.contains(hwnd),
                st.missing_streak,
                st.awaiting_ack,
                st.disconnect_awaiting,
            )
        });

        let mut status = self.build_status(&windows, &detected);
        if disconnect_confirming {
            status.state = MonitorState::LowHpConfirming;
            status.severity = Severity::Warn;
            status.headline = "Окно Переподключение обнаружено, подтверждение…".into();
        }
        if let Some(note) = &self.alert_suppressed_note {
            status.detail.push_str("\n");
            status.detail.push_str(note);
        }
        let _ = self.ui_tx.send(UiEvent::Monitor(status));
        self.ctx.request_repaint();
    }

    fn build_status(
        &self,
        windows: &[L2Window],
        detected: &[(L2Window, HudDetection)],
    ) -> MonitorStatus {
        let updated = win::local_time_hms();

        if windows.is_empty() {
            return MonitorStatus {
                severity: Severity::Warn,
                state: MonitorState::NoGameWindow,
                headline: "Окно Lineage II не найдено".into(),
                detail: "Запустите игру — мониторинг начнётся автоматически.".into(),
                hp_percent: None,
                pid: None,
                updated,
            };
        }

        if detected.is_empty() {
            let w = &windows[0];
            let detail = if windows.len() > 1 {
                format!(
                    "Найдено окон L2: {}. Полосы HP/MP не видны — уберите перекрытие с области HUD.",
                    windows.len()
                )
            } else {
                "Окно L2 найдено, но полосы HP/MP не видны. Уберите перекрытие с области HUD."
                    .into()
            };
            return MonitorStatus {
                severity: Severity::Warn,
                state: MonitorState::HudNotFound,
                headline: "HUD персонажа не найден".into(),
                detail,
                hp_percent: None,
                pid: Some(w.pid),
                updated,
            };
        }

        // Показываем проблемный клиент, если он есть, иначе первый найденный.
        let (primary_w, primary_d) = detected
            .iter()
            .find(|(_, d)| d.hp_percent < HP_ALERT_PERCENT)
            .unwrap_or(&detected[0]);
        let hp = primary_d.hp_percent;
        let st = self.states.get(&primary_w.hwnd);

        let mut base = format!(
            "Клиент PID {} • HUD {}×{} px",
            primary_w.pid, primary_d.bar_width, primary_d.bar_height
        );
        if detected.len() > 1 {
            base.push_str(&format!(" • активных клиентов: {}", detected.len()));
        }

        let extra: String;
        let (severity, headline) = if hp < HP_ALERT_PERCENT {
            match st {
                Some(s) if s.awaiting_ack => {
                    extra = "Уведомление отправляется в Telegram…".into();
                    (
                        Severity::Danger,
                        "HP ниже 15% — отправка уведомления".to_string(),
                    )
                }
                Some(s) if s.death_hold => {
                    extra = "HP низкий, но окна «Воскрешение» не видно — похоже на ложную смерть (баг/телепорт/ресинк); уведомление отложено до подтверждения окном.".into();
                    (
                        Severity::Warn,
                        "HP ниже 15% — ожидание окна «Воскрешение»".to_string(),
                    )
                }
                Some(s) if s.retry_pending => {
                    let wait = s
                        .next_retry
                        .map(|t| {
                            t.saturating_duration_since(Instant::now())
                                .as_secs_f32()
                                .ceil() as u64
                        })
                        .unwrap_or(0)
                        .max(1);
                    let err = s
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "ошибка отправки".into());
                    extra = format!("{err} • повтор через {wait} с");
                    (
                        Severity::Danger,
                        "HP ниже 15% — уведомление не отправлено".to_string(),
                    )
                }
                Some(s) if !s.armed => {
                    if s.last_ack_ok == Some(true) {
                        let at = s.last_alert_hms.clone().unwrap_or_default();
                        extra = format!(
                            "Отправлено в {at}. Повторно не отправится, пока HP не восстановится."
                        );
                        (
                            Severity::Danger,
                            "Персонаж погиб — уведомление отправлено".to_string(),
                        )
                    } else {
                        extra = "Тревога активна, ожидание подтверждения.".into();
                        (Severity::Danger, "HP ниже 15% — тревога".to_string())
                    }
                }
                _ => {
                    extra = "Тревога сработает после двух сканов подряд.".into();
                    (Severity::Warn, "HP ниже 15% — подтверждение".to_string())
                }
            }
        } else {
            let recovering = st.is_some_and(|s| !s.armed && s.high_streak < CONFIRM_SCANS);
            if recovering {
                extra =
                    "HP восстанавливается — тревога перевзведётся после двух сканов ≥ 15%.".into();
            } else if st.is_some_and(|s| !s.armed) {
                extra = "Ожидание подтверждения восстановления HP.".into();
            } else {
                extra = "Тревога взведена: при HP ниже 15% придёт уведомление в Telegram.".into();
            }
            (Severity::Ok, "Мониторинг активен".to_string())
        };

        let mut detail = if extra.is_empty() {
            base
        } else {
            format!("{base} • {extra}")
        };
        if st.is_some_and(|s| s.resurrection_fail_open) {
            detail.push_str(
                " • окно Воскрешение не подтверждено (OCR недоступен), отправляю без подтверждения",
            );
        }

        let state = if hp < HP_ALERT_PERCENT {
            match st {
                Some(s) if s.awaiting_ack => MonitorState::SendingAlert,
                Some(s) if s.retry_pending => MonitorState::AlertSendFailed,
                Some(s) if !s.armed => {
                    if s.last_ack_ok == Some(true) {
                        MonitorState::AlertSent
                    } else {
                        MonitorState::AlertArmed
                    }
                }
                _ => MonitorState::LowHpConfirming,
            }
        } else {
            MonitorState::Monitoring
        };

        MonitorStatus {
            severity,
            state,
            headline,
            detail,
            hp_percent: Some(hp),
            pid: Some(primary_w.pid),
            updated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_should_retain_obeys_window_and_ack_limits() {
        assert!(state_should_retain(true, PRUNE_SCANS * 20, false, false));
        assert!(state_should_retain(false, PRUNE_SCANS - 1, false, false));
        assert!(state_should_retain(false, PRUNE_SCANS * 20, false, true));
        assert!(state_should_retain(
            false,
            PRUNE_SCANS * 10 - 1,
            true,
            false
        ));
        assert!(!state_should_retain(false, PRUNE_SCANS * 10, true, false));
        assert!(!state_should_retain(
            false,
            PRUNE_SCANS * 10 + 1,
            true,
            false
        ));
    }

    #[test]
    fn region_title_matches_any_matching_or_empty_title() {
        assert!(region_title_matches("", "Lineage II"));
        assert!(region_title_matches("Lineage II", "Lineage II"));
        assert!(region_title_matches("lineage ii", "Lineage II"));
        assert!(!region_title_matches("Другой клиент", "Lineage II"));
    }

    #[test]
    fn retry_delay_honors_rate_limit_and_keeps_regular_backoff() {
        assert_eq!(retry_delay(Some(30), 1), Duration::from_secs(30));
        assert_eq!(retry_delay(Some(0), 1), Duration::from_secs(1));
        assert_eq!(retry_delay(None, 2), Duration::from_secs(6));
        assert_eq!(retry_delay(None, 10), Duration::from_secs(15));
    }

    #[test]
    fn hud_check_points_include_centers_and_inner_edges() {
        let hp = BarRect {
            x0: 10,
            y0: 20,
            x1: 50,
            y1: 24,
        };
        let mp = BarRect {
            x0: 12,
            y0: 40,
            x1: 52,
            y1: 44,
        };
        assert_eq!(
            hud_check_points(&hp, &mp, 100, 80),
            vec![(30, 22), (32, 42), (12, 22), (48, 22), (14, 42), (50, 42)]
        );
    }

    #[test]
    fn hud_check_points_clamp_to_client_bounds() {
        let hp = BarRect {
            x0: -5,
            y0: -8,
            x1: 102,
            y1: 84,
        };
        let mp = BarRect {
            x0: 98,
            y0: 75,
            x1: 120,
            y1: 90,
        };
        let points = hud_check_points(&hp, &mp, 100, 80);

        assert!(points
            .iter()
            .all(|(x, y)| (0..100).contains(x) && (0..80).contains(y)));
        assert_eq!(points[2], (0, 38));
        assert_eq!(points[3], (99, 38));
        assert_eq!(points[4], (99, 79));
        assert_eq!(points[5], (99, 79));
    }

    #[test]
    fn test_retry_expired_checks_ttl_boundary() {
        let created = Instant::now();
        assert!(!test_retry_expired(
            created,
            created + TEST_RETRY_TTL - Duration::from_secs(1)
        ));
        assert!(!test_retry_expired(created, created + TEST_RETRY_TTL));
        assert!(test_retry_expired(
            created,
            created + TEST_RETRY_TTL + Duration::from_nanos(1)
        ));
    }

    #[test]
    fn alert_requires_resurrection_only_below_one_percent() {
        assert!(alert_requires_resurrection(0.0));
        assert!(alert_requires_resurrection(0.4));
        assert!(!alert_requires_resurrection(1.0));
        assert!(!alert_requires_resurrection(10.0));
    }

    #[test]
    fn death_latch_blocks_repeats_until_hp_recovers() {
        let mut st = ClientState::new();
        st.death_latched = true;
        // HP остаётся 0% много сканов подряд — защёлка держит.
        for _ in 0..10 {
            st.track_hp(0.0);
            assert!(st.death_latched, "защёлка должна держать при HP 0%");
        }
        // Два скана выше порога — мало; падение HP сбрасывает серию.
        st.track_hp(35.0);
        st.track_hp(35.0);
        assert!(st.death_latched, "двух сканов недостаточно для снятия");
        st.track_hp(0.0);
        assert!(
            st.death_latched,
            "падение HP сбрасывает серию восстановления"
        );
        // Три скана подряд выше безопасного порога — защёлка снята.
        st.track_hp(35.0);
        st.track_hp(35.0);
        st.track_hp(35.0);
        assert!(!st.death_latched, "3 скана HP > 30% снимают защёлку");
    }

    #[test]
    fn hud_missing_and_rearm_do_not_unlatch_death() {
        let mut st = ClientState::new();
        st.death_latched = true;
        st.rearm();
        st.rearm_disconnect();
        st.missing_streak = 100;
        assert!(
            st.death_latched,
            "пропадание HUD, взвод и дисконнект не снимают защёлку смерти"
        );
    }

    #[test]
    fn pid_change_unlatches_death() {
        let mut st = ClientState::new();
        st.note_pid(111);
        st.death_latched = true;
        st.disconnect_seen_streak = 1;
        st.note_pid(222);
        assert!(
            !st.death_latched,
            "смена PID (персонаж/окно) снимает защёлку"
        );
        assert_eq!(
            st.disconnect_seen_streak, 0,
            "смена PID сбрасывает серию обнаружения дисконнекта"
        );
        st.death_latched = true;
        st.note_pid(222);
        assert!(st.death_latched, "тот же PID защёлку держит");
    }

    #[test]
    fn interval_suppresses_second_alert() {
        let now = Instant::now();
        assert!(!alert_interval_suppressed(None, now, 300));
        assert!(alert_interval_suppressed(Some(now), now, 300));
        assert!(alert_interval_suppressed(
            Some(now - Duration::from_secs(299)),
            now,
            300
        ));
        assert!(!alert_interval_suppressed(
            Some(now - Duration::from_secs(300)),
            now,
            300
        ));
    }

    #[test]
    fn client_alert_intervals_are_independent() {
        let now = Instant::now();
        let mut client_a = ClientState::new();
        let client_b = ClientState::new();
        client_a.last_alert_at = Some(now);

        assert!(alert_interval_suppressed(client_a.last_alert_at, now, 300));
        assert!(!alert_interval_suppressed(client_b.last_alert_at, now, 300));
    }

    #[test]
    fn death_due_now_only_checks_the_requested_window() {
        let hwnd_a = 1;
        let hwnd_b = 2;
        let mut client_a = ClientState::new();
        client_a.low_streak = CONFIRM_SCANS - 1;
        let client_b = ClientState::new();
        let states = HashMap::from([(hwnd_a, client_a), (hwnd_b, client_b)]);

        assert!(death_due_now(&states, hwnd_a), "взведённое окно A готово");
        assert!(
            !death_due_now(&states, hwnd_b),
            "окно B не должно объединяться"
        );
    }

    #[test]
    fn disconnect_requires_two_consecutive_scans() {
        let mut st = ClientState::new();
        assert!(
            !st.track_disconnect_seen(true),
            "после одного скана тревогу не отправляем"
        );
        assert_eq!(st.disconnect_seen_streak, 1);
        assert!(
            st.track_disconnect_seen(true),
            "после двух подряд сканов окно подтверждено"
        );
        assert_eq!(st.disconnect_seen_streak, 2);
        assert!(
            !st.track_disconnect_seen(false),
            "пропуск сбрасывает серию и подтверждение"
        );
        assert_eq!(st.disconnect_seen_streak, 0);

        st.track_disconnect_seen(true);
        st.rearm_disconnect();
        assert_eq!(
            st.disconnect_seen_streak, 0,
            "перевзвод сбрасывает серию обнаружения"
        );
    }

    #[test]
    fn death_and_disconnect_same_scan_produce_one_message() {
        let merged = merged_death_text(0.0, 6088, true, None);
        assert!(merged.contains("погиб"), "смерть должна быть в подписи");
        assert!(
            merged.contains("Переподключение"),
            "окно дисконнекта объединяется в ту же подпись"
        );
        let plain = merged_death_text(0.0, 6088, false, None);
        assert!(
            !plain.contains("Переподключение"),
            "без окна дисконнекта подпись остаётся обычной"
        );
    }

    #[test]
    fn killer_line_inserted_between_hp_and_pid() {
        let with_killer = merged_death_text(0.0, 6088, false, Some("Барон Сир"));
        assert!(
            with_killer.contains("HP: 0%\nУбийца: Барон Сир\nКлиент L2 PID 6088"),
            "строка «Убийца» стоит сразу после HP и до строки PID"
        );
        let without = merged_death_text(0.0, 6088, false, None);
        assert!(
            !without.contains("Убийца"),
            "без имени убийцы сообщение остаётся прежним"
        );
        // Ветка «HP ниже 15%» (не смерть): тот же порядок строк.
        let low_hp = merged_death_text(10.0, 6088, false, Some("Ghost Archer"));
        assert!(low_hp.contains("HP: 10.0% (порог 15%)\nУбийца: Ghost Archer\nКлиент L2"));
    }

    #[test]
    fn killer_follow_up_message_has_expected_format() {
        assert_eq!(
            killer_follow_up_text("Барон Сир", 6088),
            "Убийца: Барон Сир (клиент L2 PID 6088)"
        );
    }

    #[test]
    fn killer_response_is_ignored_when_pid_changes() {
        assert!(killer_response_matches(Some(7), 7, 6088, Some(6088)));
        assert!(!killer_response_matches(Some(7), 7, 6088, Some(9001)));
        assert!(!killer_response_matches(Some(7), 7, 6088, None));
    }

    #[test]
    fn death_state_due_blocked_by_hold_latch_and_awaiting() {
        let mut st = ClientState::new();
        st.armed = true;
        assert!(
            death_state_due(&st),
            "взвод без защёлки — смерть к отправке"
        );
        st.death_latched = true;
        assert!(!death_state_due(&st), "защёлка блокирует");
        st.death_latched = false;
        st.death_hold = true;
        assert!(
            !death_state_due(&st),
            "удержание без окна «Воскрешение» блокирует отправку и слияние"
        );
        st.death_hold = false;
        st.awaiting_ack = true;
        assert!(!death_state_due(&st), "ожидание ответа Telegram блокирует");
    }

    #[test]
    fn death_hold_resets_on_recovery_rearm_and_pid_change() {
        let now = Instant::now();
        let mut st = ClientState::new();
        st.death_hold = true;
        st.resurrection_in_flight = true;
        st.resurrection_fail_streak = 3;
        st.resurrection_check_at = Some(now);
        // Восстановление HP снимает удержание и таймер.
        st.track_hp(40.0);
        assert!(!st.death_hold, "восстановление HP снимает удержание");
        assert!(
            !st.resurrection_in_flight,
            "восстановление HP сбрасывает OCR-запрос"
        );
        assert_eq!(
            st.resurrection_fail_streak, 0,
            "восстановление HP сбрасывает счётчик ошибок OCR"
        );
        assert!(
            st.resurrection_check_at.is_none(),
            "таймер снят вместе с удержанием"
        );
        // Перевзвод тоже снимает.
        st.death_hold = true;
        st.resurrection_in_flight = true;
        st.resurrection_fail_streak = 3;
        st.resurrection_check_at = Some(now);
        st.rearm();
        assert!(
            !st.death_hold && st.resurrection_check_at.is_none(),
            "rearm снимает удержание"
        );
        assert!(!st.resurrection_in_flight, "rearm сбрасывает OCR-запрос");
        assert_eq!(
            st.resurrection_fail_streak, 0,
            "rearm сбрасывает счётчик ошибок OCR"
        );
        // Смена PID снимает.
        st.note_pid(111);
        st.death_hold = true;
        st.resurrection_in_flight = true;
        st.resurrection_fail_streak = 3;
        st.resurrection_check_at = Some(now);
        st.note_pid(222);
        assert!(
            !st.death_hold,
            "смена PID (персонаж/окно) снимает удержание"
        );
        assert!(
            !st.resurrection_in_flight,
            "смена PID сбрасывает OCR-запрос"
        );
        assert_eq!(
            st.resurrection_fail_streak, 0,
            "смена PID сбрасывает счётчик ошибок OCR"
        );
    }

    #[test]
    fn resurrection_response_action_handles_confirmed_and_fail_open() {
        assert_eq!(
            resurrection_response_action(Ok(true), 4),
            ResurrectionAction::Confirmed
        );
        assert_eq!(
            resurrection_response_action(Ok(false), 0),
            ResurrectionAction::Hold(1)
        );
        assert_eq!(
            resurrection_response_action(Err(()), RESURRECTION_FAIL_OPEN - 1),
            ResurrectionAction::FailOpen
        );
    }

    #[test]
    fn resurrection_check_throttled_during_hold() {
        let now = Instant::now();
        let mut st = ClientState::new();
        // Проверка ещё не шла — она должна пройти сразу.
        assert!(st.resurrection_check_due(now));
        // Удержание поставлено, следующая проверка через 1 с: на каждом
        // скане OCR не дёргаем, ждём истечения таймера.
        st.death_hold = true;
        st.resurrection_check_at = Some(now + Duration::from_millis(1000));
        assert!(
            !st.resurrection_check_due(now),
            "внутри интервала OCR пропускаем"
        );
        assert!(!st.resurrection_check_due(now + Duration::from_millis(500)));
        assert!(
            st.resurrection_check_due(now + Duration::from_millis(1000)),
            "по истечении интервала — время следующей проверки"
        );
        // Без удержания проверка идёт независимо от таймера.
        st.death_hold = false;
        assert!(st.resurrection_check_due(now));
    }
}
