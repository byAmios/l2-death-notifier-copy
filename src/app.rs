//! Графический интерфейс L2 Death Notifier (eframe / egui).
//!
//! Тёмная компактная панель: статус мониторинга, текущий HP, поля токена и
//! Chat ID, две кнопки проверки, галочка автозапуска с Windows в трее. Поля
//! читаются из config.json при запуске, а по кнопке «Сохранить» записываются
//! обратно в config.json. Крестик окна сворачивает программу в трей; выход —
//! через меню значка в трее.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{
    self, Align, Color32, CornerRadius, FontFamily, FontId, Layout, Margin, RichText, Stroke,
    TextStyle,
};

use crate::autostart;
use crate::config::{self, HudRegion, ScanRegion, StartupConfig};
use crate::monitor::{
    MonitorConfig, MonitorStatus, Severity, TestDeathEvent, TestDeathNotice,
    TestDisconnectEvent, UiEvent, HP_ALERT_PERCENT,
};
use crate::telegram::{self, TelegramRequest, TelegramResult, TgKind};
use crate::tray::{self, TrayHandle};
use crate::win;

const BG: Color32 = Color32::from_rgb(13, 16, 22);
const CARD: Color32 = Color32::from_rgb(22, 27, 36);
const CARD_BORDER: Color32 = Color32::from_rgb(40, 48, 62);
const INPUT_BG: Color32 = Color32::from_rgb(12, 16, 23);
const INPUT_BORDER: Color32 = Color32::from_rgb(52, 62, 80);
const TEXT: Color32 = Color32::from_rgb(233, 237, 243);
const MUTED: Color32 = Color32::from_rgb(142, 152, 168);
const DIM: Color32 = Color32::from_rgb(100, 110, 126);
const GOLD: Color32 = Color32::from_rgb(236, 180, 76);
const RED: Color32 = Color32::from_rgb(230, 78, 67);
const RED_DARK: Color32 = Color32::from_rgb(96, 34, 34);
const GREEN: Color32 = Color32::from_rgb(78, 196, 132);
const AMBER: Color32 = Color32::from_rgb(240, 176, 64);
/// Розовый тревоги: HP < 15% / смерть персонажа / защёлка смерти (#FF69B4).
/// Отдельный от оранжевого «внимание» и красного «ошибка/дисконнект».
const ALERT_PINK: Color32 = Color32::from_rgb(255, 105, 180);
const BLUE: Color32 = Color32::from_rgb(48, 126, 212);
const BLUE_DISABLED: Color32 = Color32::from_rgb(40, 54, 74);
const RED_DISABLED: Color32 = Color32::from_rgb(54, 38, 40);

struct TestOutcome {
    ok: bool,
    title: String,
    text: String,
    hms: String,
}

struct LiveOutcome {
    ok: bool,
    text: String,
    hms: String,
}

struct SaveOutcome {
    ok: bool,
    text: String,
}

/// Состояние редактора области HP: скриншот окна игры и выделяемый прямоугольник.
struct RegionEditor {
    tex: egui::TextureHandle,
    /// Размер клиентской области (px) и масштаб превью (px превью на px клиента).
    cw: usize,
    ch: usize,
    scale: f32,
    /// Начало и конец выделения как смещения (px) от левого верхнего угла картинки.
    start: Option<egui::Vec2>,
    cur: Option<egui::Vec2>,
    error: Option<String>,
    /// Исходный кадр (BGRA): из него вырезается миниатюра после применения.
    src: win::CapturedImage,
    /// Заголовок окна, с которого снят скриншот: область привязывается к нему.
    window_title: String,
}

/// Миниатюра вырезанной области (≤100×100 px) для показа после сохранения.
struct RegionThumb {
    bgra: Vec<u8>,
    w: usize,
    h: usize,
}

/// Захватывает клиентскую область первого окна L2 в фоновом потоке и
/// возвращает кадр вместе с заголовком окна (область привязывается к нему).
fn capture_first_l2_window() -> Result<(win::CapturedImage, String), String> {
    let windows = win::find_l2_windows();
    let Some(w) = windows.first() else {
        return Err(
            "Окно Lineage II не найдено — запустите игру и попробуйте снова.".to_string()
        );
    };
    match win::capture_screen_region(
        w.origin_x,
        w.origin_y,
        w.client_w,
        w.client_h,
    ) {
        Some(img) => Ok((img, w.title.clone())),
        None => Err(
            "Не удалось снять окно игры (окно вне экрана или GDI недоступен).".to_string()
        ),
    }
}

pub struct L2NotifierApp {
    token: String,
    chat_id: String,
    /// Минимальный интервал между тревогами (сек) — строка для поля ввода.
    min_alert_interval: String,
    show_token: bool,
    /// Окно справки по настройке Telegram-бота (не сохраняется в config.json).
    show_help: bool,
    config_source: Option<PathBuf>,
    save_feedback: Option<SaveOutcome>,
    /// Ручная область сканирования: доли клиентской области, привязка к окну.
    scan_region: Option<ScanRegion>,
    /// Устаревшая область в пикселях (ключ `"HpRegion"` старых config.json).
    legacy_hp_region: Option<HudRegion>,
    /// Миниатюра сохранённой области и её текстура (None — область не сохранена).
    region_thumb: Option<RegionThumb>,
    region_thumb_tex: Option<egui::TextureHandle>,
    /// Состояние редактора области (Some, пока открыт «Выбрать область»).
    region_editor: Option<RegionEditor>,
    /// Результат операций сохранения/сброса области.
    region_feedback: Option<SaveOutcome>,
    /// Асинхронный захват окна для редактора области: приёмник результата из
    /// фонового потока (None, пока захват не запущен или ещё не завершён).
    region_capture_rx: Option<mpsc::Receiver<Result<(win::CapturedImage, String), String>>>,
    /// Флаг «Определять убийцу по чату (OCR)»: при false путь OCR не
    /// выполняется вовсе (запись в config.json — сразу при переключении).
    enable_killer_ocr: bool,
    /// Предпочтительный язык OCR убийцы («Авто»/«Русский»/«English»):
    /// запись в config.json — сразу при нажатии кнопки выбора.
    ocr_language: String,
    /// Область чата для OCR убийцы: доли клиентской области окна L2.
    chat_region: Option<ScanRegion>,
    /// Состояние второго (независимого) редактора — области чата.
    chat_region_editor: Option<RegionEditor>,
    /// Приёмник асинхронного захвата окна для редактора области чата.
    chat_region_capture_rx: Option<mpsc::Receiver<Result<(win::CapturedImage, String), String>>>,
    /// Миниатюра выбранной области чата и её текстура (None — не выбрана).
    chat_region_thumb: Option<RegionThumb>,
    chat_region_thumb_tex: Option<egui::TextureHandle>,
    /// Результат операций карточки OCR (галочка, выбор/сброс области чата).
    ocr_feedback: Option<SaveOutcome>,
    /// Текст последней строки «Тест OCR» (распознанный текст или ошибка).
    ocr_test_text: String,
    /// Результат «Тест OCR» — ошибка (красная строка) или успех.
    ocr_test_error: bool,
    /// Превью области чата из «Тест OCR» (BGRA-байты + размер) и его текстура.
    ocr_preview: Option<(Vec<u8>, usize, usize)>,
    ocr_preview_tex: Option<egui::TextureHandle>,
    shared: Arc<Mutex<MonitorConfig>>,
    tg_tx: mpsc::Sender<TelegramRequest>,
    /// Канал тестовых событий «смерти» в фоновый монитор.
    test_tx: mpsc::Sender<TestDeathEvent>,
    /// Канал тестовых событий «дисконнекта» в фоновый монитор.
    test_disc_tx: mpsc::Sender<TestDisconnectEvent>,
    /// Канал кнопки «Тест OCR» в фоновый монитор (сигнал без данных).
    test_ocr_tx: mpsc::Sender<()>,
    /// Галочка «игнорировать кулдаун» для теста смерти.
    test_bypass_cooldown: bool,
    /// Детали последнего запущенного теста «смерти» (статус «последний тест»).
    test_notice: Option<TestDeathNotice>,
    ui_rx: mpsc::Receiver<UiEvent>,
    status: MonitorStatus,
    pending_test: Option<(TgKind, Instant)>,
    test_outcome: Option<TestOutcome>,
    live_outcome: Option<LiveOutcome>,
    validation_error: Option<String>,
    stop: Arc<AtomicBool>,
    tray: Option<TrayHandle>,
    exit_requested: Arc<AtomicBool>,
    exit_close_sent: bool,
    /// Зеркало значения автозапуска в реестре для текущего пути к exe.
    autostart: bool,
    /// При старте с `--minimized` окно нужно спрятать на первом же кадре.
    start_hidden_pending: bool,
}

impl L2NotifierApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        startup: StartupConfig,
        shared: Arc<Mutex<MonitorConfig>>,
        tg_tx: mpsc::Sender<TelegramRequest>,
        test_tx: mpsc::Sender<TestDeathEvent>,
        test_disc_tx: mpsc::Sender<TestDisconnectEvent>,
        test_ocr_tx: mpsc::Sender<()>,
        ui_rx: mpsc::Receiver<UiEvent>,
        stop: Arc<AtomicBool>,
        tray: Option<TrayHandle>,
        exit_requested: Arc<AtomicBool>,
        start_minimized: bool,
    ) -> Self {
        configure_style(&cc.egui_ctx);
        // Без значка трея прятать окно нельзя: управлять программой было бы нечем.
        let start_hidden_pending = start_minimized && tray.is_some();
        Self {
            token: startup.token,
            chat_id: startup.chat_id,
            min_alert_interval: startup.min_alert_interval_sec.to_string(),
            show_token: false,
            show_help: false,
            config_source: startup.source,
            save_feedback: None,
            scan_region: startup.scan_region,
            legacy_hp_region: startup.hp_region,
            region_thumb: None,
            region_thumb_tex: None,
            region_editor: None,
            region_feedback: None,
            region_capture_rx: None,
            enable_killer_ocr: startup.enable_killer_ocr,
            ocr_language: startup.ocr_language,
            chat_region: startup.chat_region,
            chat_region_editor: None,
            chat_region_capture_rx: None,
            chat_region_thumb: None,
            chat_region_thumb_tex: None,
            ocr_feedback: None,
            ocr_test_text: String::new(),
            ocr_test_error: false,
            ocr_preview: None,
            ocr_preview_tex: None,
            shared,
            tg_tx,
            test_tx,
            test_disc_tx,
            test_ocr_tx,
            test_bypass_cooldown: false,
            test_notice: None,
            ui_rx,
            status: MonitorStatus::default(),
            pending_test: None,
            test_outcome: None,
            live_outcome: None,
            validation_error: None,
            stop,
            tray,
            exit_requested,
            exit_close_sent: false,
            autostart: autostart::is_enabled(),
            start_hidden_pending,
        }
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        while let Ok(ev) = self.ui_rx.try_recv() {
            match ev {
                UiEvent::Monitor(status) => self.status = status,
                UiEvent::Telegram(result) => self.handle_telegram(result),
                UiEvent::TestDeathRejected(text) => {
                    // Монитор отклонил тест (кулдаун, нет окна/настроек) — сообщение юзеру.
                    self.test_outcome = Some(TestOutcome {
                        ok: false,
                        title: test_title(TgKind::TestDeath).to_string(),
                        text,
                        hms: win::local_time_hms(),
                    });
                    if matches!(self.pending_test, Some((TgKind::TestDeath, _))) {
                        self.pending_test = None;
                    }
                }
                UiEvent::TestDeathFired(notice) => {
                    // Тест запущен: монитор снял реальный скриншот, прогнал
                    // детектор и поставил запрос в очередь Telegram.
                    self.test_notice = Some(notice);
                    if matches!(self.pending_test, Some((TgKind::TestDeath, _))) {
                        self.test_outcome = Some(TestOutcome {
                            ok: true,
                            title: test_title(TgKind::TestDeath).to_string(),
                            text: "Тест запущен: скриншот снят, детектор прогнан, отправлено в очередь Telegram…".into(),
                            hms: win::local_time_hms(),
                        });
                    }
                }
                UiEvent::TestDisconnectRejected(text) => {
                    // Монитор отклонил тест дисконнекта (кулдаун, нет окна/настроек).
                    self.test_outcome = Some(TestOutcome {
                        ok: false,
                        title: test_title(TgKind::TestDisconnect).to_string(),
                        text,
                        hms: win::local_time_hms(),
                    });
                    if matches!(self.pending_test, Some((TgKind::TestDisconnect, _))) {
                        self.pending_test = None;
                    }
                }
                UiEvent::TestDisconnectFired(notice) => {
                    // Тест дисконнекта запущен монитором.
                    self.test_notice = Some(notice);
                    if matches!(self.pending_test, Some((TgKind::TestDisconnect, _))) {
                        self.test_outcome = Some(TestOutcome {
                            ok: true,
                            title: test_title(TgKind::TestDisconnect).to_string(),
                            text: "Тест дисконнекта запущен: скриншот снят, детектор прогнан, отправлено в очередь Telegram…".into(),
                            hms: win::local_time_hms(),
                        });
                    }
                }
                UiEvent::TestOcrResult(text, preview, millis, langs, frame, stats) => {
                    // Результат «Тест OCR»: язык + размер кадра до/после
                    // предобработки + время + статистика яркости + сырой
                    // распознанный текст (или причина) + итоговая строка
                    // убийцы/причины; при наличии кропа — мини-превью того
                    // кадра, что реально ушёл в OCR (BGRA→RGBA).
                    // Успех — когда монитор прислал кадр области (preview Some).
                    self.ocr_test_error = preview.is_none();
                    let mut display = text;
                    if millis > 0 || !langs.is_empty() || !frame.is_empty() {
                        let lang_part = if langs.is_empty() { "—".to_string() } else { langs };
                        let frame_part = if frame.is_empty() { "—".to_string() } else { frame };
                        display = format!(
                            "Язык: {lang_part} • Кадр: {frame_part} px • Время: {millis} мс\n{display}"
                        );
                    }
                    if !stats.is_empty() {
                        display = format!("Кадр {stats}\n{display}");
                    }
                    self.ocr_test_text = display;
                    self.ocr_preview = preview;
                    self.ocr_preview_tex = self
                        .ocr_preview
                        .as_ref()
                        .map(|(bgra, w, h)| load_ocr_preview_texture(ctx, bgra, *w, *h));
                }
            }
        }
        if let Some((kind, started)) = self.pending_test {
            if started.elapsed() > Duration::from_secs(95) {
                self.pending_test = None;
                self.test_outcome = Some(TestOutcome {
                    ok: false,
                    title: test_title(kind).to_string(),
                    text: "Превышено время ожидания ответа Telegram. Проверьте интернет и повторите."
                        .into(),
                    hms: win::local_time_hms(),
                });
            }
        }
    }

    /// Опрос приёмника асинхронного захвата окна: когда фоновый поток прислал
    /// кадр — открыть редактор области (`chat == false` — редактор HP-области,
    /// `chat == true` — редактор области чата); пока кадров нет — вернуть
    /// приёмник на место и запросить перерисовку.
    fn poll_region_capture(&mut self, ctx: &egui::Context, chat: bool) {
        let rx = if chat {
            self.chat_region_capture_rx.take()
        } else {
            self.region_capture_rx.take()
        };
        let Some(rx) = rx else { return };
        match rx.try_recv() {
            Ok(Ok((img, title))) => {
                if chat {
                    self.open_chat_region_editor_with_image(ctx, img, title);
                } else {
                    self.open_region_editor_with_image(ctx, img, title);
                }
            }
            Ok(Err(err)) => {
                if chat {
                    self.ocr_feedback = Some(SaveOutcome { ok: false, text: err });
                } else {
                    self.region_feedback = Some(SaveOutcome { ok: false, text: err });
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                // Кадр ещё не готов: вернём приёмник и запросим перерисовку.
                if chat {
                    self.chat_region_capture_rx = Some(rx);
                } else {
                    self.region_capture_rx = Some(rx);
                }
                ctx.request_repaint();
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                if chat {
                    self.ocr_feedback = Some(SaveOutcome {
                        ok: false,
                        text: "Не удалось получить снимок окна.".to_string(),
                    });
                } else {
                    self.region_feedback = Some(SaveOutcome {
                        ok: false,
                        text: "Не удалось получить снимок окна.".to_string(),
                    });
                }
            }
        }
    }

    fn handle_telegram(&mut self, res: TelegramResult) {
        let hms = win::local_time_hms();
        match res.kind {
            TgKind::TestTelegram | TgKind::TestDeath | TgKind::TestDisconnect => {
                let title = test_title(res.kind).to_string();
                if res.ok {
                    let text = match res.kind {
                        TgKind::TestTelegram => {
                            "Сообщение доставлено. Привязка к боту работает.".to_string()
                        }
                        TgKind::TestDeath => {
                            "Тестовая смерть прошла через монитор и доставлена в Telegram."
                                .to_string()
                        }
                        _ => "Тест дисконнекта прошёл через монитор и доставлен в Telegram."
                            .to_string(),
                    };
                    self.test_outcome = Some(TestOutcome {
                        ok: true,
                        title,
                        text,
                        hms,
                    });
                } else {
                    self.test_outcome = Some(TestOutcome {
                        ok: false,
                        title,
                        text: res
                            .error
                            .unwrap_or_else(|| "Не удалось отправить сообщение.".into()),
                        hms,
                    });
                }
                if matches!(self.pending_test, Some((k, _)) if k == res.kind) {
                    self.pending_test = None;
                }
            }
            TgKind::Disconnect | TgKind::KillerFollowUp => {
                // Состоянием дисконнекта управляет монитор; follow-up не меняет
                // результат доставки основной тревоги.
            }
            TgKind::LiveAlert => {
                let out = if res.ok {
                    LiveOutcome {
                        ok: true,
                        text: "Уведомление о смерти доставлено в Telegram.".to_string(),
                        hms,
                    }
                } else {
                    LiveOutcome {
                        ok: false,
                        text: res
                            .error
                            .unwrap_or_else(|| "неизвестная ошибка Telegram".into()),
                        hms,
                    }
                };
                self.live_outcome = Some(out);
            }
        }
    }

    fn sync_config(&mut self) {
        if let Ok(mut cfg) = self.shared.lock() {
            if cfg.token != self.token {
                cfg.token = self.token.clone();
            }
            if cfg.chat_id != self.chat_id {
                cfg.chat_id = self.chat_id.clone();
            }
            if let Ok(v) = self.min_alert_interval.trim().parse::<u32>() {
                if cfg.min_alert_interval_sec != v {
                    cfg.min_alert_interval_sec = v;
                }
            }
            if cfg.enable_killer_ocr != self.enable_killer_ocr {
                cfg.enable_killer_ocr = self.enable_killer_ocr;
            }
            if cfg.ocr_language != self.ocr_language {
                cfg.ocr_language = self.ocr_language.clone();
            }
            if cfg.chat_region != self.chat_region {
                cfg.chat_region = self.chat_region.clone();
            }
        }
    }

    /// Кнопка «Сохранить»: пишет токен и Chat ID в config.json
    /// (или создаёт файл, если его ещё нет).
    fn save_settings(&mut self) {
        self.save_feedback = None;
        let token = self.token.trim().to_string();
        let chat_id = self.chat_id.trim().to_string();

        let validation = if token.is_empty() {
            Some("Введите токен бота Telegram.")
        } else if !token.contains(':') {
            Some("Токен выглядит некорректно: ожидается формат 123456789:AA…")
        } else if chat_id.is_empty() {
            Some("Введите Chat ID получателя.")
        } else {
            None
        };
        if let Some(msg) = validation {
            self.save_feedback = Some(SaveOutcome {
                ok: false,
                text: msg.to_string(),
            });
            return;
        }
        // Минимальный интервал между тревогами: пусто = 300 по умолчанию,
        // нецелое значение — ошибка ввода.
        let interval: u32 = match self.min_alert_interval.trim() {
            "" => 300,
            s => match s.parse::<u32>() {
                Ok(v) => v,
                Err(_) => {
                    self.save_feedback = Some(SaveOutcome {
                        ok: false,
                        text: "Мин. интервал между уведомлениями должен быть целым числом секунд."
                            .to_string(),
                    });
                    return;
                }
            },
        };

        match config::save_settings(&token, &chat_id, self.config_source.as_deref()) {
            Ok(path) => {
                self.token = token;
                self.chat_id = chat_id;
                self.min_alert_interval = interval.to_string();
                self.config_source = Some(path.clone());
                self.save_feedback = Some(SaveOutcome {
                    ok: true,
                    text: format!("Сохранено в {}", path.display()),
                });
                // Минимальный интервал между тревогами — тем же файлом.
                if let Err(err) =
                    config::save_min_alert_interval(interval, self.config_source.as_deref())
                {
                    self.save_feedback = Some(SaveOutcome { ok: false, text: err });
                    return;
                }
                // Мгновенно применяем новые token/chat_id к общему конфигу,
                // который читает фоновый монитор (иначе он продолжит слать
                // уведомления со старыми значениями до следующего кадра).
                self.sync_config();
            }
            Err(err) => {
                self.save_feedback = Some(SaveOutcome { ok: false, text: err });
            }
        }
    }

    /// Переключает автозапуск при входе в Windows (запись в реестр текущего пользователя).
    /// Результат показывается в той же строке, что и результат сохранения настроек.
    fn toggle_autostart(&mut self) {
        let target = !self.autostart;
        let result = if target {
            autostart::enable()
        } else {
            autostart::disable()
        };
        // Всегда сверяемся с реестром: там могло остаться старое значение.
        self.autostart = autostart::is_enabled();
        if let Err(err) = result {
            self.save_feedback = Some(SaveOutcome { ok: false, text: err });
            return;
        }
        if self.autostart == target {
            let text = if target {
                "Автозапуск включён: при входе в Windows программа стартует свёрнутой в трей."
            } else {
                "Автозапуск отключён."
            };
            self.save_feedback = Some(SaveOutcome {
                ok: true,
                text: text.to_string(),
            });
        } else {
            self.save_feedback = Some(SaveOutcome {
                ok: false,
                text: "Не удалось подтвердить изменение автозапуска в реестре Windows."
                    .to_string(),
            });
        }
    }

    /// Открывает редактор области: захватывает окно L2 в фоновом потоке и
    /// грузит скриншот в текстуру, когда результат придёт (UI не блокируется).
    fn open_region_editor(&mut self) {
        self.region_feedback = None;
        let (tx, rx) = mpsc::channel::<Result<(win::CapturedImage, String), String>>();
        // Builder::spawn (а не thread::spawn) — не паникует при нехватке
        // ресурсов, возвращает io::Result, который обрабатываем ниже.
        let spawned = std::thread::Builder::new()
            .name("region-capture".into())
            .spawn(move || {
                // Приёмник мог быть уже сброшен — ошибку отправки игнорируем.
                let _ = tx.send(capture_first_l2_window());
            });
        match spawned {
            Ok(_handle) => {
                self.region_capture_rx = Some(rx);
            }
            Err(err) => {
                self.region_feedback = Some(SaveOutcome {
                    ok: false,
                    text: format!("Не удалось запустить захват окна: {err}"),
                });
            }
        }
    }

    /// Открывает второй (независимый) редактор — области чата для OCR: тот же
    /// фоновый захват окна, но результат уходит в `chat_region_editor`.
    fn open_chat_region_editor(&mut self) {
        self.ocr_feedback = None;
        let (tx, rx) = mpsc::channel::<Result<(win::CapturedImage, String), String>>();
        let spawned = std::thread::Builder::new()
            .name("chat-region-capture".into())
            .spawn(move || {
                let _ = tx.send(capture_first_l2_window());
            });
        match spawned {
            Ok(_handle) => {
                self.chat_region_capture_rx = Some(rx);
            }
            Err(err) => {
                self.ocr_feedback = Some(SaveOutcome {
                    ok: false,
                    text: format!("Не удалось запустить захват окна: {err}"),
                });
            }
        }
    }

    /// Создаёт превью-текстуру из захваченного кадра и открывает редактор области.
    fn open_region_editor_with_image(
        &mut self,
        ctx: &egui::Context,
        img: win::CapturedImage,
        window_title: String,
    ) {
        // Порядок байтов снимка — BGRA; ColorImage в egui ждёт пиксели Color32 (R, G, B, A).
        let mut pixels: Vec<Color32> = Vec::with_capacity(img.width * img.height);
        for px in img.bgra.chunks_exact(4) {
            pixels.push(Color32::from_rgba_unmultiplied(px[2], px[1], px[0], 255));
        }
        let color = egui::ColorImage::new([img.width, img.height], pixels);
        let tex = ctx.load_texture("region_preview", color, egui::TextureOptions::LINEAR);
        let cw = img.width;
        let ch = img.height;
        // Превью: максимум 560×420 px, без увеличения мелких окон.
        let scale = (560.0 / cw.max(1) as f32)
            .min(420.0 / ch.max(1) as f32)
            .min(1.0)
            .max(0.05);
        self.region_editor = Some(RegionEditor {
            tex,
            cw,
            ch,
            scale,
            start: None,
            cur: None,
            error: None,
            src: img,
            window_title,
        });
    }

    /// Создаёт превью-текстуру из захваченного кадра и открывает редактор
    /// области чата (второй независимый редактор по образцу HP-области).
    fn open_chat_region_editor_with_image(
        &mut self,
        ctx: &egui::Context,
        img: win::CapturedImage,
        window_title: String,
    ) {
        // Порядок байтов снимка — BGRA; ColorImage в egui ждёт пиксели Color32 (R, G, B, A).
        let mut pixels: Vec<Color32> = Vec::with_capacity(img.width * img.height);
        for px in img.bgra.chunks_exact(4) {
            pixels.push(Color32::from_rgba_unmultiplied(px[2], px[1], px[0], 255));
        }
        let color = egui::ColorImage::new([img.width, img.height], pixels);
        let tex = ctx.load_texture("chat_region_preview", color, egui::TextureOptions::LINEAR);
        let cw = img.width;
        let ch = img.height;
        // Превью: максимум 560×420 px, без увеличения мелких окон.
        let scale = (560.0 / cw.max(1) as f32)
            .min(420.0 / ch.max(1) as f32)
            .min(1.0)
            .max(0.05);
        self.chat_region_editor = Some(RegionEditor {
            tex,
            cw,
            ch,
            scale,
            start: None,
            cur: None,
            error: None,
            src: img,
            window_title,
        });
    }

    /// Применяет выбранную область: пишет в config.json (`scan_region`,
    /// устаревший ключ `HpRegion` удаляется автоматически) и в общую
    /// конфигурацию монитора, сохраняет миниатюру, закрывает редактор.
    fn apply_region(
        &mut self,
        region: ScanRegion,
        thumb: Option<RegionThumb>,
        ctx: &egui::Context,
    ) {
        self.scan_region = Some(region.clone());
        self.legacy_hp_region = None;
        if let Ok(mut cfg) = self.shared.lock() {
            cfg.scan_region = Some(region.clone());
            cfg.hp_region = None; // миграция: старый ключ больше не нужен
        }
        match config::save_scan_region(Some(&region), self.config_source.as_deref()) {
            Ok(path) => {
                self.config_source = Some(path.clone());
                let win_part = if region.window_title.is_empty() {
                    String::new()
                } else {
                    format!(", окно «{}»", region.window_title)
                };
                self.region_feedback = Some(SaveOutcome {
                    ok: true,
                    text: format!(
                        "Область {:.0}%×{:.0}% от размера окна{} сохранена в {}",
                        region.rel_w * 100.0,
                        region.rel_h * 100.0,
                        win_part,
                        path.display()
                    ),
                });
            }
            Err(e) => {
                self.region_feedback = Some(SaveOutcome { ok: false, text: e });
            }
        }
        self.region_thumb = thumb;
        self.region_thumb_tex = self
            .region_thumb
            .as_ref()
            .map(|t| load_thumb_texture(ctx, "region_thumb", t));
        self.region_editor = None;
    }

    /// Возврат к авто-поиску: убирает область и оба ключа из config.json
    /// (`scan_region` и устаревший `HpRegion`).
    fn reset_region(&mut self) {
        self.scan_region = None;
        self.legacy_hp_region = None;
        self.region_thumb = None;
        self.region_thumb_tex = None;
        if let Ok(mut cfg) = self.shared.lock() {
            cfg.scan_region = None;
            cfg.hp_region = None;
        }
        match config::save_scan_region(None, self.config_source.as_deref()) {
            Ok(path) => {
                self.config_source = Some(path.clone());
                self.region_feedback = Some(SaveOutcome {
                    ok: true,
                    text: format!("Область сброшена до авто-поиска (записано в {})", path.display()),
                });
            }
            Err(e) => {
                self.region_feedback = Some(SaveOutcome { ok: false, text: e });
            }
        }
    }

    /// Путь текущего config.json как &str (для `config::save_chat_region`).
    fn config_source_str(&self) -> Option<&str> {
        self.config_source.as_deref().and_then(|p| p.to_str())
    }

    /// Применяет выбранную область чата: пишет в config.json (`ChatRegion`)
    /// и в общую конфигурацию монитора, сохраняет миниатюру, закрывает
    /// редактор — по образцу `apply_region`, но без миграции `HpRegion`.
    fn apply_chat_region(
        &mut self,
        region: ScanRegion,
        thumb: Option<RegionThumb>,
        ctx: &egui::Context,
    ) {
        self.chat_region = Some(region.clone());
        if let Ok(mut cfg) = self.shared.lock() {
            cfg.chat_region = Some(region.clone());
        }
        match config::save_chat_region(Some(&region), self.config_source_str()) {
            Ok(path) => {
                self.config_source = Some(path.clone());
                let win_part = if region.window_title.is_empty() {
                    String::new()
                } else {
                    format!(", окно «{}»", region.window_title)
                };
                self.ocr_feedback = Some(SaveOutcome {
                    ok: true,
                    text: format!(
                        "Область чата {:.0}%×{:.0}% от размера окна{} сохранена в {}",
                        region.rel_w * 100.0,
                        region.rel_h * 100.0,
                        win_part,
                        path.display()
                    ),
                });
            }
            Err(e) => {
                self.ocr_feedback = Some(SaveOutcome { ok: false, text: e });
            }
        }
        self.chat_region_thumb = thumb;
        self.chat_region_thumb_tex = self
            .chat_region_thumb
            .as_ref()
            .map(|t| load_thumb_texture(ctx, "chat_region_thumb", t));
        self.chat_region_editor = None;
    }

    /// Сброс области чата: убирает ключ `ChatRegion` из config.json и из
    /// общей конфигурации монитора (остальные ключи не трогаются).
    fn reset_chat_region(&mut self) {
        self.chat_region = None;
        self.chat_region_thumb = None;
        self.chat_region_thumb_tex = None;
        if let Ok(mut cfg) = self.shared.lock() {
            cfg.chat_region = None;
        }
        match config::save_chat_region(None, self.config_source_str()) {
            Ok(path) => {
                self.config_source = Some(path.clone());
                self.ocr_feedback = Some(SaveOutcome {
                    ok: true,
                    text: format!("Область чата сброшена (записано в {})", path.display()),
                });
            }
            Err(e) => {
                self.ocr_feedback = Some(SaveOutcome { ok: false, text: e });
            }
        }
    }

    /// Переключает флаг «Определять убийцу по чату (OCR)»: сразу пишет в
    /// общую конфигурацию монитора и в config.json (один ключ `EnableKillerOcr`,
    /// остальные не трогаются — по образцу `save_min_alert_interval`).
    fn toggle_killer_ocr(&mut self) {
        let target = !self.enable_killer_ocr;
        self.enable_killer_ocr = target;
        if let Ok(mut cfg) = self.shared.lock() {
            cfg.enable_killer_ocr = target;
        }
        match config::save_enable_killer_ocr(target, self.config_source.as_deref()) {
            Ok(path) => {
                self.config_source = Some(path.clone());
                let text = if target {
                    format!("OCR включён: убийца будет определяться по области чата (записано в {})", path.display())
                } else {
                    "OCR выключен: уведомления о смерти приходят без строки «Убийца».".to_string()
                };
                self.ocr_feedback = Some(SaveOutcome { ok: true, text });
            }
            Err(e) => {
                self.ocr_feedback = Some(SaveOutcome { ok: false, text: e });
            }
        }
    }

    /// Выбор языка OCR («Авто»/«Русский»/«English»): сразу пишет в общую
    /// конфигурацию монитора и в config.json (один ключ `OcrLanguage`,
    /// остальные не трогаются — по образцу `toggle_killer_ocr`).
    fn set_ocr_language(&mut self, lang: &str) {
        if self.ocr_language == lang {
            return;
        }
        self.ocr_language = lang.to_string();
        if let Ok(mut cfg) = self.shared.lock() {
            cfg.ocr_language = lang.to_string();
        }
        match config::save_ocr_language(lang, self.config_source_str()) {
            Ok(path) => {
                self.config_source = Some(path.clone());
                self.ocr_feedback = Some(SaveOutcome {
                    ok: true,
                    text: format!("Язык OCR: {lang} (записано в {})", path.display()),
                });
            }
            Err(e) => {
                self.ocr_feedback = Some(SaveOutcome { ok: false, text: e });
            }
        }
    }

    /// Кнопка «Тест OCR»: отправляет сигнал в фоновый монитор тем же
    /// конвейером каналов, что и кнопки тестов смерти/дисконнекта. Кулдауна
    /// нет; результат придёт событием `UiEvent::TestOcrResult`.
    fn start_ocr_test(&mut self) {
        self.ocr_feedback = None;
        match self.test_ocr_tx.send(()) {
            Ok(()) => {
                self.ocr_test_text = "Тест OCR запущен: снимаем область чата…".to_string();
                self.ocr_test_error = false;
            }
            Err(_) => {
                self.ocr_test_text = "Монитор недоступен. Перезапустите программу.".to_string();
                self.ocr_test_error = true;
            }
        }
    }

    /// Карточка «Определение убийцы (OCR)»: элементы управления или открытый
    /// редактор области чата.
    fn ocr_card(&mut self, ui: &mut egui::Ui) {
        if self.chat_region_editor.is_some() {
            self.chat_region_editor_card(ui);
        } else {
            self.ocr_controls_card(ui);
        }
    }

    /// Карточка «Область сканирования HP»: элементы управления или открытый редактор.
    fn region_card(&mut self, ui: &mut egui::Ui) {
        if self.region_editor.is_some() {
            self.region_editor_card(ui);
        } else {
            self.region_controls_card(ui);
        }
    }

    fn region_controls_card(&mut self, ui: &mut egui::Ui) {
        let mut pick = false;
        let mut reset = false;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ОБЛАСТЬ СКАНИРОВАНИЯ HP")
                        .size(11.0)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let manual = self.scan_region.is_some() || self.legacy_hp_region.is_some();
                    ui.label(
                        RichText::new(if manual { "вручную" } else { "авто" })
                            .size(11.0)
                            .color(if manual { GOLD } else { DIM }),
                    );
                });
            });
            ui.add_space(3.0);
            let desc = match (&self.scan_region, &self.legacy_hp_region) {
                (Some(r), _) => {
                    let win_part = if r.window_title.is_empty() {
                        String::new()
                    } else {
                        format!(", окно «{}»", r.window_title)
                    };
                    format!(
                        "Ручная область: {:.0}%×{:.0}% от размера окна{}; внутри ищутся полоски CP/HP/MP. Пересчитывается в пиксели при каждом скане — не съезжает при ресайзе и масштабе.",
                        r.rel_w * 100.0,
                        r.rel_h * 100.0,
                        win_part
                    )
                }
                (None, Some(r)) => format!(
                    "Сканируется область {}×{} px в точке ({}, {}) (устаревший формат); внутри ищутся полоски CP/HP/MP.",
                    r.w, r.h, r.x, r.y
                ),
                (None, None) => "Авто: поиск полосок в левом верхнем углу окна (приоритет у близкой к углу).".to_string(),
            };
            ui.add(egui::Label::new(RichText::new(desc).size(11.5).color(DIM)).wrap());
            // Миниатюра сохранённой области — убедиться, что вырезано то нужно.
            if self.region_thumb.is_some() {
                if let Some(tex) = &self.region_thumb_tex {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Миниатюра вырезанной области:").size(11.0).color(DIM),
                    );
                    let size = tex.resolution();
                    ui.add(
                        egui::Image::from_texture(tex)
                            .fit_to_exact_size(egui::vec2(size[0] as f32, size[1] as f32)),
                    );
                }
            }
            if let Some(fb) = &self.region_feedback {
                let color = if fb.ok { GREEN } else { Color32::from_rgb(240, 126, 116) };
                let prefix = if fb.ok { "✓" } else { "×" };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{prefix} {}", fb.text))
                            .size(11.5)
                            .color(color),
                    )
                    .wrap(),
                );
            }
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                let pick_resp = ui.add(
                    egui::Button::new(RichText::new("Выбрать область…").size(12.5).color(TEXT))
                        .fill(INPUT_BG)
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, INPUT_BORDER)),
                );
                if pick_resp.clicked() {
                    pick = true;
                }
                if self.scan_region.is_some() || self.legacy_hp_region.is_some() {
                    ui.add_space(6.0);
                    let reset_resp = ui.add(
                        egui::Button::new(RichText::new("Сбросить").size(12.5).color(MUTED))
                            .frame(false),
                    );
                    if reset_resp.clicked() {
                        reset = true;
                    }
                }
            });
        });
        if pick {
            self.open_region_editor();
        }
        if reset {
            self.reset_region();
        }
    }

    /// Карточка «Определение убийцы (OCR)»: галочка, кнопки выбора/сброса
    /// области чата, «Тест OCR», результат теста и мини-превью области.
    fn ocr_controls_card(&mut self, ui: &mut egui::Ui) {
        let mut ocr_toggle_clicked = false;
        let mut lang_clicked: Option<String> = None;
        let mut pick_chat = false;
        let mut reset_chat = false;
        let mut test_clicked = false;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ОПРЕДЕЛЕНИЕ УБИЙЦЫ (OCR)")
                        .size(11.0)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(if self.enable_killer_ocr { "включено" } else { "выключено" })
                            .size(11.0)
                            .color(if self.enable_killer_ocr { GREEN } else { DIM }),
                    );
                });
            });
            ui.add_space(3.0);
            let desc = match &self.chat_region {
                Some(r) => {
                    let win_part = if r.window_title.is_empty() {
                        String::new()
                    } else {
                        format!(", окно «{}»", r.window_title)
                    };
                    format!(
                        "Область чата: {:.0}%×{:.0}% от размера окна{}. После смерти встроенный Windows OCR читает из неё имя убийцы и добавляет строку «Убийца» в уведомление.",
                        r.rel_w * 100.0,
                        r.rel_h * 100.0,
                        win_part
                    )
                }
                None => "Область чата не выбрана — выделите её кнопкой «Выбрать область чата…»: именно там появляется сообщение «вы погибли от …».".to_string(),
            };
            ui.add(egui::Label::new(RichText::new(desc).size(11.5).color(DIM)).wrap());
            // Миниатюра сохранённой области чата.
            if self.chat_region_thumb.is_some() {
                if let Some(tex) = &self.chat_region_thumb_tex {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Миниатюра выбранной области:").size(11.0).color(DIM),
                    );
                    let size = tex.resolution();
                    ui.add(
                        egui::Image::from_texture(tex)
                            .fit_to_exact_size(egui::vec2(size[0] as f32, size[1] as f32)),
                    );
                }
            }
            if let Some(fb) = &self.ocr_feedback {
                let color = if fb.ok { GREEN } else { Color32::from_rgb(240, 126, 116) };
                let prefix = if fb.ok { "✓" } else { "×" };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{prefix} {}", fb.text))
                            .size(11.5)
                            .color(color),
                    )
                    .wrap(),
                );
            }
            ui.add_space(5.0);
            let toggle = autostart_toggle(
                ui,
                self.enable_killer_ocr,
                "Определять убийцу по чату (OCR)",
            )
            .on_hover_text(
                "После смерти распознавать текст чата встроенным Windows OCR и добавлять имя убийцы в уведомление. При выключенном флаге OCR не вызывается вовсе.",
            );
            if toggle.clicked() {
                ocr_toggle_clicked = true;
            }
            // Строка выбора языка OCR: три компактные кнопки, активная —
            // залита зелёным; нажатие сразу пишет в config.json.
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Язык OCR:").size(12.0).color(MUTED));
                ui.add_space(4.0);
                for (value, label) in [("Авто", "Авто"), ("Русский", "Русский"), ("English", "English")] {
                    let active = self.ocr_language == value;
                    let btn = egui::Button::new(
                        RichText::new(label)
                            .size(12.0)
                            .color(if active {
                                Color32::from_rgb(232, 250, 240)
                            } else {
                                TEXT
                            }),
                    )
                    .fill(if active {
                        Color32::from_rgb(30, 102, 74)
                    } else {
                        INPUT_BG
                    })
                    .corner_radius(CornerRadius::same(8))
                    .stroke(Stroke::new(
                        1.0,
                        if active {
                            Color32::from_rgb(72, 184, 132)
                        } else {
                            INPUT_BORDER
                        },
                    ));
                    if !active && ui.add(btn).clicked() {
                        lang_clicked = Some(value.to_string());
                    }
                    ui.add_space(4.0);
                }
            });
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                let pick_resp = ui.add(
                    egui::Button::new(RichText::new("Выбрать область чата…").size(12.5).color(TEXT))
                        .fill(INPUT_BG)
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, INPUT_BORDER)),
                );
                if pick_resp.clicked() {
                    pick_chat = true;
                }
                if self.chat_region.is_some() {
                    ui.add_space(6.0);
                    let reset_resp = ui.add(
                        egui::Button::new(RichText::new("Сбросить").size(12.5).color(MUTED))
                            .frame(false),
                    );
                    if reset_resp.clicked() {
                        reset_chat = true;
                    }
                }
            });
            ui.add_space(5.0);
            let test_resp = ui.add(
                egui::Button::new(RichText::new("Тест OCR").size(12.5).color(TEXT))
                    .fill(INPUT_BG)
                    .corner_radius(CornerRadius::same(8))
                    .stroke(Stroke::new(1.0, INPUT_BORDER)),
            )
            .on_hover_text(
                "Снять выбранную область чата и распознать её текст (без отправки в Telegram)",
            );
            if test_resp.clicked() {
                test_clicked = true;
            }
            ui.label(
                RichText::new("Скриншот снят из памяти, без сохранения на диск")
                    .size(10.5)
                    .color(MUTED),
            );
            // Результат «Тест OCR»: распознанный текст или ошибка (красным).
            if !self.ocr_test_text.is_empty() {
                ui.add_space(4.0);
                let color = if self.ocr_test_error {
                    Color32::from_rgb(240, 126, 116)
                } else {
                    Color32::from_rgb(160, 222, 188)
                };
                ui.add(
                    egui::Label::new(
                        RichText::new(self.ocr_test_text.clone()).size(11.5).color(color),
                    )
                    .wrap(),
                );
                // Мини-превью области чата из теста (BGRA→RGBA, ≤300×150 px).
                if let Some(tex) = &self.ocr_preview_tex {
                    if let Some((_, w, h)) = &self.ocr_preview {
                        let scale =
                            (300.0 / (*w).max(1) as f32).min(150.0 / (*h).max(1) as f32).min(1.0);
                        ui.add_space(3.0);
                        ui.add(
                            egui::Image::from_texture(tex).fit_to_exact_size(egui::vec2(
                                *w as f32 * scale,
                                *h as f32 * scale,
                            )),
                        );
                    }
                }
            }
        });
        if ocr_toggle_clicked {
            self.toggle_killer_ocr();
        }
        if let Some(lang) = lang_clicked {
            self.set_ocr_language(&lang);
        }
        if pick_chat {
            self.open_chat_region_editor();
        }
        if reset_chat {
            self.reset_chat_region();
        }
        if test_clicked {
            self.start_ocr_test();
        }
    }

    fn region_editor_card(&mut self, ui: &mut egui::Ui) {
        let mut cancel = false;
        let mut do_apply = false;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("ВЫБОР ОБЛАСТИ HP")
                    .size(11.0)
                    .color(MUTED),
            );
            ui.add_space(3.0);
            ui.add(
                egui::Label::new(
                    RichText::new("Протяните прямоугольник вокруг своих полосок HP/CP/MP.")
                        .size(11.5)
                        .color(DIM),
                )
                .wrap(),
            );
            ui.add_space(5.0);
            if let Some(ed) = &mut self.region_editor {
                region_editor_canvas(ui, ed);
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Отмена").size(12.5).color(MUTED))
                            .frame(false),
                    )
                    .clicked()
                {
                    cancel = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let apply_resp = ui.add_sized(
                        [132.0, 30.0],
                        egui::Button::new(
                            RichText::new("Применить")
                                .size(13.0)
                                .color(Color32::from_rgb(232, 250, 240)),
                        )
                        .fill(Color32::from_rgb(30, 102, 74))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(72, 184, 132))),
                    );
                    if apply_resp.clicked() {
                        do_apply = true;
                    }
                });
            });
        });
        if cancel {
            self.region_editor = None;
        } else if do_apply {
            let candidate = self
                .region_editor
                .as_ref()
                .and_then(editor_candidate);
            match candidate {
                Some((region, rect)) => {
                    // Миниатюра вырезанного фрагмента (≤100×100 px) — из
                    // исходного кадра, до закрытия редактора.
                    let thumb = self
                        .region_editor
                        .as_ref()
                        .and_then(|ed| crop_thumb(&ed.src, rect));
                    self.apply_region(region, thumb, ui.ctx());
                }
                None => {
                    let has_drag = self
                        .region_editor
                        .as_ref()
                        .map(|ed| ed.start.is_some())
                        .unwrap_or(false);
                    let msg = if has_drag {
                        "Минимальный размер области — 20×20 px."
                    } else {
                        "Сначала выделите область мышью."
                    };
                    if let Some(ed) = &mut self.region_editor {
                        ed.error = Some(msg.to_string());
                    }
                }
            }
        }
    }

    /// Карточка редактора области чата: зеркало `region_editor_card`, но
    /// применение пишет `ChatRegion` через `config::save_chat_region`.
    fn chat_region_editor_card(&mut self, ui: &mut egui::Ui) {
        let mut cancel = false;
        let mut do_apply = false;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("ВЫБОР ОБЛАСТИ ЧАТА")
                    .size(11.0)
                    .color(MUTED),
            );
            ui.add_space(3.0);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Протяните прямоугольник вокруг области чата, где появляется сообщение об убийце.",
                    )
                    .size(11.5)
                    .color(DIM),
                )
                .wrap(),
            );
            ui.add_space(5.0);
            if let Some(ed) = &mut self.chat_region_editor {
                region_editor_canvas(ui, ed);
            }
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add(
                        egui::Button::new(RichText::new("Отмена").size(12.5).color(MUTED))
                            .frame(false),
                    )
                    .clicked()
                {
                    cancel = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let apply_resp = ui.add_sized(
                        [132.0, 30.0],
                        egui::Button::new(
                            RichText::new("Применить")
                                .size(13.0)
                                .color(Color32::from_rgb(232, 250, 240)),
                        )
                        .fill(Color32::from_rgb(30, 102, 74))
                        .corner_radius(CornerRadius::same(8))
                        .stroke(Stroke::new(1.0, Color32::from_rgb(72, 184, 132))),
                    );
                    if apply_resp.clicked() {
                        do_apply = true;
                    }
                });
            });
        });
        if cancel {
            self.chat_region_editor = None;
        } else if do_apply {
            let candidate = self
                .chat_region_editor
                .as_ref()
                .and_then(editor_candidate);
            match candidate {
                Some((region, rect)) => {
                    let thumb = self
                        .chat_region_editor
                        .as_ref()
                        .and_then(|ed| crop_thumb(&ed.src, rect));
                    self.apply_chat_region(region, thumb, ui.ctx());
                }
                None => {
                    let has_drag = self
                        .chat_region_editor
                        .as_ref()
                        .map(|ed| ed.start.is_some())
                        .unwrap_or(false);
                    let msg = if has_drag {
                        "Минимальный размер области — 20×20 px."
                    } else {
                        "Сначала выделите область мышью."
                    };
                    if let Some(ed) = &mut self.chat_region_editor {
                        ed.error = Some(msg.to_string());
                    }
                }
            }
        }
    }

    fn start_test(&mut self, kind: TgKind) {
        self.validation_error = None;
        self.test_notice = None;
        let token = self.token.trim().to_string();
        let chat_id = self.chat_id.trim().to_string();

        if token.is_empty() {
            self.validation_error = Some("Введите токен бота Telegram.".into());
            return;
        }
        if !token.contains(':') {
            self.validation_error =
                Some("Токен выглядит некорректно: ожидается формат 123456789:AA…".into());
            return;
        }
        if chat_id.is_empty() {
            self.validation_error = Some("Введите Chat ID получателя.".into());
            return;
        }

        if kind == TgKind::TestDeath {
            // Тест «смерти» идёт через боевой конвейер монитора: реальный
            // скриншот области сканирования, детектор, кулдаун и отправка
            // через ту же функцию, что и при реальной тревоге.
            let event = TestDeathEvent {
                window_title: "TEST WINDOW (симуляция)".into(),
                requested_at: SystemTime::now(),
                created: Instant::now(),
                bypass_cooldown: self.test_bypass_cooldown,
            };
            match self.test_tx.send(event) {
                Ok(()) => {
                    self.pending_test = Some((kind, Instant::now()));
                    self.test_outcome = Some(TestOutcome {
                        ok: true,
                        title: test_title(kind).to_string(),
                        text: if self.test_bypass_cooldown {
                            "Тестовое событие отправлено в монитор (кулдаун обходится). Ожидаем скриншот и доставку…".into()
                        } else {
                            "Тестовое событие отправлено в монитор. Ожидаем скриншот и доставку…".into()
                        },
                        hms: win::local_time_hms(),
                    });
                }
                Err(_) => {
                    self.validation_error =
                        Some("Монитор недоступен. Перезапустите программу.".into());
                }
            }
            return;
        }

        if kind == TgKind::TestDisconnect {
            // Тест «дисконнекта» идёт через боевой конвейер монитора: реальный
            // скриншот области, имитация окна «Переподключение», детектор,
            // кулдаун и отправка через ту же функцию, что и реальную тревогу.
            let event = TestDisconnectEvent {
                window_title: "TEST WINDOW (симуляция)".into(),
                requested_at: SystemTime::now(),
                bypass_cooldown: self.test_bypass_cooldown,
            };
            match self.test_disc_tx.send(event) {
                Ok(()) => {
                    self.pending_test = Some((kind, Instant::now()));
                    self.test_outcome = Some(TestOutcome {
                        ok: true,
                        title: test_title(kind).to_string(),
                        text: if self.test_bypass_cooldown {
                            "Тестовое событие отправлено в монитор (кулдаун обходится). Ожидаем скриншот и доставку…".into()
                        } else {
                            "Тестовое событие отправлено в монитор. Ожидаем скриншот и доставку…".into()
                        },
                        hms: win::local_time_hms(),
                    });
                }
                Err(_) => {
                    self.validation_error =
                        Some("Монитор недоступен. Перезапустите программу.".into());
                }
            }
            return;
        }

        // «Проверить Telegram» — прямая проверка привязки (не симуляция смерти).
        let text = telegram::msg_test_binding();
        let req = TelegramRequest {
            id: telegram::next_request_id(),
            kind,
            token,
            chat_id,
            text,
            notify_monitor: false,
            client_key: None,
            photo: None,
        };
        match self.tg_tx.send(req) {
            Ok(()) => {
                self.pending_test = Some((kind, Instant::now()));
                self.test_outcome = None;
            }
            Err(_) => {
                self.validation_error =
                    Some("Фоновый поток Telegram недоступен. Перезапустите программу.".into());
            }
        }
    }

    fn header(&self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
            let p = ui.painter_at(rect);
            p.rect_filled(rect, CornerRadius::same(11), Color32::from_rgb(31, 38, 52));
            p.rect_stroke(
                rect,
                CornerRadius::same(11),
                Stroke::new(1.0, Color32::from_rgb(64, 76, 98)),
                egui::StrokeKind::Inside,
            );
            p.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "L2",
                FontId::new(17.0, FontFamily::Proportional),
                GOLD,
            );
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.add_space(1.0);
                ui.label(RichText::new("L2 Death Notifier").size(21.0).color(TEXT));
                ui.label(
                    RichText::new("Уведомления о смерти в Telegram")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let (text, fg, bg) = match self.status.severity {
                    Severity::Ok => ("РАБОТАЕТ", GREEN, Color32::from_rgb(20, 44, 36)),
                    Severity::Info => ("ЗАПУСК", Color32::from_rgb(120, 176, 240), Color32::from_rgb(22, 36, 56)),
                    Severity::Warn => ("ВНИМАНИЕ", AMBER, Color32::from_rgb(52, 42, 20)),
                    Severity::Danger => ("ТРЕВОГА", ALERT_PINK, Color32::from_rgb(64, 26, 48)),
                };
                egui::Frame::new()
                    .fill(bg)
                    .corner_radius(CornerRadius::same(20))
                    .inner_margin(Margin::symmetric(11, 5))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.horizontal(|ui| {
                            // В RTL-разметке первым ставится правый элемент: сначала текст, затем точка слева.
                            ui.label(RichText::new(text).size(11.0).color(fg));
                            let (dot, _) =
                                ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(dot.center(), 3.5, fg);
                        });
                    });
            });
        });
    }

    fn status_card(&self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (sev_color, sev_bg, symbol) = match self.status.severity {
                Severity::Ok => (GREEN, Color32::from_rgb(20, 48, 38), "✓"),
                Severity::Info => (
                    Color32::from_rgb(110, 170, 240),
                    Color32::from_rgb(22, 38, 60),
                    "i",
                ),
                Severity::Warn => (AMBER, Color32::from_rgb(56, 44, 20), "!"),
                Severity::Danger => (ALERT_PINK, Color32::from_rgb(64, 26, 48), "!"),
            };
            ui.horizontal(|ui| {
                let (icon_rect, _) =
                    ui.allocate_exact_size(egui::vec2(34.0, 34.0), egui::Sense::hover());
                let p = ui.painter_at(icon_rect);
                p.circle_filled(icon_rect.center(), 17.0, sev_bg);
                p.text(
                    icon_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    symbol,
                    FontId::new(16.0, FontFamily::Proportional),
                    sev_color,
                );
                ui.add_space(2.0);
                ui.label(RichText::new(&self.status.headline).size(16.5).color(TEXT));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !self.status.updated.is_empty() {
                        ui.label(
                            RichText::new(&self.status.updated)
                                .size(12.0)
                                .color(DIM),
                        );
                    }
                });
            });
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(
                    RichText::new(&self.status.detail)
                        .size(12.5)
                        .color(MUTED),
                )
                .wrap(),
            );
        });
    }

    fn hp_card(&self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ЗДОРОВЬЕ ПЕРСОНАЖА (HP)")
                        .size(11.0)
                        .color(MUTED),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(
                        RichText::new(format!("порог тревоги {:.0}%", HP_ALERT_PERCENT))
                            .size(11.0)
                            .color(DIM),
                    );
                });
            });
            ui.add_space(4.0);

            let hp = self.status.hp_percent;
            let (hp_color, state_text, state_color) = match hp {
                None => (DIM, "нет данных HUD", DIM),
                Some(v) if v < HP_ALERT_PERCENT => (ALERT_PINK, "НИЖЕ ПОРОГА", ALERT_PINK),
                Some(v) if v < 35.0 => (AMBER, "низкий уровень", AMBER),
                Some(_) => (TEXT, "в норме", GREEN),
            };
            let hp_text = hp
                .map(telegram::format_hp)
                .unwrap_or_else(|| "—".to_string());

            ui.horizontal(|ui| {
                ui.label(RichText::new(hp_text).size(32.0).color(hp_color));
                ui.with_layout(Layout::right_to_left(Align::Max), |ui| {
                    ui.add_space(4.0);
                    ui.label(RichText::new(state_text).size(12.0).color(state_color));
                });
            });
            ui.add_space(1.0);
            hp_bar(ui, hp);
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                let pid_line = match self.status.pid {
                    Some(pid) => format!("Клиент Lineage II • PID {pid}"),
                    None => "Ожидание окна Lineage II".to_string(),
                };
                ui.label(RichText::new(pid_line).size(12.0).color(MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if !self.status.updated.is_empty() {
                        ui.label(
                            RichText::new(format!("обновлено {}", self.status.updated))
                                .size(11.5)
                                .color(DIM),
                        );
                    }
                });
            });
        });
    }

    fn settings_card(&mut self, ui: &mut egui::Ui) {
        let mut save_clicked = false;
        let mut autostart_clicked = false;
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("ПОДКЛЮЧЕНИЕ К TELEGRAM")
                        .size(11.0)
                        .color(MUTED),
                );
                // Заметная кнопка-инструкция: «пилюля» с синей рамкой и
                // скруглёнными углами — читается как кликабельная кнопка.
                let help_resp = ui
                    .add(
                        egui::Button::new(
                            RichText::new("❓ Инструкция").size(11.0).color(TEXT),
                        )
                        .small()
                        .corner_radius(CornerRadius::same(7))
                        .stroke(egui::Stroke::new(1.0, BLUE)),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Открыть пошаговую инструкцию по настройке Telegram-бота");
                if help_resp.clicked() {
                    self.show_help = !self.show_help;
                }
            });
            ui.add_space(5.0);

            ui.horizontal(|ui| {
                ui.label(RichText::new("Токен бота").size(12.5).color(MUTED));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if self.show_token { "Скрыть" } else { "Показать" };
                    let resp = ui
                        .add(
                            egui::Button::new(RichText::new(label).size(12.0).color(MUTED))
                                .frame(false),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Показать или скрыть токен");
                    if resp.clicked() {
                        self.show_token = !self.show_token;
                    }
                });
            });
            ui.add_space(2.0);
            let token_resp = ui.add(
                egui::TextEdit::singleline(&mut self.token)
                    .password(!self.show_token)
                    .hint_text("123456789:AA…")
                    .desired_width(f32::INFINITY)
                    .font(FontId::new(13.5, FontFamily::Monospace))
                    .text_color(TEXT)
                    .margin(Margin::symmetric(10, 6))
                    .frame(input_frame()),
            );
            if token_resp.changed() {
                self.save_feedback = None;
            }
            ui.add_space(6.0);

            ui.label(RichText::new("Chat ID").size(12.5).color(MUTED));
            ui.add_space(1.0);
            let chat_resp = ui.add(
                egui::TextEdit::singleline(&mut self.chat_id)
                    .hint_text("например, 123456789")
                    .desired_width(f32::INFINITY)
                    .font(FontId::new(13.5, FontFamily::Monospace))
                    .text_color(TEXT)
                    .margin(Margin::symmetric(10, 6))
                    .frame(input_frame()),
            );
            if chat_resp.changed() {
                self.save_feedback = None;
            }
            ui.add_space(6.0);

            ui.label(
                RichText::new("Мин. интервал между уведомлениями, сек")
                    .size(12.5)
                    .color(MUTED),
            );
            ui.add_space(1.0);
            let interval_resp = ui.add(
                egui::TextEdit::singleline(&mut self.min_alert_interval)
                    .hint_text("300")
                    .desired_width(f32::INFINITY)
                    .font(FontId::new(13.5, FontFamily::Monospace))
                    .text_color(TEXT)
                    .margin(Margin::symmetric(10, 6))
                    .frame(input_frame()),
            );
            if interval_resp.changed() {
                self.save_feedback = None;
            }
            ui.add_space(6.0);

            // В одной строке: либо результат последнего сохранения, либо подсказка.
            if let Some(fb) = &self.save_feedback {
                let color = if fb.ok {
                    GREEN
                } else {
                    Color32::from_rgb(240, 126, 116)
                };
                let prefix = if fb.ok { "✓" } else { "×" };
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("{prefix} {}", fb.text))
                            .size(11.5)
                            .color(color),
                    )
                    .wrap(),
                );
            } else {
                let note = match &self.config_source {
                    Some(src) => {
                        let name = src
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| "config.json".to_string());
                        format!("{name} прочитан. «Сохранить» обновит токен и Chat ID в этом файле.")
                    }
                    None => {
                        "config.json не найден. «Сохранить» создаст его рядом с программой."
                            .to_string()
                    }
                };
                ui.add(egui::Label::new(RichText::new(note).size(11.0).color(DIM)).wrap());
            }

            ui.add_space(7.0);
            ui.horizontal(|ui| {
                // Галочка автозапуска слева от кнопки «Сохранить»: строка не растёт по высоте.
                let toggle = autostart_toggle(ui, self.autostart, "Автозапуск с Windows (в трее)")
                    .on_hover_text(
                        "Запускать программу при входе в Windows свёрнутой в трей (запись в реестр Windows)",
                    );
                if toggle.clicked() {
                    autostart_clicked = true;
                }
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let save_resp = ui
                        .add_sized(
                            [152.0, 32.0],
                            egui::Button::new(
                                RichText::new("Сохранить")
                                    .size(13.5)
                                    .color(Color32::from_rgb(232, 250, 240)),
                            )
                            .fill(Color32::from_rgb(30, 102, 74))
                            .corner_radius(CornerRadius::same(8))
                            .stroke(Stroke::new(1.0, Color32::from_rgb(72, 184, 132))),
                        )
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Записать токен и Chat ID в config.json");
                    if save_resp.clicked() {
                        save_clicked = true;
                    }
                });
            });
        });
        if save_clicked {
            self.save_settings();
        }
        if autostart_clicked {
            self.toggle_autostart();
        }
    }

    fn actions_card(&mut self, ui: &mut egui::Ui) {
        let pending_kind = self.pending_test.map(|(k, _)| k);
        let mut clicked: Option<TgKind> = None;
        let mut bypass_clicked = false;

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("ПРОВЕРКА").size(11.0).color(MUTED));
            ui.add_space(6.0);

            let idle = pending_kind.is_none();
            let spacing = ui.spacing().item_spacing.x;
            let btn_w = ((ui.available_width() - spacing) / 2.0).max(120.0);

            ui.horizontal(|ui| {
                // Кнопка 1: тест привязки к Telegram.
                let tg_busy = pending_kind == Some(TgKind::TestTelegram);
                let tg_enabled = idle;
                let tg_label = if tg_busy {
                    "Отправка…"
                } else {
                    "Проверить Telegram"
                };
                let tg_resp = ui.add_sized(
                    [btn_w, 40.0],
                    egui::Button::new(RichText::new(tg_label).size(14.5).color(if tg_enabled {
                        Color32::WHITE
                    } else {
                        Color32::from_rgb(170, 180, 194)
                    }))
                    .fill(if tg_enabled { BLUE } else { BLUE_DISABLED })
                    .corner_radius(CornerRadius::same(9))
                    .stroke(Stroke::new(
                        1.0,
                        if tg_enabled {
                            Color32::from_rgb(92, 160, 236)
                        } else {
                            Color32::from_rgb(52, 68, 92)
                        },
                    )),
                );
                if tg_enabled {
                    let clicked_tg = tg_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Отправить в Telegram тестовое сообщение для проверки токена и Chat ID")
                        .clicked();
                    if clicked_tg {
                        clicked = Some(TgKind::TestTelegram);
                    }
                } else {
                    let _ = tg_resp.on_hover_text("Дождитесь завершения отправки");
                }

                // Кнопка 2: тест смерти.
                let death_busy = pending_kind == Some(TgKind::TestDeath);
                let death_enabled = idle;
                let death_label = if death_busy {
                    "Отправка…"
                } else {
                    "Тест смерти"
                };
                let death_resp = ui.add_sized(
                    [btn_w, 40.0],
                    egui::Button::new(
                        RichText::new(death_label)
                            .size(14.5)
                            .color(if death_enabled {
                                Color32::from_rgb(255, 214, 210)
                            } else {
                                Color32::from_rgb(170, 150, 150)
                            }),
                    )
                    .fill(if death_enabled { RED_DARK } else { RED_DISABLED })
                    .corner_radius(CornerRadius::same(9))
                    .stroke(Stroke::new(
                        1.0,
                        if death_enabled {
                            RED
                        } else {
                            Color32::from_rgb(74, 52, 54)
                        },
                    )),
                );
                if death_enabled {
                    let clicked_death = death_resp
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_text("Отправить в Telegram тестовое уведомление о смерти персонажа")
                        .clicked();
                    if clicked_death {
                        clicked = Some(TgKind::TestDeath);
                    }
                } else {
                    let _ = death_resp.on_hover_text("Дождитесь завершения отправки");
                }
            });

            ui.add_space(6.0);
            // Кнопка 3: тест дисконнекта (окно «Переподключение»).
            let disc_busy = pending_kind == Some(TgKind::TestDisconnect);
            let disc_enabled = idle;
            let disc_label = if disc_busy {
                "Отправка…"
            } else {
                "Тест дисконнекта"
            };
            let disc_resp = ui.add_sized(
                [ui.available_width(), 40.0],
                egui::Button::new(
                    RichText::new(disc_label)
                        .size(14.5)
                        .color(if disc_enabled {
                            Color32::from_rgb(200, 240, 210)
                        } else {
                            Color32::from_rgb(150, 170, 155)
                        }),
                )
                .fill(if disc_enabled {
                    Color32::from_rgb(28, 82, 48)
                } else {
                    Color32::from_rgb(30, 44, 36)
                })
                .corner_radius(CornerRadius::same(9))
                .stroke(Stroke::new(
                    1.0,
                    if disc_enabled {
                        Color32::from_rgb(72, 170, 110)
                    } else {
                        Color32::from_rgb(52, 72, 58)
                    },
                )),
            );
            if disc_enabled {
                let clicked_disc = disc_resp
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text("Отправить в Telegram тестовое уведомление о дисконнекте (окно «Переподключение»)")
                    .clicked();
                if clicked_disc {
                    clicked = Some(TgKind::TestDisconnect);
                }
            } else {
                let _ = disc_resp.on_hover_text("Дождитесь завершения отправки");
            }

            ui.add_space(5.0);
            let bypass_toggle =
                autostart_toggle(ui, self.test_bypass_cooldown, "Игнорировать кулдаун (тест)")
                    .on_hover_text(
                        "Отправить тест смерти даже внутри 60-секундного окна кулдауна после последней доставки. В сообщении и логе будет пометка [TEST] cooldown bypassed.",
                    );
            if bypass_toggle.clicked() {
                bypass_clicked = true;
            }

            if let Some(err) = &self.validation_error {
                ui.add_space(7.0);
                notice_block(ui, false, "Проверьте поля", err);
            }
            if let Some(out) = &self.test_outcome {
                ui.add_space(7.0);
                notice_block(
                    ui,
                    out.ok,
                    &format!("{} • {}", out.title, out.hms),
                    &out.text,
                );
                // Детали последнего теста «смерти»: что показал детектор на
                // реальном скриншоте, какая область/окно, приложено ли фото,
                // соблюдён ли кулдаун.
                if let Some(n) = &self.test_notice {
                    let photo_line = if n.photo_attached {
                        "📸 Скриншот приложен к сообщению".to_string()
                    } else {
                        "⚠️ Скриншот не приложен".to_string()
                    };
                    for line in [&n.detector, &n.region, &n.window, &photo_line, &n.cooldown] {
                        ui.add_space(2.0);
                        ui.add(
                            egui::Label::new(RichText::new(line.to_string()).size(11.0).color(DIM))
                                .wrap(),
                        );
                    }
                }
            }
            if let Some(live) = &self.live_outcome {
                ui.add_space(7.0);
                notice_block(
                    ui,
                    live.ok,
                    &format!("Уведомление о смерти • {}", live.hms),
                    &live.text,
                );
            }
        });

        if bypass_clicked {
            self.test_bypass_cooldown = !self.test_bypass_cooldown;
        }
        if let Some(kind) = clicked {
            self.start_test(kind);
        }
    }

    fn footer(&self, ui: &mut egui::Ui) {
        ui.add(
            egui::Label::new(
                RichText::new(
                    "На диск пишется только config.json (кнопка «Сохранить»); автозапуск — запись в реестр Windows по галочке. Крестик окна сворачивает программу в трей, выход — через меню значка. Кадры анализируются в памяти; в Telegram уходят текст и снимок при тревоге.",
                )
                .size(11.0)
                .color(DIM),
            )
            .wrap(),
        );
    }
}

impl eframe::App for L2NotifierApp {
    /// Вся фоновая логика интерфейса. Вызывается и когда окно скрыто в трее,
    /// поэтому закрытие перехватывается и обновление статуса работает в любом режиме.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.start_hidden_pending {
            // Старт по автозапуску: прячем окно, как только eframe его создал.
            self.start_hidden_pending = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        self.drain_events(ctx);
        self.sync_config();

        // Асинхронный захват окна для редакторов области (HP и чат): забираем
        // результат, когда фоновый поток его прислал; пока кадров нет —
        // просим перерисовку.
        self.poll_region_capture(ctx, false);
        self.poll_region_capture(ctx, true);

        if let Some(tray) = &self.tray {
            tray.set_info(tray::presentation(&self.token, &self.chat_id, &self.status));
        }

        let exit = self.exit_requested.load(Ordering::SeqCst);
        let close_requested = ctx.input(|i| i.viewport().close_requested());

        if exit {
            // Выход разрешён только из меню трея: закрываемся без перехвата.
            self.stop.store(true, Ordering::Relaxed);
            if !close_requested && !self.exit_close_sent {
                self.exit_close_sent = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        } else if close_requested {
            if self.tray.is_some() {
                // Крестик окна: отменяем закрытие и прячем окно в трей.
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                // Трей недоступен — обычное закрытие.
                self.stop.store(true, Ordering::Relaxed);
            }
        }

        // Плавное обновление статусов, даже если фоновый поток молчит.
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(Margin {
                        left: 20,
                        right: 20,
                        top: 12,
                        bottom: 10,
                    }),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        self.header(ui);
                        ui.add_space(7.0);
                        self.status_card(ui);
                        ui.add_space(5.0);
                        self.hp_card(ui);
                        ui.add_space(5.0);
                        self.region_card(ui);
                        ui.add_space(5.0);
                        self.ocr_card(ui);
                        ui.add_space(5.0);
                        self.settings_card(ui);
                        ui.add_space(5.0);
                        self.actions_card(ui);
                        ui.add_space(5.0);
                        self.footer(ui);
                    });
            });

        // Окно справки по настройке Telegram-бота: открывается иконкой «❓»
        // в заголовке секции, поверх основного интерфейса; мониторинг и трей
        // продолжают работать, пока справка открыта.
        if self.show_help {
            let mut open = self.show_help;
            let mut understood = false;
            egui::Window::new("Как настроить Telegram-бота")
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .resizable(false)
                .collapsible(false)
                .open(&mut open)
                .show(ui.ctx(), |ui| {
                    egui::ScrollArea::vertical()
                        .max_height(420.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            self.telegram_help_content(ui);
                        });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        ui.with_layout(
                            egui::Layout::right_to_left(egui::Align::Center),
                            |ui| {
                                if ui
                                    .add(egui::Button::new(RichText::new("Понятно").size(12.5)))
                                    .clicked()
                                {
                                    understood = true;
                                }
                            },
                        );
                    });
                });
            self.show_help = open && !understood;
        }
    }

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        BG.to_normalized_gamma_f32()
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut tray) = self.tray.take() {
            tray.shutdown();
        }
    }
}

impl L2NotifierApp {
    /// Тело окна справки: пронумерованные шаги, кликабельные ссылки и
    /// моноширинные выделяемые примеры токена/ID (можно скопировать).
    fn telegram_help_content(&self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new("Как настроить уведомления в Telegram")
                .size(15.0)
                .strong()
                .color(TEXT),
        );
        ui.add_space(8.0);

        let mono = |ui: &mut egui::Ui, text: &str| {
            ui.add(
                egui::Label::new(RichText::new(text).monospace().color(GOLD))
                    .selectable(true),
            );
        };

        ui.label(
            RichText::new("1. Создайте бота:")
                .size(13.0)
                .strong()
                .color(TEXT),
        );
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Откройте Telegram и найдите ").color(TEXT));
            ui.hyperlink_to("@BotFather", "https://t.me/BotFather");
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Нажмите ").color(TEXT));
            mono(ui, "/start");
            ui.label(RichText::new(", затем отправьте команду ").color(TEXT));
            mono(ui, "/newbot");
            ui.label(RichText::new(".").color(TEXT));
        });
        ui.label(RichText::new("Придумайте имя бота и username (должен заканчиваться на bot).").color(TEXT));
        ui.label(RichText::new("BotFather пришлёт токен вида:").color(TEXT));
        mono(ui, "123456789:AAH...");
        ui.label(
            RichText::new("Скопируйте этот токен и вставьте в поле «Токен бота» в программе.")
                .color(TEXT),
        );
        ui.add_space(8.0);

        ui.label(
            RichText::new("2. Узнайте свой Chat ID:")
                .size(13.0)
                .strong()
                .color(TEXT),
        );
        ui.add_space(2.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Напишите своему новому боту любое сообщение (например ").color(TEXT));
            mono(ui, "/start");
            ui.label(RichText::new(") — без этого бот не сможет вам писать.").color(TEXT));
        });
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("В Telegram найдите бота ").color(TEXT));
            ui.hyperlink_to("@userinfobot", "https://t.me/userinfobot");
            ui.label(RichText::new(" или ").color(TEXT));
            mono(ui, "@getmyid_bot");
            ui.label(RichText::new(", нажмите ").color(TEXT));
            mono(ui, "/start");
            ui.label(RichText::new(" — он пришлёт ваш числовой ID (например ").color(TEXT));
            mono(ui, "123456789");
            ui.label(RichText::new(").").color(TEXT));
        });
        ui.label(RichText::new("Скопируйте ID и вставьте в поле «Chat ID».").color(TEXT));
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Если используете группу/канал: добавьте бота туда, напишите сообщение и узнайте ID группы через ").color(TEXT));
            mono(ui, "@userinfobot");
            ui.label(RichText::new(" (обычно отрицательное число, начинается с ").color(TEXT));
            mono(ui, "-100...");
            ui.label(RichText::new(").").color(TEXT));
        });
        ui.add_space(8.0);

        ui.label(
            RichText::new("3. Проверьте:")
                .size(13.0)
                .strong()
                .color(TEXT),
        );
        ui.add_space(2.0);
        ui.label(RichText::new("Нажмите «Сохранить», затем «Проверить Telegram».").color(TEXT));
        ui.label(RichText::new("В Telegram должно прийти тестовое сообщение.").color(TEXT));
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Если не пришло — проверьте, что вы написали боту ").color(TEXT));
            mono(ui, "/start");
            ui.label(RichText::new(", токен и Chat ID скопированы без пробелов.").color(TEXT));
        });
        ui.add_space(8.0);

        ui.label(
            RichText::new("Важно:")
                .size(13.0)
                .strong()
                .color(AMBER),
        );
        ui.add_space(2.0);
        ui.label(
            RichText::new("Никому не передавайте токен бота — это ключ доступа.").color(TEXT),
        );
        ui.label(
            RichText::new("Если бот не пишет в группу/канал — дайте ему права администратора.")
                .color(TEXT),
        );
    }
}

fn test_title(kind: TgKind) -> &'static str {
    match kind {
        TgKind::TestTelegram => "Проверка связи с Telegram",
        TgKind::TestDeath => "Тест смерти",
        TgKind::TestDisconnect => "Тест дисконнекта",
        TgKind::Disconnect => "Дисконнект",
        TgKind::KillerFollowUp => "Убийца",
        TgKind::LiveAlert => "Тревога",
    }
}

/// Вырезает область (rx, ry, rw, rh) из исходного кадра и масштабирует в
/// миниатюру ≤100×100 px (ближайший сосед — превью для глаза, не для детектора).
fn crop_thumb(src: &win::CapturedImage, rect: (i32, i32, i32, i32)) -> Option<RegionThumb> {
    let (rx, ry, rw, rh) = rect;
    if rw <= 0 || rh <= 0 {
        return None;
    }
    let sw = src.width as i32;
    let sh = src.height as i32;
    let x0 = rx.clamp(0, sw.saturating_sub(1));
    let y0 = ry.clamp(0, sh.saturating_sub(1));
    let x1 = (rx + rw).clamp(x0 + 1, sw);
    let y1 = (ry + rh).clamp(y0 + 1, sh);
    let cw = (x1 - x0).max(1) as usize;
    let ch = (y1 - y0).max(1) as usize;
    // Масштаб до ≤100×100 без увеличения.
    let max_side = 100usize;
    let scale =
        (max_side as f64 / cw as f64).min(max_side as f64 / ch as f64).min(1.0);
    let tw = ((cw as f64 * scale).round() as usize).max(1);
    let th = ((ch as f64 * scale).round() as usize).max(1);
    let mut out = vec![0u8; tw * th * 4];
    for ty in 0..th {
        let sy = y0 + (ty as i32 * ch as i32 / th as i32);
        let row = sy as usize * sw as usize;
        for tx in 0..tw {
            let sx = x0 as usize + tx * cw / tw;
            let src_idx = (row + sx) * 4;
            let dst_idx = (ty * tw + tx) * 4;
            if src_idx + 4 <= src.bgra.len() && dst_idx + 4 <= out.len() {
                out[dst_idx..dst_idx + 4].copy_from_slice(&src.bgra[src_idx..src_idx + 4]);
            }
        }
    }
    Some(RegionThumb { bgra: out, w: tw, h: th })
}

/// Создаёт текстуру миниатюры области (BGRA → Color32) под указанным id
/// (id у миниатюр HP-области и области чата разные, иначе текстуры затирали
/// бы друг друга).
fn load_thumb_texture(ctx: &egui::Context, id: &str, t: &RegionThumb) -> egui::TextureHandle {
    let mut pixels: Vec<Color32> = Vec::with_capacity(t.w * t.h);
    for px in t.bgra.chunks_exact(4) {
        pixels.push(Color32::from_rgba_unmultiplied(px[2], px[1], px[0], 255));
    }
    let color = egui::ColorImage::new([t.w, t.h], pixels);
    ctx.load_texture(id.to_string(), color, egui::TextureOptions::LINEAR)
}

/// Текстура мини-превью из «Тест OCR»: кадр области чата (BGRA) → Color32,
/// id отдельный от миниатюр редакторов.
fn load_ocr_preview_texture(
    ctx: &egui::Context,
    bgra: &[u8],
    w: usize,
    h: usize,
) -> egui::TextureHandle {
    let mut pixels: Vec<Color32> = Vec::with_capacity(w * h);
    for px in bgra.chunks_exact(4) {
        pixels.push(Color32::from_rgba_unmultiplied(px[2], px[1], px[0], 255));
    }
    let color = egui::ColorImage::new([w, h], pixels);
    ctx.load_texture("ocr_preview", color, egui::TextureOptions::LINEAR)
}

/// Переводит точку выделения из координат превью в пиксели клиентской области окна L2.
fn to_client(ed: &RegionEditor, p: egui::Vec2) -> (i32, i32) {
    let cx = (p.x / ed.scale).round() as i32;
    let cy = (p.y / ed.scale).round() as i32;
    (
        cx.clamp(0, ed.cw as i32),
        cy.clamp(0, ed.ch as i32),
    )
}

/// Холст редактора области: скриншот окна + выделение прямоугольника.
/// Общий для редактора HP-области и редактора области чата.
fn region_editor_canvas(ui: &mut egui::Ui, ed: &mut RegionEditor) {
    let img_size = egui::vec2(ed.cw as f32 * ed.scale, ed.ch as f32 * ed.scale);
    let (rect, resp) = ui.allocate_exact_size(img_size, egui::Sense::drag());
    ui.put(
        rect,
        egui::Image::from_texture(&ed.tex).fit_to_exact_size(img_size),
    );
    if let Some(ptr) = resp.interact_pointer_pos() {
        let local = (ptr - rect.min).clamp(egui::vec2(0.0, 0.0), img_size);
        if resp.drag_started() {
            ed.start = Some(local);
            ed.cur = Some(local);
            ed.error = None;
        } else if resp.dragged() {
            ed.cur = Some(local);
        }
    }
    if let (Some(s), Some(c)) = (ed.start, ed.cur) {
        let painter = ui.painter_at(rect);
        let sel = egui::Rect::from_two_pos(rect.min + s, rect.min + c);
        painter.rect_filled(
            sel,
            CornerRadius::same(2),
            Color32::from_rgba_unmultiplied(90, 190, 255, 46),
        );
        painter.rect_stroke(
            sel,
            CornerRadius::same(2),
            Stroke::new(1.5, Color32::from_rgb(96, 196, 255)),
            egui::StrokeKind::Inside,
        );
    }
    if let Some(e) = &ed.error {
        ui.add_space(3.0);
        ui.label(RichText::new(e).size(11.0).color(RED));
    }
}

/// Кандидат на применение из выделения: доли клиентской области через
/// `ScanRegion::from_px` + пиксели для миниатюры. `None`, если выделения нет
/// или оно меньше минимума 20×20 px (общий для обоих редакторов).
fn editor_candidate(ed: &RegionEditor) -> Option<(ScanRegion, (i32, i32, i32, i32))> {
    let (s, c) = (ed.start?, ed.cur?);
    let (x0, y0) = to_client(ed, s);
    let (x1, y1) = to_client(ed, c);
    let rx = x0.min(x1);
    let ry = y0.min(y1);
    let rw = (x0.max(x1) - rx).max(0);
    let rh = (y0.max(y1) - ry).max(0);
    // Минимальный размер области — 20×20 px: меньшее не сохраняем.
    if rw < 20 || rh < 20 {
        None
    } else {
        Some((
            ScanRegion::from_px(
                ed.cw as i32,
                ed.ch as i32,
                rx,
                ry,
                rw,
                rh,
                &ed.window_title,
            ),
            (rx, ry, rw, rh),
        ))
    }
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, CARD_BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(10))
}

fn input_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(INPUT_BG)
        .stroke(Stroke::new(1.0, INPUT_BORDER))
        .corner_radius(CornerRadius::same(8))
}

fn hp_bar(ui: &mut egui::Ui, hp_percent: Option<f32>) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(egui::vec2(width, 18.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    let radius = CornerRadius::same(6);
    painter.rect_filled(rect, radius, Color32::from_rgb(44, 27, 30));

    if let Some(hp) = hp_percent {
        let frac = (hp / 100.0).clamp(0.0, 1.0);
        if frac > 0.001 {
            let mut fill_rect = rect;
            fill_rect.set_width((rect.width() * frac).max(5.0).min(rect.width()));
            let fill_color = if hp < HP_ALERT_PERCENT {
                ALERT_PINK
            } else if hp < 35.0 {
                AMBER
            } else {
                Color32::from_rgb(216, 86, 68)
            };
            painter.rect_filled(fill_rect, radius, fill_color);
            // Мягкий блик в верхней части заполнения.
            let mut gloss = fill_rect.shrink2(egui::vec2(2.0, 2.5));
            gloss.set_height((rect.height() * 0.34).max(1.0));
            if gloss.width() > 3.0 {
                painter.rect_filled(
                    gloss,
                    CornerRadius::same(4),
                    Color32::from_rgba_unmultiplied(255, 255, 255, 28),
                );
            }
        }
        // Риска порога 15%.
        let tx = rect.left() + rect.width() * (HP_ALERT_PERCENT / 100.0);
        painter.line_segment(
            [
                egui::pos2(tx, rect.top() + 1.0),
                egui::pos2(tx, rect.bottom() - 1.0),
            ],
            Stroke::new(1.5, Color32::from_rgba_unmultiplied(255, 255, 255, 185)),
        );
    }
    painter.rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, Color32::from_rgb(70, 46, 50)),
        egui::StrokeKind::Inside,
    );
}

/// Галочка «Автозапуск с Windows (в трее)» высотой со строку кнопки.
/// Кликабельна вся область: и квадратик, и подпись.
fn autostart_toggle(ui: &mut egui::Ui, checked: bool, label: &str) -> egui::Response {
    let font = FontId::new(12.5, FontFamily::Proportional);
    let text_color = if checked { TEXT } else { MUTED };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, text_color);
    let width = 18.0 + 7.0 + galley.size().x;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, 32.0), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    let hovered = response.hovered();

    let painter = ui.painter();
    let box_rect = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 9.0, rect.center().y),
        egui::vec2(18.0, 18.0),
    );
    if checked {
        painter.rect_filled(
            box_rect,
            CornerRadius::same(5),
            Color32::from_rgb(30, 102, 74),
        );
        painter.rect_stroke(
            box_rect,
            CornerRadius::same(5),
            Stroke::new(
                1.0,
                if hovered {
                    Color32::from_rgb(104, 220, 164)
                } else {
                    GREEN
                },
            ),
            egui::StrokeKind::Inside,
        );
        let c = box_rect.center();
        painter.add(egui::Shape::line(
            vec![
                egui::pos2(c.x - 4.2, c.y + 0.1),
                egui::pos2(c.x - 1.2, c.y + 3.1),
                egui::pos2(c.x + 4.2, c.y - 3.4),
            ],
            Stroke::new(1.8, Color32::from_rgb(232, 250, 240)),
        ));
    } else {
        painter.rect_filled(box_rect, CornerRadius::same(5), INPUT_BG);
        painter.rect_stroke(
            box_rect,
            CornerRadius::same(5),
            Stroke::new(
                1.0,
                if hovered {
                    Color32::from_rgb(98, 116, 148)
                } else {
                    INPUT_BORDER
                },
            ),
            egui::StrokeKind::Inside,
        );
    }
    let text_pos = egui::pos2(
        box_rect.right() + 7.0,
        rect.center().y - galley.size().y / 2.0,
    );
    painter.galley(text_pos, galley, text_color);
    response
}

fn notice_block(ui: &mut egui::Ui, ok: bool, title: &str, text: &str) {
    let (bg, border, badge, fg) = if ok {
        (
            Color32::from_rgb(18, 42, 34),
            Color32::from_rgb(38, 92, 68),
            GREEN,
            Color32::from_rgb(160, 222, 188),
        )
    } else {
        (
            Color32::from_rgb(54, 26, 28),
            Color32::from_rgb(112, 48, 48),
            RED,
            Color32::from_rgb(244, 168, 160),
        )
    };
    egui::Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(if ok { "✓" } else { "×" })
                        .size(16.0)
                        .color(badge),
                );
                ui.vertical(|ui| {
                    ui.label(RichText::new(title).size(12.5).color(TEXT));
                    ui.add(
                        egui::Label::new(RichText::new(text).size(12.0).color(fg))
                            .wrap(),
                    );
                });
            });
        });
}

fn configure_style(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.visuals = egui::Visuals::dark();
        let v = &mut style.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = BG;
        v.extreme_bg_color = INPUT_BG;
        v.faint_bg_color = Color32::from_rgb(28, 34, 45);
        v.text_edit_bg_color = Some(INPUT_BG);
        v.selection.bg_fill = Color32::from_rgb(44, 98, 172);
        v.selection.stroke = Stroke::new(1.0, Color32::WHITE);

        v.widgets.noninteractive.bg_fill = CARD;
        v.widgets.noninteractive.weak_bg_fill = CARD;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD_BORDER);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.5, TEXT);
        v.widgets.noninteractive.corner_radius = CornerRadius::same(8);

        v.widgets.inactive.bg_fill = Color32::from_rgb(30, 37, 49);
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(30, 37, 49);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, INPUT_BORDER);
        v.widgets.inactive.fg_stroke = Stroke::new(1.5, TEXT);
        v.widgets.inactive.corner_radius = CornerRadius::same(8);

        v.widgets.hovered.bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(88, 106, 138));
        v.widgets.hovered.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        v.widgets.hovered.corner_radius = CornerRadius::same(8);

        v.widgets.active.bg_fill = Color32::from_rgb(50, 62, 82);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(50, 62, 82);
        v.widgets.active.bg_stroke = Stroke::new(1.0, BLUE);
        v.widgets.active.fg_stroke = Stroke::new(1.5, Color32::WHITE);
        v.widgets.active.corner_radius = CornerRadius::same(8);

        v.widgets.open.bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.open.weak_bg_fill = Color32::from_rgb(40, 49, 65);
        v.widgets.open.fg_stroke = Stroke::new(1.5, TEXT);
        v.widgets.open.corner_radius = CornerRadius::same(8);

        style.spacing.item_spacing = egui::vec2(10.0, 6.0);
        style.spacing.button_padding = egui::vec2(14.0, 6.0);
        style.spacing.interact_size.y = 32.0;
        // Тонкая плавающая полоса прокрутки не отнимает ширину у карточек.
        style.spacing.scroll.floating = true;
        style.spacing.scroll.bar_width = 8.0;
        style.spacing.scroll.floating_width = 4.0;

        style.text_styles = [
            (TextStyle::Heading, FontId::new(24.0, FontFamily::Proportional)),
            (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
            (TextStyle::Button, FontId::new(15.0, FontFamily::Proportional)),
            (TextStyle::Small, FontId::new(12.0, FontFamily::Proportional)),
            (TextStyle::Monospace, FontId::new(13.5, FontFamily::Monospace)),
        ]
        .into();
    });
}

/// Подключает системные шрифты Windows (Segoe UI и значки), чтобы русский текст
/// и символы ✓ × выглядели аккуратно. Если файлов нет — остаются встроенные шрифты.
/// Шрифты только читаются с диска, ничего не записывается.
fn install_fonts(ctx: &egui::Context) {
    let windir = std::env::var_os("WINDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let fonts_dir = windir.join("Fonts");
    let mut fonts = egui::FontDefinitions::default();
    let mut changed = false;

    if let Ok(bytes) = std::fs::read(fonts_dir.join("segoeui.ttf")) {
        fonts.font_data.insert(
            "segoe_ui".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoe_ui".to_string());
        changed = true;
    }
    if let Ok(bytes) = std::fs::read(fonts_dir.join("seguisym.ttf")) {
        fonts.font_data.insert(
            "segoe_symbols".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push("segoe_symbols".to_string());
        changed = true;
    }
    if let Ok(bytes) = std::fs::read(fonts_dir.join("consola.ttf")) {
        fonts.font_data.insert(
            "consolas".to_string(),
            Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(FontFamily::Monospace)
            .or_default()
            .insert(0, "consolas".to_string());
        changed = true;
    }
    if changed {
        ctx.set_fonts(fonts);
    }
}
